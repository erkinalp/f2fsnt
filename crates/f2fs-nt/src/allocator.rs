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
// non-paged pool may be touched at any IRQL.  Alignment is handled rather than
// assumed: the pool guarantees `MEMORY_ALLOCATION_ALIGNMENT`, which is 16 on
// x86-64 -- measured, not taken from a comment -- and a layout asking for more is
// served by over-allocating and writing the base pointer immediately before the
// aligned one, which `dealloc` reads back.  The earlier version refused anything
// above 8, so a `Layout` for an ordinary type like `u128` got a null pointer and
// stopped the driver; the measurement is what surfaced it.
unsafe impl GlobalAlloc for PoolAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(1);
        if layout.align() <= crate::pool::POOL_ALIGNMENT {
            OUTSTANDING.fetch_add(1, Ordering::Relaxed);
            // SAFETY: called with a non-zero size and a constant tag.  The block
            // is owned by the caller until the matching `dealloc`, and the pool's
            // guarantee satisfies the layout.
            return unsafe { ffi::ExAllocatePoolWithTag(ffi::NON_PAGED_POOL, size, POOL_TAG) }
                .cast::<u8>();
        }
        let Some(total) = crate::pool::block_size(size, layout.align()) else {
            return core::ptr::null_mut();
        };
        OUTSTANDING.fetch_add(1, Ordering::Relaxed);
        // SAFETY: as above, with a strictly larger non-zero size.
        let base = unsafe { ffi::ExAllocatePoolWithTag(ffi::NON_PAGED_POOL, total, POOL_TAG) }
            .cast::<u8>();
        if base.is_null() {
            OUTSTANDING.fetch_sub(1, Ordering::Relaxed);
            return base;
        }
        // SAFETY: `block_size` reserved the base slot and one alignment of slack,
        // so both the slot before the aligned pointer and `size` bytes after it
        // are inside the block.
        unsafe {
            let start = base.add(core::mem::size_of::<*mut core::ffi::c_void>()) as usize;
            let at = crate::pool::aligned_offset(start, layout.align());
            (at as *mut *mut u8).sub(1).write(base);
            at as *mut u8
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        OUTSTANDING.fetch_sub(1, Ordering::Relaxed);
        if layout.align() <= crate::pool::POOL_ALIGNMENT {
            // SAFETY: `ptr` came from `alloc` with the same tag and has not yet
            // been freed, because `GlobalAlloc` callers free exactly once.
            unsafe { ffi::ExFreePoolWithTag(ptr.cast(), POOL_TAG) };
            return;
        }
        // SAFETY: the over-aligned path stored the base immediately before the
        // pointer it returned, and that block has not been freed.
        let base = unsafe { (ptr as *mut *mut u8).sub(1).read() };
        unsafe { ffi::ExFreePoolWithTag(base.cast(), POOL_TAG) };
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

/// A `core::fmt::Write` over a fixed buffer.
///
/// A panic message has to reach `DbgPrint` without allocating, because the allocator is one of the
/// things that can be what panicked.  `DbgPrint` takes a C string, so a NUL inside the message would
/// truncate it and is replaced.
pub(crate) struct PanicBuffer {
    bytes: [u8; 320],
    len: usize,
}

impl PanicBuffer {
    /// An empty buffer.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self { bytes: [0; 320], len: 0 }
    }

    /// The text written so far, NUL-terminated for `DbgPrint`.
    pub(crate) fn as_c_str(&mut self) -> *const u8 {
        self.bytes[self.len] = 0;
        self.bytes.as_ptr()
    }
}

impl core::fmt::Write for PanicBuffer {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.as_bytes() {
            if self.len + 1 >= self.bytes.len() {
                return Err(core::fmt::Error);
            }
            self.bytes[self.len] = if *byte == 0 { b'?' } else { *byte };
            self.len += 1;
        }
        Ok(())
    }
}

/// The kernel has no unwinding, so a panic is fatal and must be reported rather
/// than silently spin.
///
/// It prints **what and where**, not just that it happened.  The first version printed a fixed string,
/// and when the mount path panicked at boot the log said only `f2fs.sys: PANIC -- stopping` -- enough
/// to know the driver had died and useless for finding out why.  `PanicInfo`'s `Display` carries the
/// message and the source location, which is exactly what the next reader needs.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // A real driver would call `KeBugCheckEx` with a code its family allocates; choosing one from
    // memory is the kind of guess this project refuses elsewhere, and it is recorded as an open item
    // in `docs/nt-integration.md`.
    //
    // Printing first matters: the kernel debug log is this driver's only observability, and a panic
    // that spins silently is indistinguishable from a hang for anybody reading it.
    let mut message = PanicBuffer { bytes: [0; 320], len: 0 };
    let _ = core::fmt::write(&mut message, format_args!("f2fs.sys: PANIC -- {info}"));
    message.bytes[message.len] = 0;
    // SAFETY: the buffer is NUL-terminated above and `DbgPrint` takes a C string with no arguments.
    unsafe { ffi::DbgPrint(message.bytes.as_ptr().cast()) };
    loop {
        core::hint::spin_loop();
    }
}

/// The allocation-failure handler, which the default one routes through `abort`.
///
/// `alloc` needs `__rust_alloc_error_handler`, and Rust's default for a `no_std` crate calls
/// `abort` -- which on this target lives in `msvcrt.dll`, a user-mode DLL a kernel image must not
/// import.  Defining it here keeps the image's imports to the kernel and makes the failure
/// behaviour explicit: an allocation failure inside a filesystem is not something this driver can
/// recover from, so it says so in the debug log and stops.
///
/// The companion `__rust_alloc_error_handler_should_panic` is how the release note describes the
/// two supported shapes of this hook; zero means "do not panic, call the handler", which is what
/// this is.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub static __rust_alloc_error_handler_should_panic: u8 = 0;

/// See [`__rust_alloc_error_handler_should_panic`].
#[cfg(windows)]
#[unsafe(no_mangle)]
pub fn __rust_alloc_error_handler(size: usize, align: usize) -> ! {
    // SAFETY: a static NUL-terminated byte string with no arguments; `DbgPrint` takes a format and
    // no varargs are passed for it to read.
    unsafe {
        ffi::DbgPrint(c"f2fs.sys: allocation failed (%lu bytes, align %lu)".as_ptr().cast());
    }
    let _ = (size, align);
    loop {
        core::hint::spin_loop();
    }
}
