// SPDX-License-Identifier: GPL-2.0-only
//! Bitmap helpers matching the kernel's `f2fs_test_bit` / `f2fs_set_bit`.
//!
//! The kernel's `f2fs_test_bit`/`f2fs_set_bit` operate on a `char *` and index
//! bits in **little-endian bit order within each byte** (LSB of byte 0 is bit
//! 0), unlike the generic `test_bit` which works on `unsigned long`.  The
//! version bitmaps and validity maps are stored with the byte-oriented helpers,
//! so getting this wrong silently selects the wrong SIT/NAT copy or the wrong
//! valid-block set.

/// Tests bit `nr` with F2FS's byte-oriented convention.
#[must_use]
pub fn test_bit(nr: usize, addr: &[u8]) -> bool {
    let byte = nr >> 3;
    byte < addr.len() && (addr[byte] >> (nr & 7)) & 1 == 1
}

/// Sets bit `nr` with F2FS's byte-oriented convention.
///
/// Returns `true` if the bit was newly set.
pub fn set_bit(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (nr & 7);
    let was = addr[byte] & mask != 0;
    addr[byte] |= mask;
    !was
}

/// Clears bit `nr` with F2FS's byte-oriented convention.
pub fn clear_bit(nr: usize, addr: &mut [u8]) -> bool {
    let byte = nr >> 3;
    if byte >= addr.len() {
        return false;
    }
    let mask = 1u8 << (nr & 7);
    let was = addr[byte] & mask != 0;
    addr[byte] &= !mask;
    was
}

/// Toggles bit `nr` (the kernel's `f2fs_change_bit`).
pub fn change_bit(nr: usize, addr: &mut [u8]) {
    let byte = nr >> 3;
    if byte < addr.len() {
        addr[byte] ^= 1u8 << (nr & 7);
    }
}

/// Counts set bits, used for `valid_map` accounting.
#[must_use]
pub fn count_ones(addr: &[u8], bits: usize) -> usize {
    let whole = bits / 8;
    let mut n: usize = addr[..whole.min(addr.len())]
        .iter()
        .map(|b| b.count_ones() as usize)
        .sum();
    for i in whole * 8..bits {
        if test_bit(i, addr) {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_order_is_lsb_first_within_byte() {
        let mut bm = [0u8; 4];
        set_bit(0, &mut bm);
        assert_eq!(bm[0], 0x01);
        set_bit(7, &mut bm);
        assert_eq!(bm[0], 0x81);
        set_bit(8, &mut bm);
        assert_eq!(bm[1], 0x01);
        assert!(test_bit(0, &bm) && test_bit(7, &bm) && test_bit(8, &bm));
        assert!(!test_bit(1, &bm));
        clear_bit(7, &mut bm);
        assert_eq!(bm[0], 0x01);
        change_bit(1, &mut bm);
        assert_eq!(bm[0], 0x03);
        assert_eq!(count_ones(&bm, 16), 3);
    }

    #[test]
    fn out_of_range_is_not_a_panic() {
        let bm = [0u8; 1];
        assert!(!test_bit(64, &bm));
        let mut bm2 = [0u8; 1];
        assert!(!set_bit(64, &mut bm2));
    }
}
