// SPDX-License-Identifier: GPL-2.0-only
//! Bitmap helpers, in F2FS's **two** bit conventions.
//!
//! F2FS does not use one convention.  It uses two, and mixing them is a bug that
//! survives almost every test because the most common bitmap operations are
//! order-independent:
//!
//! * Counting set bits (which is what free-space accounting and the SIT
//!   self-consistency check do) gives the same answer either way.
//! * An all-zero bitmap — which is what a freshly formatted volume's
//!   SIT/NAT version bitmaps are — gives the same answer either way.
//!
//! Both helpers therefore have the convention in their name, and the
//! `[f2fs_test_bit]`/`[test_bit_le]` split below is deliberate rather than
//! stylistic.
//!
//! # MSB-first: `f2fs_test_bit` / `f2fs_set_bit`
//!
//! From `fs/f2fs/segment.c`:
//!
//! ```text
//!  * f2fs_set_bit makes MSB and LSB reversed in a byte.
//!  *
//!  *   f2fs_set_bit(0, bitmap) => 1000 0000
//!  *   f2fs_set_bit(7, bitmap) => 0000 0001
//! ```
//!
//! Used by:
//!
//! * the SIT entry's `valid_map` — `f2fs_test_bit(blkofs, se->cur_valid_map)`
//!   (`fs/f2fs/segment.c`);
//! * the SIT **and** NAT copy-selector version bitmaps —
//!   `f2fs_test_bit(offset, sit_i->sit_bitmap)` (`fs/f2fs/segment.h`).
//!
//! # LSB-first: `test_bit_le`
//!
//! The kernel's generic little-endian helper.  Used by the directory-entry
//! bitmap — `if (!test_bit_le(bit_pos, d->bitmap))`
//! (`f2fs_find_target_dentry()`, `fs/f2fs/dir.c`) — and by `discard_map`.
//!
//! Getting the *dentry* bitmap wrong would make every directory lookup fail, so
//! it is confirmed empirically as well: a real `sload.f2fs` directory block
//! holds `ff 07` with eleven live slots, and those slots are `0..11` — which is
//! LSB-first.  Note that the *count* is eleven under either convention (MSB-first
//! would use slots 0-7 and 13-15); it is the slot *identities* that differ, which
//! is why a counting check cannot detect a convention error.

/// Tests bit `nr` MSB-first within each byte (`f2fs_test_bit`).
///
/// This is the convention for the SIT `valid_map` and for the SIT/NAT version
/// bitmaps.
#[must_use]
pub fn test_bit_msb(nr: usize, addr: &[u8]) -> bool {
    let byte = nr >> 3;
    byte < addr.len() && (addr[byte] >> (7 - (nr & 7))) & 1 == 1
}

/// Sets bit `nr` MSB-first.  Returns whether it was newly set.
pub fn set_bit_msb(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (7 - (nr & 7));
    let was = addr[byte] & mask != 0;
    addr[byte] |= mask;
    !was
}

/// Clears bit `nr` MSB-first.  Returns whether it was set.
pub fn clear_bit_msb(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (7 - (nr & 7));
    let was = addr[byte] & mask != 0;
    addr[byte] &= !mask;
    was
}

/// Tests bit `nr` LSB-first within each byte (`test_bit_le`).
///
/// This is the convention for the directory-entry bitmap and `discard_map`.
#[must_use]
pub fn test_bit_le(nr: usize, addr: &[u8]) -> bool {
    let byte = nr >> 3;
    byte < addr.len() && (addr[byte] >> (nr & 7)) & 1 == 1
}

/// Sets bit `nr` LSB-first.  Returns whether it was newly set.
pub fn set_bit_le(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (nr & 7);
    let was = addr[byte] & mask != 0;
    addr[byte] |= mask;
    !was
}

/// Clears bit `nr` LSB-first.  Returns whether it was set.
pub fn clear_bit_le(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (nr & 7);
    let was = addr[byte] & mask != 0;
    addr[byte] &= !mask;
    was
}

