// SPDX-License-Identifier: GPL-2.0-only
#![cfg_attr(not(windows), allow(unused_variables, reason = "the gate is a kernel primitive; a host build has no kernel to gate against"))]
//! One request at a time against the volume.
//!
//! NT gives a driver **no** serialisation: two threads can be inside `IRP_MJ_CREATE` on the same
//! volume at once, and this driver's mutating path opens a writer, allocates blocks, writes the
//! checkpoint and commits.  Nothing about that is reentrant, and nothing about it fails loudly --
//! two interleaved commits produce a volume that `fsck.f2fs` calls corrupt, hours later, with no
//! error anywhere at the time.  That is the defect this closes.
//!
//! The primitive is a **synchronisation event** used as a binary gate: `KeInitializeEvent` with
//! `SynchronizationEvent` and an initial state of one means the first `KeWaitForSingleObject`
//! consumes the state and returns immediately, and every later one waits until `KeSetEvent` resets
//! it.  It is auto-resetting, which is what makes it a gate rather than a signal.
//!
//! `KEVENT` is **24 bytes on x86-64 and 16 on i386**, measured by `tools/nt-offsets` like every other
//! structure here; the size cannot be guessed because it is a kernel-defined type.
//!
//! A real filesystem would use an `ERESOURCE`, which also gives shared-versus-exclusive acquisition
//! so that readers could proceed in parallel.  This gate makes every operation exclusive, which is
//! correct and slower -- and correctness is the whole point here.  The narrowing to readers-shared is
//! a follow-up with a measurement behind it, not a guess.
//!
//! There is **one** gate, because this driver mounts one volume.  Several volumes would need one per
//! device extension; that is a limit of this shape, stated rather than implied.


use core::cell::UnsafeCell;

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

#[cfg(windows)]
use crate::ffi;

/// The major of the request the running thread is serving.
///
/// The gate cannot ask the kernel "who holds you" portably, so the dispatch entry stores the request's
/// major here before the handler runs and the gate copies it in when it acquires.  That is enough to
/// name a stuck holder (`major=4`, say, rather than silence) on the one volume this driver serves.
#[cfg(windows)]
static CURRENT_MAJOR: AtomicU8 = AtomicU8::new(0);

/// Records the major the current request will run under.  Called once per request, before dispatch.
#[cfg(windows)]
pub fn set_current_major(major: u8) {
    CURRENT_MAJOR.store(major, Ordering::Relaxed);
}

/// A no-op on the host, where `perform`'s tests do not take the kernel gate.
#[cfg(not(windows))]
pub fn set_current_major(_major: u8) {}

/// A binary gate backed by a synchronisation event.
///
/// The two atomics are **diagnostics, not state the gate depends on**: `holder_major` and
/// `holder_since` describe who acquired the event, so a waiter that has been blocked for more than a
/// second can print the holder's request major and how long it has held the gate.  They never change
/// the wait's outcome.
#[repr(C, align(8))]
pub struct Gate {
    event: UnsafeCell<[u8; crate::measured::KEVENT_SIZE]>,
    holder_major: AtomicU8,
    holder_since: AtomicU64,
}

// SAFETY: the event is only touched by the kernel's own event primitives, which serialise access to
// it, and a driver static must be shared.
unsafe impl Sync for Gate {}

impl Gate {
    /// A gate that is initially open.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            event: UnsafeCell::new([0; crate::measured::KEVENT_SIZE]),
            holder_major: AtomicU8::new(0),
            holder_since: AtomicU64::new(0),
        }
    }

    /// Waits until the gate is free, and holds it.
    ///
    /// Waits at `Executive` for `KernelMode` with no timeout and no alertability: this is a
    /// filesystem request at `PASSIVE_LEVEL`, and there is nowhere to return to if it could not wait.
    pub fn acquire(&self) {
        // SAFETY: the event was initialised by `init`, and `KeWaitForSingleObject` takes it mutably
        // only in the sense that it consumes its state; the kernel serialises that.
        #[cfg(windows)]
        unsafe {
            // **One second, then say who is holding the gate.**  A binary event has no owner to ask
            // the kernel for, so without this a stuck gate is indistinguishable from a slow disk: the
            // serial simply stops after `read: buffered`.  The timeout does not change the wait's
            // semantics -- it just gives the loop a chance to print, then it waits again.
            let mut timeout = ffi::LargeInteger { QuadPart: -10_000_000 };
            loop {
                let status = ffi::KeWaitForSingleObject(
                    self.event.get().cast(),
                    ffi::EXECUTIVE,
                    ffi::KERNEL_MODE,
                    false,
                    &timeout,
                );
                if status != crate::status::STATUS_TIMEOUT {
                    break;
                }
                self.report_stuck();
                timeout.QuadPart = -10_000_000;
            }
            let mut now: i64 = 0;
            ffi::KeQuerySystemTime(&mut now);
            self.holder_major.store(CURRENT_MAJOR.load(Ordering::Relaxed), Ordering::Relaxed);
            self.holder_since.store(now as u64, Ordering::Relaxed);
        }
        // On a host there is no kernel and no concurrency inside `perform`'s own tests, so the gate
        // is a no-op; the struct still exists so that callers do not need `cfg` of their own.
    }

    /// Prints the holder's request major and how long it has held the gate.
    #[cfg(windows)]
    fn report_stuck(&self) {
        use core::fmt::Write;

        let mut now: i64 = 0;
        // SAFETY: `KeQuerySystemTime` writes one `i64` into a live local.
        unsafe { ffi::KeQuerySystemTime(&mut now) };
        let since = self.holder_since.load(Ordering::Relaxed);
        let seconds = if since == 0 { 0 } else { ((now as u64).saturating_sub(since)) / 10_000_000 };
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs: gate wait stuck; holder major={} for {} s\n",
            self.holder_major.load(Ordering::Relaxed),
            seconds
        );
        // SAFETY: NUL-terminated by `as_c_str`, and this runs before any completion.
        unsafe { ffi::DbgPrint(line.as_c_str()) };
    }

    /// Releases the gate, waking one waiter if there is one.
    pub fn release(&self) {
        // SAFETY: as above; `KeSetEvent` with no increment and no wait is the binary-signal form.
        #[cfg(windows)]
        unsafe {
            self.holder_since.store(0, Ordering::Relaxed);
            ffi::KeSetEvent(self.event.get().cast(), 0, false)
        };
    }

    /// Initialises the underlying event.  Must be called once, before any `acquire`.
    ///
    /// # Safety
    /// Call exactly once per gate, at `PASSIVE_LEVEL`, before the gate is first used.
    pub unsafe fn init(&self) {
        // SAFETY: the caller guarantees this is the first and only initialisation.
        #[cfg(windows)]
        unsafe {
            ffi::KeInitializeEvent(
                self.event.get().cast(),
                ffi::SYNCHRONIZATION_EVENT,
                true,
            );
        }
    }
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

/// The volume's gate.  One volume, one gate -- see the module documentation.
pub static VOLUME: Gate = Gate::new();

/// Held while a request is inside the volume; releases on drop, so an early return cannot leak it.
pub struct Held(());

impl Drop for Held {
    fn drop(&mut self) {
        VOLUME.release();
    }
}

/// Waits for exclusive use of the volume for as long as the returned value lives.
#[must_use]
pub fn enter() -> Held {
    VOLUME.acquire();
    Held(())
}
