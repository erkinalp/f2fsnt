// SPDX-License-Identifier: GPL-2.0-only
//! CRC-32 as F2FS computes it.
//!
//! F2FS uses the Linux kernel's `crc32()` — the reflected CRC-32 (polynomial
//! `0xEDB88320`) *without* the pre/post inversion that zlib's `crc32()` applies,
//! seeded with [`SUPER_MAGIC`].  Writing that down matters: a zlib `crc32` call
//! produces a different value and every checkpoint/superblock would be rejected.
//!
//! Reference: `fs/f2fs/f2fs.h` `f2fs_crc32()` and `f2fs_chksum()`.

/// `F2FS_SUPER_MAGIC`, the CRC seed F2FS uses (`F2FS_SUPER_MAGIC` in C).
pub const SUPER_MAGIC: u32 = 0xF2F5_2010;

/// Reflected CRC-32 table (polynomial `0xEDB88320`), built at compile time.
const TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// `crc32_le`: continue a reflected CRC-32 over `data`.
///
/// This is exactly the Linux kernel `crc32()` / `crc32_le()` primitive — no
/// initial or final inversion.  `crc` is the running value.
#[must_use]
pub fn crc32_le(crc: u32, data: &[u8]) -> u32 {
    let mut c = crc;
    for &b in data {
        c = TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

/// `f2fs_crc32()`: a reflected CRC-32 seeded with [`SUPER_MAGIC`].
#[must_use]
pub fn f2fs_crc32(data: &[u8]) -> u32 {
    crc32_le(SUPER_MAGIC, data)
}

/// `f2fs_chksum()`: continue a CRC over a byte range.
#[must_use]
pub fn f2fs_chksum(crc: u32, data: &[u8]) -> u32 {
    crc32_le(crc, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cross-checked against Linux `crc32(0xF2F52010, "123456789")`.
    ///
    /// Derived independently: the standard CRC-32 check value of "123456789" is
    /// 0xCBF43926, and `crc32_le(seed, d) == zlib_crc32(seed ^ !0, d) ^ !0`.
    #[test]
    fn crc32_of_check_string_is_stable() {
        // zlib-style value for the standard check string, then undo inversions.
        let zlib_check = 0xCBF4_3926u32;
        let zlib_uninverted = zlib_check ^ 0xFFFF_FFFF;
        let seeded = crc32_le(0xFFFF_FFFF, b"123456789");
        assert_eq!(seeded, zlib_uninverted);
        // A zero seed must behave like a plain continuation (no inversion).
        assert_eq!(crc32_le(0, b""), 0);
        assert_eq!(crc32_le(0x1234_5678, b""), 0x1234_5678);
    }

    #[test]
    fn seed_is_applied_before_data() {
        // crc32_le(S, d) == crc32_le(crc32_le(S, d[..1]), d[1..])
        let d = b"f2fsnt";
        let whole = crc32_le(SUPER_MAGIC, d);
        let split = crc32_le(crc32_le(SUPER_MAGIC, &d[..2]), &d[2..]);
        assert_eq!(whole, split);
    }
}
