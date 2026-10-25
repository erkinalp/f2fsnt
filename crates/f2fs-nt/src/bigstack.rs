// SPDX-License-Identifier: GPL-2.0-only
//! A stack big enough for `f2fs-core`'s frames.
//!
//! The core holds on-disk structures **by value** -- their size *is* the disk layout, and the crate is
//! `forbid(unsafe_code)`, so there is no zero-copy way for it to avoid the temporaries.  A mount wants
//! several kilobytes of stack at once (`Superblock`, `Checkpoint`, `Sit` are each one to four), and an
//! i386 kernel dispatch handler has **twelve kilobytes in total**.  The first real mount faulted in
//! `__alloca`, which is what a large frame calls to touch its stack pages.
//!
//! Reshaping the core's whole interface to take destinations is the honest long-term fix and a large
//! one (see `docs/nt-integration.md`).  This is the contained alternative: the handlers that need the
//! room run on a stack of their own.
//!
//! **Serialised by construction.**  The stack is allocated per call but the callers hold the volume
//! gate, so only one runs at a time; if that ever stops being true this needs a per-CPU stack instead.

use core::ffi::c_void;

/// 256 KiB: the deepest path measured so far (a directory listing, which mounts, walks NAT and reads each
/// entry's inode) overran 64 KiB -- the symptom was not a stack fault but a **pool corruption** assertion,
/// because a stack that grows past the bottom of its block writes into the allocator's own header.
const BYTES: usize = 256 * 1024;

/// Bytes at the bottom of the block that must still hold [`CANARY_BYTE`] afterwards.
///
/// A stack overrun in a pool block corrupts the pool, and the pool's complaint arrives later and somewhere
/// else -- three rounds went into chasing that.  The canary turns it into a fact about *this* call.
const CANARY: usize = 256;
/// What the canary holds.
const CANARY_BYTE: u8 = 0xA5;

/// `'f2fs'` little-endian, as the pool-tag convention wants.
const TAG: u32 = 0x7366_3266;

/// Runs `body(arg)` on a 64 KiB pool stack and returns its `NTSTATUS`.
///
/// # Safety
/// Must be called at `PASSIVE_LEVEL` with interrupts enabled, and not concurrently with another call.
/// The caller's own frame stays where it is and is reachable from the new stack, so `arg` may point at
/// a local -- but the body must not let anything outlive the call that refers to it.
#[cfg(target_arch = "x86")]
#[allow(unsafe_code)]
pub unsafe fn run_status(
    arg: *mut c_void,
    body: unsafe extern "system" fn(*mut c_void) -> i32,
) -> Option<i32> {
    // SAFETY: the pool type and tag are constants, and the size is a fixed constant.
    let stack = unsafe {
        crate::ffi::ExAllocatePoolWithTag(crate::ffi::NON_PAGED_POOL, BYTES, TAG)
    };
    if stack.is_null() {
        return None;
    }
    // The new stack grows down, so start at the *top*, and keep the call 16-byte aligned.
    let top = ((stack as usize) + BYTES) & !15usize;
    // Paint the bottom of the block, so an overrun is visible here rather than as a pool assertion later.
    // SAFETY: the allocation is `BYTES` long and the canary is inside it.
    unsafe { core::ptr::write_bytes(stack, CANARY_BYTE, CANARY) };
    let result: i32;
    // SAFETY: this is the whole point of the module -- switch to a known-good stack, call one
    // `extern "system"` function that saves and restores the callee-saved registers itself, and switch
    // back.  `esp` is restored before anything else runs; `ebp` is callee-saved and untouched here, so
    // the compiler's frame pointer (if any) is still valid when it resumes.
    unsafe {
        // `ebx` holds the saved stack pointer: with `clobber_abi` every output must name a concrete
        // register, and `ebx` is callee-saved so the called body will preserve the value.
        core::arch::asm!(
            "mov ebx, esp",
            "mov esp, {top}",
            "push {arg}",
            "call {body}",
            "mov esp, ebx",
            top = in(reg) top,
            arg = in(reg) arg,
            body = in(reg) body,
            out("eax") result,
            out("ebx") _,
            clobber_abi("system"),
        );
        // Checked before the block goes back, while the evidence still exists.  A broken canary means the
        // handler used more than `BYTES` of stack and has already written into the pool header; saying so
        // once, at PASSIVE, before the free, is the most useful thing this function can do about it.
        let mut overrun = false;
        for i in 0..CANARY {
            // SAFETY: inside the allocation, as above.
            if unsafe { *stack.cast::<u8>().add(i) } != CANARY_BYTE {
                overrun = true;
                break;
            }
        }
        // Freeing a block whose canary is gone would hand the allocator a corrupted header, which is
        // exactly the pool assertion this replaced.  Leaking it is the lesser harm, and a leak is
        // visible in the free-pool totals in a way a corrupted heap is not.
        if !overrun {
            crate::ffi::ExFreePoolWithTag(stack, TAG);
        }
    }
    Some(result)
}

/// Non-x86 targets call the body directly: their kernel stack is larger and this module's reason for
/// existing is the i386 budget.  (x86-64 has the same shape of problem at 24 KiB; when it is measured,
/// this becomes a second implementation rather than an assumption.)
///
/// # Safety
/// As [`run_status`].
#[cfg(not(target_arch = "x86"))]
#[allow(unsafe_code)]
pub unsafe fn run_status(
    arg: *mut c_void,
    body: unsafe extern "system" fn(*mut c_void) -> i32,
) -> Option<i32> {
    // SAFETY: delegated to the caller.
    Some(unsafe { body(arg) })
}