/// Counts set bits over `bits` bits.
///
/// The result is **independent of bit order**, which is exactly why the SIT
/// self-consistency check cannot detect a wrong convention by itself and needs
/// [`test_bit_msb`] to be right as well.
#[must_use]
pub fn count_ones(addr: &[u8], bits: usize) -> usize {
    let whole = bits / 8;
    let mut n: usize = addr[..whole.min(addr.len())]
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum();
    for i in whole * 8..bits {
        if test_bit_msb(i, addr) {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The documented example from `fs/f2fs/segment.c` — this is the assertion
    /// that pins the MSB-first convention.
    #[test]
    fn msb_first_matches_the_source_comment() {
        let mut bm = [0u8; 4];
        set_bit_msb(0, &mut bm);
        assert_eq!(bm[0], 0b1000_0000, "f2fs_set_bit(0) => 1000 0000");
        let mut bm = [0u8; 4];
        set_bit_msb(7, &mut bm);
        assert_eq!(bm[0], 0b0000_0001, "f2fs_set_bit(7) => 0000 0001");
        let mut bm = [0u8; 4];
        set_bit_msb(8, &mut bm);
        assert_eq!(bm[1], 0b1000_0000);
        assert!(test_bit_msb(0, &[0b1000_0000]));
        assert!(!test_bit_msb(0, &[0b0000_0001]));
        assert!(test_bit_msb(7, &[0b0000_0001]));
    }

    #[test]
    fn lsb_first_is_the_generic_helper() {
        let mut bm = [0u8; 4];
        set_bit_le(0, &mut bm);
        assert_eq!(bm[0], 0b0000_0001);
        set_bit_le(7, &mut bm);
        assert_eq!(bm[0], 0b1000_0001);
        set_bit_le(8, &mut bm);
        assert_eq!(bm[1], 0b0000_0001);
        assert!(test_bit_le(0, &bm) && test_bit_le(7, &bm) && test_bit_le(8, &bm));
        assert!(!test_bit_le(1, &bm));
        clear_bit_le(7, &mut bm);
        assert_eq!(bm[0], 0b0000_0001);
    }

    /// The two conventions disagree on the very first bit, which is the whole
    /// point of naming them.
    #[test]
    fn the_conventions_are_not_interchangeable() {
        let msb = [0b1000_0000u8];
        assert!(test_bit_msb(0, &msb));
        assert!(!test_bit_le(0, &msb));
        let le = [0b0000_0001u8];
        assert!(test_bit_le(0, &le));
        assert!(!test_bit_msb(0, &le));
        // The real dentry block from `sload.f2fs` is `ff 07`.  Both conventions
        // find eleven slots -- only the identities differ:
        //   LSB-first: 0..11
        //   MSB-first: 0..7 plus 13,14,15
        let dentry = [0xFFu8, 0x07];
        let le: alloc::vec::Vec<usize> = (0..16).filter(|i| test_bit_le(*i, &dentry)).collect();
        let msb: alloc::vec::Vec<usize> = (0..16).filter(|i| test_bit_msb(*i, &dentry)).collect();
        assert_eq!(le, (0..11).collect::<alloc::vec::Vec<usize>>(), "sload wrote eleven in a row");
        assert_eq!(msb, alloc::vec![0, 1, 2, 3, 4, 5, 6, 7, 13, 14, 15]);
        assert_ne!(le, msb, "the conventions pick different slots");
        assert_eq!(le.len(), msb.len(), "but the same count");
    }

    /// Counting cannot distinguish the conventions, so it must never be the only
    /// check on a bitmap.
    #[test]
    fn counting_is_order_independent() {
        let a = [0xFFu8, 0x07];
        let mut b = [0u8; 2];
        for i in 0..11 {
            set_bit_msb(i, &mut b);
        }
        assert_eq!(a.iter().map(|x| x.count_ones() as usize).sum::<usize>(), 11);
        assert_eq!(b.iter().map(|x| x.count_ones() as usize).sum::<usize>(), 11);
        assert_eq!(count_ones(&a, 16), 11);
        assert_eq!(count_ones(&b, 16), 11);
        // Same *bytes* seen through the two conventions give different slots...
        let le_a: alloc::vec::Vec<usize> = (0..16).filter(|i| test_bit_le(*i, &a)).collect();
        let msb_a: alloc::vec::Vec<usize> = (0..16).filter(|i| test_bit_msb(*i, &a)).collect();
        assert_ne!(le_a, msb_a);
        // ...while the count is identical, so counting alone proves nothing.
        assert_eq!(le_a.len(), msb_a.len());
        assert_eq!(count_ones(&a, 16), count_ones(&b, 16));
    }

    #[test]
    fn out_of_range_is_not_a_panic() {
        let bm = [0u8; 1];
        assert!(!test_bit_msb(64, &bm));
        assert!(!test_bit_le(64, &bm));
        let mut bm2 = [0u8; 1];
        assert!(!set_bit_msb(64, &mut bm2));
        assert!(!set_bit_le(64, &mut bm2));
    }
}
