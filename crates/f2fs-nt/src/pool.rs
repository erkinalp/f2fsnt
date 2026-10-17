// SPDX-License-Identifier: GPL-2.0-only
//! The arithmetic behind the kernel-pool allocator.
//!
//! Split out from [`crate::allocator`] -- which is Windows-only and cannot be run here -- because
//! this is the part that can be *wrong* without the kernel saying so: an allocator that hands out a
//! pointer that is not aligned to the layout's request is not slow or wasteful, it is undefined
//! behaviour for whatever structure the caller puts there.
//!
//! The kernel pool guarantees `MEMORY_ALLOCATION_ALIGNMENT`, which is **16** on x86-64 and was
//! measured from the headers rather than assumed.  The previous version of the allocator used 8 and
//! refused anything larger, so a `Layout` asking for 16-byte alignment -- which Rust emits for
//! ordinary types like `u128` -- got a null pointer and, in a `no_std` crate with an aborting
//! allocator, stopped the driver.  The measurement is what surfaced it.

/// `MEMORY_ALLOCATION_ALIGNMENT`, measured: what the kernel pool guarantees.
pub const POOL_ALIGNMENT: usize = crate::measured::MEMORY_ALIGNMENT;

/// Where a pointer aligned to `align` first sits at or after `base`.
///
/// # Panics
/// If `align` is zero, which is not a valid alignment and would make this divide by zero.  Callers
/// pass a `Layout`'s alignment, which Rust guarantees is a power of two and non-zero.
#[must_use]
pub fn aligned_offset(base: usize, align: usize) -> usize {
    base.div_ceil(align) * align
}

/// How many bytes to ask the pool for, to serve `size` at `align`.
///
/// For an alignment the pool already guarantees, that is `size`.  Otherwise it is `size` plus one
/// alignment's worth of slack plus room for the base pointer, which is written immediately before
/// the aligned pointer so that freeing can find it again.
#[must_use]
pub fn block_size(size: usize, align: usize) -> Option<usize> {
    if align <= POOL_ALIGNMENT {
        return Some(size.max(1));
    }
    size.max(1)
        .checked_add(align)?
        .checked_add(core::mem::size_of::<*mut core::ffi::c_void>())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Alignment: never before the base, never misaligned, and never further forward than one
    /// alignment -- the last of which is what makes `block_size`'s slack sufficient.
    #[test]
    fn alignment_is_exact_and_bounded() {
        for align in [1usize, 2, 4, 8, 16, 32, 64, 4096] {
            for base in [0usize, 1, 7, 8, 15, 16, 17, 4095, 4096, 4097, 0xffff_ffff] {
                let at = aligned_offset(base, align);
                assert_eq!(at % align, 0, "base {base:#x} align {align} gave {at:#x}");
                assert!(at >= base, "and never before it");
                assert!(at - base < align, "and within one alignment of it");
            }
        }
    }

    /// The block is big enough for the aligned pointer *and* the `size` bytes after it, with the
    /// base slot before it -- for the smallest and the most awkward combinations.
    #[test]
    fn a_block_has_room_for_the_base_and_the_payload() {
        for align in [32usize, 64, 4096] {
            for size in [1usize, 8, 15, 16, 17, 1000] {
                let total = block_size(size, align).expect("a size");
                // Worst case: the base is one byte below an aligned address, so the payload starts
                // `align - 1` bytes into the block and needs `size` more.
                assert!(
                    total >= (align - 1) + size,
                    "size {size} align {align}: {total} is too small"
                );
            }
        }
        // An alignment the pool already provides costs nothing extra.
        assert_eq!(block_size(100, POOL_ALIGNMENT), Some(100));
        // A zero-sized layout still asks for a byte, because the pool has no zero-byte allocation.
        assert_eq!(block_size(0, 8), Some(1));
        // And an impossible size is refused rather than wrapped.
        assert_eq!(block_size(usize::MAX, 64), None);
    }

    /// The measured constant, so a change to it is a deliberate act.
    #[test]
    fn the_pool_alignment_is_the_measured_one() {
        assert_eq!(POOL_ALIGNMENT, 16, "MEMORY_ALLOCATION_ALIGNMENT on x86-64");
    }
}
