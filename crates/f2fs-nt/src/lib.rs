// SPDX-License-Identifier: GPL-2.0-only
//! # f2fs.sys
//!
//! The F2FS filesystem driver for Windows NT and ReactOS.
//!
//! ## What this crate is, and what it is not
//!
//! It is a **scaffold with a complete, testable policy layer and unimplemented
//! IRP handlers**.  Stating that plainly matters: a driver that looks finished
//! and is not is worse than one that admits its boundary.  Concretely:
//!
//! * The **NT tables and constants** (IRP major codes, `FILE_ATTRIBUTE_*`,
//!   volume capability flags) are real, complete and tested on Linux — see
//!   [`majors`] and `f2fs_core::vfs`.  These are what the driver's correctness
//!   actually rests on, and they are checked where they can be.
//! * The **mount decision** ([`mount::probe`]) is real: it delegates to
//!   `f2fs_core::vfs::probe_volume`, so it inherits the verified behaviour for
//!   foreign, damaged, too-small and unsupported volumes.
//! * The **IRP handlers** are declared with their exact NT signatures and are
//!   `todo!()`-free stubs that return `STATUS_NOT_IMPLEMENTED`, so mounting
//!   yields a volume that can be probed but not yet read through.
//! * The **kernel allocator** exists because `alloc` needs one; it is a real
//!   `ExAllocatePoolWithTag` wrapper, not a bump allocator, but it has never run.
//!
//! ## Why `no_std` matters here
//!
//! A driver in the `"Boot file system"` group is loaded before user-mode services
//! exist and may only link `ntoskrnl.exe` and `hal.dll`, so no C runtime and no
//! external crate graph.  `f2fs-core` is `no_std` + `alloc` with zero
//! dependencies precisely so this crate can be thin.
//!
//! Reproduce the compile verification with:
//!
//! ```text
//! cargo check --release -p f2fs-nt --target x86_64-pc-windows-msvc
//! ```
//!
//! `--release` is required, not cosmetic: the workspace's release profile sets
//! `panic = "abort"`, and a `no_std` target cannot unwind through `GlobalAlloc`.
//!
//! ## Verification status
//!
//! Compile-verified for `x86_64-pc-windows-msvc` only.  The policy layer is
//! verified on Linux against real images.  Nothing here has run on a real NT or
//! ReactOS kernel, and `docs/nt-integration.md` and `docs/verification.md` say so
//! rather than implying otherwise.
//!
//! ## Registration
//!
//! Per `docs/nt-integration.md`, the service key mirrors ReactOS's own NTFS entry
//! (`boot/bootdata/hivesys.inf`): `Type = 2` (file system driver),
//! `Group = "File System"`, `Start = 3` (demand).  ReactOS starts even NTFS on
//! demand, because the bootloader reads the boot volume itself; hosting a
//! ReactOS `\WINDOWS` on F2FS therefore needs a FreeLoader reader in addition to
//! this driver.

#![cfg_attr(windows, no_std)]
#![deny(missing_docs)]

extern crate alloc;

pub mod classes;
pub mod context;
pub mod create;
pub mod dirquery;
pub mod fsctl;
pub mod gate;
pub mod info;
pub mod irp;
pub mod locks;
pub mod notify;
pub mod parameters;
mod path;
pub mod perform;
/// The measured NT structures, **one module per ABI** -- and a build failure for anything else.
///
/// `#[path]` rather than a `#[cfg]` inside one file, so each ABI's numbers live together and a diff of one
/// cannot be mistaken for the other's.
///
/// # Why the ABI and not the pointer width
///
/// This module used to select on `target_pointer_width`, which was true for the two targets that existed
/// (i386 and everything 64-bit) and became a trap as soon as a third was contemplated: a 64-bit ARM or
/// RISC-V build would have **silently** received the x86-64 numbers.  For ARM64 that is right by argument
/// rather than by accident -- Windows's ARM64 target is the same **LLP64** ABI, so every field this module
/// describes has the same size and alignment -- but "right by a good argument" and "right by measurement"
/// are different claims, and the argument stops holding the moment `long` is eight bytes.
///
/// That is not hypothetical: LiberNT's `xdk/ntbasedef.h:370` is `typedef unsigned long ULONG`, so on an
/// LP64 target `ULONG` doubles and every structure here changes shape.  RISC-V has no Windows ABI to
/// inherit, so it is exactly the case where the answer is unknown rather than assumed.
///
/// Hence: the list below is **closed**.  An architecture that is not in it does not get a guess -- it gets
/// a compile error that names the problem, so the person adding a fourth target learns it here instead of
/// from a filesystem that reads every field at the wrong offset.
///
/// 64-bit Windows ABI: x86-64, and aarch64 because Windows-on-ARM64 is LLP64 with the same alignment rules
/// for the types these structures contain (`target_arch = "aarch64"` under `target_os = "windows"`).
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "windows"),
))]
#[path = "measured_x64.rs"]
pub mod measured;

/// 32-bit Windows ABI: x86 only.  `target_pointer_width = "32"` on another architecture (32-bit ARM) would
/// have been silently accepted here before, and AAPCS32 does not align these types as i386 does.
#[cfg(all(target_arch = "x86", target_pointer_width = "32"))]
#[path = "measured_i386.rs"]
pub mod measured;

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_os = "windows"),
    all(target_arch = "x86", target_pointer_width = "32"),
)))]
compile_error!(
    "f2fs-nt: no measured NT layout for this target, and none can be guessed.\n\
     \n\
     The structures this driver reads (IRP, IO_STACK_LOCATION, FILE_OBJECT, ...) are laid out by the\n\
     target's C ABI, and this crate carries only the tables that were measured with a compiler:\n\
     \n\
       * i386 / x86 (32-bit Windows ABI)      -> measured_i386.rs\n\
       * x86_64, and aarch64 on Windows        -> measured_x64.rs  (both LLP64)\n\
     \n\
     To add this target: compile a probe like tools/nt-offsets/off.c with the target's own C compiler\n\
     against the *target's own* kernel headers, emit the same constants, and add measured_<abi>.rs with\n\
     a branch in this file.  Do not reuse a table because the pointer width matches.\n\
     \n\
     For a RISC-V or 32-bit ARM target, check sizeof(long) and sizeof(ULONG) first: if long is eight\n\
     bytes then ULONG is eight too, every structure containing one changes shape, and the table has to\n\
     be measured rather than inherited."
);

pub mod pool;
pub mod query;
pub mod cache;
pub mod inode;
pub mod serve;
pub mod shortname;
#[cfg(windows)]
pub mod startup;
pub mod security;
pub mod status;
pub mod volume;
pub mod majors;

#[cfg(windows)]
mod allocator;
mod bigstack;
#[cfg(windows)]
mod dispatch;
#[cfg(windows)]
mod ffi;
#[cfg(windows)]
pub mod io;
#[cfg(windows)]
pub mod mount;

#[cfg(windows)]
pub use dispatch::DriverEntry;

#[cfg(test)]
mod tests {
    #[test]
    fn the_crate_is_only_meaningful_for_windows() {
        // Off Windows this crate exists so that `cargo test --workspace` stays
        // green and the NT tables can be asserted; the driver body is compiled
        // only for the Windows targets.  This test states that rather than
        // leaving it implicit.
        #[cfg(not(windows))]
        assert!(true);
    }
}
