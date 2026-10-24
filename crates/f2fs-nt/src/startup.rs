// SPDX-License-Identifier: GPL-2.0-only
//! What `rsbegin.o` wants, on i386, so that it does not drag the C runtime in behind it.
//!
//! rustc links mingw's `rsbegin.o`/`rsend.o` into a `windows-gnu` image as the self-contained CRT
//! startup.  On i386 `rsbegin.o` references `__register_frame_info`, which is served by
//! `libgcc_eh.a`'s `unwind-dw2-fde.o` -- GCC's DWARF unwinder -- and that object references `malloc`,
//! `free`, `abort` and `_CRT_MT`, which pull in msvcrt and KERNEL32.  The result is a driver image
//! importing two user-mode DLLs, which a kernel loader refuses.
//!
//! `--as-needed` cannot help: `rsbegin.o` is an **object**, and objects are linked unconditionally.
//! `link-self-contained=no` did not remove it either, measured rather than assumed.
//!
//! So the one reference that starts the chain is satisfied here, by a function that does nothing --
//! and *should* do nothing: registering unwind frames is a user-mode concern that means nothing in a
//! kernel image that cannot unwind, because it is built with `panic=abort` and has its own panic
//! handler.  `__main` is the C runtime's static-initialiser hook, equally meaningless without a C
//! runtime; `__deregister_frame_info` is its counterpart.
//!
//! The linker map is the evidence for all of this:
//! `rsbegin.o (__register_frame_info)` -> `libgcc_eh.a(unwind-dw2-fde.o)` (abort) ->
//! `libmsvcrt.a` -> `libkernel32.a`.  Break the first link and the rest of the chain is not pulled.
//!
//! None of this is needed on x86-64, whose image was clean from the start: its startup object does
//! not reference the frame-registration hooks.

/// `__register_frame_info`: a no-op, as it can only be in an image that cannot unwind.
#[cfg(all(windows, target_pointer_width = "32"))]
#[unsafe(no_mangle)]
pub extern "C" fn __register_frame_info(_begin: *const u8, _object: *mut u8) {}

/// `__deregister_frame_info`: the counterpart, and equally a no-op.
#[cfg(all(windows, target_pointer_width = "32"))]
#[unsafe(no_mangle)]
pub extern "C" fn __deregister_frame_info(_begin: *const u8) {}

/// `__main`: the C runtime's static-initialiser hook.  There is no C runtime, and nothing to
/// initialise.
#[cfg(all(windows, target_pointer_width = "32"))]
#[unsafe(no_mangle)]
pub extern "C" fn __main() {}
