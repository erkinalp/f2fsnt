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
pub mod path;
pub mod perform;
/// The measured NT structures, one module per architecture.
///
/// `#[path]` rather than a `#[cfg]` inside one file, so each architecture's numbers live together
/// and a diff of one cannot be mistaken for the other's.
#[cfg(target_pointer_width = "64")]
#[path = "measured_x64.rs"]
pub mod measured;
#[cfg(target_pointer_width = "32")]
#[path = "measured_i386.rs"]
pub mod measured;

pub mod pool;
pub mod query;
pub mod serve;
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
