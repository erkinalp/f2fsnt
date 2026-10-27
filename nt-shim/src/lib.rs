// SPDX-License-Identifier: GPL-2.0-only
//! The NT-side entry points, over the *same* code the CLI runs.
//!
//! `fmifs.dll` loads a filesystem provider by name and decides what it is from its exports: `FormatEx` makes
//! it a formatter, `ChkdskEx` a checker, and `format`, `chkdsk` and Disk Management all reach the filesystem
//! through that one DLL.  This crate exists to be those exports -- and deliberately not to contain any logic of
//! its own.  A second implementation of the checker or the formatter would be a second thing to be wrong;
//! there is exactly one of each, and the CLI and this shim both call them (`f2fs_cli::check`,
//! `f2fs_cli::format::run`).
//!
//! # What is here
//!
//! | export | shape | why |
//! | --- | --- | --- |
//! | `f2fs_uf2fs_check` | this crate's own, prefixed | the verdict path the earlier evidence covers |
//! | `Format`, `FormatEx`, `Chkdsk`, `ChkdskEx` | the **documented** `fmifs.h:109-168` signatures | the names `fmifs.dll` exports and classifies |
//! | `f2fs_uf2fs_provider_format`, `f2fs_uf2fs_provider_chkdsk` | the **measured** `PULIB_*` provider ABI | how ReactOS's `fmifs.dll` really calls a provider |
//!
//! The two shapes are not the same signature -- `PWCHAR` against `PUNICODE_STRING` in argument 1, and a
//! different tail -- so one name cannot honour both.  `entry.rs` and `README.md` state which is which, and
//! what remains unverified: **no `fmifs.dll` has ever loaded this DLL.**  The only caller is `host/`.
//!
//! # What is verified
//!
//! The crate links as an `i686-pc-windows-gnu` `cdylib`; a host `.exe` loads it under wine-9.0 with
//! `LoadLibraryA`, calls every export by name through a `PFMIFSCALLBACK` that prints every message, and gets
//! verdicts and statuses that a hardcoded answer could not produce (a formatted image the CLI then accepts; a
//! corrupted image the checker then rejects).  Commands, transcript and the list of what was *not* exercised
//! are in `README.md`.  Nothing has run on real Windows NT, and the link needs `link-user-mode.sh` because
//! this directory inherits the driver's kernel flags from the parent workspace.

use core::ffi::c_int;

pub mod fmifs;
mod chkdsk_cmd;
mod entry;
mod format_cmd;

/// The result of a check, in the shape a caller can act on without parsing text.
#[repr(C)]
pub struct F2fsVerdict {
    /// 0 = clean, 1 = problems found, 2 = could not be checked at all.
    pub status: c_int,
    /// How many structural problems the check reported.
    pub problems: u64,
}

/// Check a volume at `path`, reporting a verdict rather than text.
///
/// `path` is a NUL-terminated **ASCII** path, at most 4096 bytes before the NUL.  It is not the UTF-16 a real
/// Win32 caller hands over, so an `fmifs` wrapper would have to convert; a non-ASCII or over-long path yields
/// `status == 2` rather than a wrong answer.  Returns a verdict; the caller owns nothing and there is no
/// allocation crossing the boundary.
///
/// # Safety
/// `path` must point at a NUL-terminated string that stays valid for the call.
#[no_mangle]
pub unsafe extern "C" fn f2fs_uf2fs_check(path: *const u8) -> F2fsVerdict {
    let mut verdict = F2fsVerdict { status: 2, problems: 0 };
    if path.is_null() {
        return verdict;
    }
    let mut len = 0usize;
    while len < 4096 && unsafe { *path.add(len) } != 0 {
        len += 1;
    }
    let bytes = unsafe { core::slice::from_raw_parts(path, len) };
    let Ok(text) = core::str::from_utf8(bytes) else {
        return verdict;
    };
    let file = match f2fs_host::FileDevice::open(std::path::Path::new(text), false) {
        Ok(f) => f,
        Err(_) => return verdict,
    };
    let mut sink = std::io::sink();
    match f2fs_cli_check(&file, &mut sink) {
        Ok(0) => verdict.status = 0,
        Ok(n) => {
            verdict.status = 1;
            verdict.problems = n as u64;
        }
        Err(_) => verdict.status = 2,
    }
    verdict
}

/// The checker, as the CLI runs it.  Kept behind a function so this crate has no logic to drift.
fn f2fs_cli_check(
    dev: &dyn f2fs_core::BlockDevice,
    out: &mut dyn std::io::Write,
) -> Result<usize, Box<dyn std::error::Error>> {
    f2fs_cli::check(dev, out)
}
