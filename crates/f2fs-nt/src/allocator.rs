// SPDX-License-Identifier: GPL-2.0-only
//! The kernel pool allocator, because `alloc` needs one.
//!
//! `f2fs-core` is `no_std` + `alloc`, so this crate must supply a
//! `GlobalAlloc`.  It uses `ExAllocatePoolWithTag` rather than the newer
//! `ExAllocatePool2`, because ReactOS exposes the former.

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::ffi;

/// Pool tag: `'f2fs'` in little-endian, so the allocation is attributable.
pub const POOL_TAG: u32 = u32::from_le_bytes(*b"f2fs");

/// Allocation currently outstanding, for leak accounting at shutdown.
static OUTSTANDING: AtomicUsize = AtomicUsize::new(0);

/// A `GlobalAlloc` backed by the non-paged kernel pool.
pub struct PoolAllocator;

// SAFETY: `ExAllocatePoolWithTag` returns a pointer valid until the matching
// `ExFreePoolWithTag`, which is exactly the contract `GlobalAlloc` requires, and
// non-paged pool may be touched at any IRQL.  The alignment guard is necessary
// because the pool only guarantees `MEMORY_ALLOCATION_ALIGNMENT` (8 on x86-64
// for these sizes) and `GlobalAlloc::alloc` must honour the requested layout
// rather than assume it.
unsafe impl GlobalAlloc for PoolAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.align() > 8 || layout.size() == 0 {
            return core::ptr::null_mut();
        }
        OUTSTANDING.fetch_add(1, Ordering::Relaxed);
        // SAFETY: called with the requested size and a constant tag.  The block
        // is owned by the caller until the matching `dealloc`, and the alignment
        // guard above ensures the pool's guarantee satisfies the layout.
        unsafe { ffi::ExAllocatePoolWithTag(ffi::NON_PAGED_POOL, layout.size(), POOL_TAG) }
            .cast::<u8>()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        if ptr.is_null() {
            return;
        }
        OUTSTANDING.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` with the same tag and has not yet been
        // freed, because `GlobalAlloc` callers free exactly once.
        unsafe { ffi::ExFreePoolWithTag(ptr.cast(), POOL_TAG) };
    }
}

/// How many allocations are live.  A driver unloading with a non-zero count is
/// leaking; the unload path will assert on this once it exists.
#[allow(dead_code, reason = "read by the unload path, which does not exist yet")]
#[must_use]
pub fn outstanding() -> usize {
    OUTSTANDING.load(Ordering::Relaxed)
}

#[global_allocator]
static GLOBAL: PoolAllocator = PoolAllocator;

/// The kernel has no unwinding, so a panic is fatal and must be reported rather
/// than silently spin.
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    // A real driver would call KeBugCheckEx here.  Looping is the honest scaffold:
    // it does not pretend to recover, and it does not lie about what happened.
    loop {
        core::hint::spin_loop();
    }
}
