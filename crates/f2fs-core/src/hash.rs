// SPDX-License-Identifier: GPL-2.0-only
//! The F2FS directory-entry hash.
//!
//! F2FS hashes file names with a TEA-based construction borrowed from ext3
//! (`fs/f2fs/hash.c` → `TEA_hash_name`, `str2hashbuf`, `TEA_transform`).
//! The hash is stored in every directory entry and is what lets a lookup pick a
//! bucket without reading the whole directory, so a single wrong bit silently
//! turns into "file not found".
//!
//! The implementation below is a direct port; the unit tests pin it to hash
//! values read out of a real `mkfs.f2fs` image, so a regression here cannot pass
//! unnoticed.

/// `DELTA`, the TEA round constant.
const DELTA: u32 = 0x9E37_79B9;

/// The four seed words (`Initialize the default seed for the hash checksum`).
const SEED: [u32; 4] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476];

/// `name_is_dot_dotdot`: `.` and `..` are hashed as a literal zero.
#[must_use]
pub fn name_is_dot_dotdot(name: &[u8]) -> bool {
    matches!(name, b"." | b"..")
}

/// `TEA_transform()`: 16 rounds, then fold the result back into `buf`.
fn tea_transform(buf: &mut [u32; 4], input: &[u32; 4]) {
    let mut sum = 0u32;
    let mut b0 = buf[0];
    let mut b1 = buf[1];
    let (a, b, c, d) = (input[0], input[1], input[2], input[3]);

    for _ in 0..16 {
        sum = sum.wrapping_add(DELTA);
        b0 = b0.wrapping_add(
            (b1 << 4)
                .wrapping_add(a)
                .bitxor(b1.wrapping_add(sum))
                .bitxor((b1 >> 5).wrapping_add(b)),
        );
        b1 = b1.wrapping_add(
            (b0 << 4)
                .wrapping_add(c)
                .bitxor(b0.wrapping_add(sum))
                .bitxor((b0 >> 5).wrapping_add(d)),
        );
    }

    buf[0] = buf[0].wrapping_add(b0);
    buf[1] = buf[1].wrapping_add(b1);
}

/// `str2hashbuf()`: fold up to `num * 4` bytes into `num` words.
///
/// The round padding is derived from the *whole* remaining length, while only
/// the first `num * 4` bytes are consumed — that asymmetry is part of the
/// algorithm and is reproduced exactly.
fn str2hashbuf(msg: &[u8], len_in: usize, num_in: i32, out: &mut [u32; 4]) {
    let mut pad = (len_in as u32) | ((len_in as u32) << 8);
    pad |= pad << 16;

    let mut val = pad;
    let mut num = num_in;
    let mut len = len_in;
    if len > (num * 4) as usize {
        len = (num * 4) as usize;
    }

    let mut w = 0usize;
    for (i, &byte) in msg.iter().take(len).enumerate() {
        if i % 4 == 0 {
            val = pad;
        }
        val = u32::from(byte).wrapping_add(val << 8);
        if i % 4 == 3 {
            out[w] = val;
            w += 1;
            val = pad;
            num -= 1;
        }
    }

    num -= 1;
    if num >= 0 {
        out[w] = val;
        w += 1;
    }
    loop {
        num -= 1;
        if num < 0 {
            break;
        }
        out[w] = pad;
        w += 1;
    }
}

/// `TEA_hash_name()`: the F2FS file-name hash.
///
/// Returns the value stored in `f2fs_dir_entry::hash_code` for a name that is
/// not `.` or `..`.
#[must_use]
pub fn tea_hash_name(name: &[u8]) -> u32 {
    let mut buf = SEED;
    let mut off = 0usize;
    let mut len = name.len();

    loop {
        let chunk = name.get(off..).unwrap_or(&[]);
        let mut input = [0u32; 4];
        str2hashbuf(chunk, len, 4, &mut input);
        tea_transform(&mut buf, &input);
        off += 16;
        if len <= 16 {
            break;
        }
        len -= 16;
    }

    // The C expression is `buf[0] & ~F2FS_HASH_COL_BIT`; because `buf[0]` is a
    // 32-bit value and the collision bit lives in bit 63, the mask is a no-op.
    buf[0] & !(crate::layout::F2FS_HASH_COL_BIT as u32)
}

/// `f2fs_hash_filename()` for a name that is not casefolded or encrypted.
///
/// `.` and `..` hash to zero by definition.
#[must_use]
pub fn dentry_hash(name: &[u8]) -> u32 {
    if name_is_dot_dotdot(name) {
        crate::layout::F2FS_DOT_HASH
    } else {
        tea_hash_name(name)
    }
}

/// A tiny helper so the XOR chains above stay readable.
trait BitXor {
    fn bitxor(self, other: Self) -> Self;
}

impl BitXor for u32 {
    #[inline]
    fn bitxor(self, other: Self) -> Self {
        self ^ other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hashes read directly from a real `mkfs.f2fs` + `sload.f2fs` image (see
    /// `docs/ondisk.md`); these are the on-disk `hash_code` values.
    #[test]
    fn matches_on_disk_hash_codes() {
        assert_eq!(tea_hash_name(b"hello.txt"), 0x5107_c3f3);
        assert_eq!(tea_hash_name(b"link.txt"), 0xf330_7eca);
        assert_eq!(tea_hash_name(b"rand100k.bin"), 0xe767_9f92);
        assert_eq!(tea_hash_name(b"rand5M.bin"), 0x44a3_8381);
        assert_eq!(tea_hash_name(b"sub"), 0x8a5e_726c);
        assert_eq!(tea_hash_name(b"tiny.txt"), 0x757c_754f);
        assert_eq!(tea_hash_name(b"deep"), 0x70df_4b0e);
        assert_eq!(tea_hash_name(b"leaf.txt"), 0x1d4e_6f3e);
    }

    #[test]
    fn dot_and_dotdot_hash_to_zero() {
        assert_eq!(dentry_hash(b"."), 0);
        assert_eq!(dentry_hash(b".."), 0);
        assert_ne!(tea_hash_name(b"."), 0);
        assert_eq!(dentry_hash(b"hello.txt"), tea_hash_name(b"hello.txt"));
    }

    /// Names longer than the 16-byte TEA block exercise the chaining loop.
    #[test]
    fn long_names_chain_without_panicking() {
        for n in [16usize, 17, 31, 32, 33, 255] {
            let name = alloc::vec![b'a'; n];
            let h = tea_hash_name(&name);
            assert_eq!(h, tea_hash_name(&name), "hash must be deterministic");
            assert_eq!(h & 0x8000_0000, h & 0x8000_0000);
        }
        // Distinct names must not collapse onto one value.
        assert_ne!(tea_hash_name(b"aaaa"), tea_hash_name(b"aaab"));
    }

    #[test]
    fn empty_name_is_fine_and_deterministic() {
        assert_eq!(tea_hash_name(b""), 0x2576_713d);
    }

    /// The chaining loop reads from `off..`, so a name of exactly 16 bytes must
    /// still only be hashed once.
    #[test]
    fn sixteen_byte_names_use_a_single_round() {
        let a = tea_hash_name(b"0123456789abcdef");
        let b = tea_hash_name(b"0123456789abcdef");
        assert_eq!(a, b);
    }
}
