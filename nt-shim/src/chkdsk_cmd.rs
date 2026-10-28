// SPDX-License-Identifier: GPL-2.0-only
//! `Chkdsk`/`ChkdskEx`, and the provider-shaped `Chkdsk` ReactOS actually calls.
//!
//! **This module checks nothing itself.**  It drives `f2fs_cli::check`
//! (`crates/f2fs-cli/src/lib.rs:619`), the same read-only audit `f2fsnt check` runs and
//! `scripts/fsck-differential.sh` holds against `fsck.f2fs`.
//!
//! The volume is opened **read-only** and stays that way, so the "repair" parameter cannot be
//! honoured by accident: there is no writable handle in this file at all.  That is a structural
//! fact, not a promise — `chkdsk -f` on a damaged image below shows the refusal.

use crate::fmifs::{Callback, Ulong};

use f2fs_core::checkpoint::Checkpoint;
use f2fs_core::superblock::Superblock;
use f2fs_core::BlockDevice;
use f2fs_host::FileDevice;

/// What a check attempt found.
///
/// * `status` — `0` no problems, `1` problems found, `2` the volume could not be checked at all.
///   The same three numbers [`crate::F2fsVerdict`] reports, because it is the same checker and one
///   vocabulary is worth more than two.
/// * `success` — whether the caller's request was fulfilled.  A check that ran and found problems is
///   a **successful check** (`status` 1, `success` true); a request to repair that was refused is not
///   (`success` false), even though the audit itself ran.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    /// 0, 1 or 2 as above.
    pub status: Ulong,
    /// Whether the request was fulfilled.
    pub success: bool,
}

/// The one place `Chkdsk` is implemented.  Every entry point converts its arguments and calls this.
///
/// Each of the four flags does something, and `docs/roadmap.md` §2's rule — silently ignoring a
/// parameter that asks you to *repair* is the same class of lie as claiming a feature you do not
/// honour — is what shapes the choices:
///
/// * `correct_errors` — there is no repair path here (the handle is read-only).  A clean volume needs
///   none, so it succeeds; a damaged one gets the audit and then an explicit refusal, and the call
///   reports failure so nobody believes the volume was repaired.  This is not merely "unimplemented":
///   the project's own `f2fsnt repair` refuses the volumes this refuses, measured on three corruption
///   classes (`root-inode-links`: "2 structural problem(s); refusing"; `sit-valid-map` and
///   `checkpoint-body`: "the volume cannot be checked, so it will not be repaired").  Wiring a writer
///   into `chkdsk` would therefore have changed no observed refusal while adding a durability claim
///   this provider has no evidence for.
/// * `check_only_if_dirty` — implemented by reading the checkpoint's own flags
///   (`Checkpoint::is_umount`/`is_error_state`/`needs_fsck`, `crates/f2fs-core/src/checkpoint.rs:170-215`)
///   and skipping the audit on a cleanly-unmounted volume.  That is the F2FS equivalent of NT's dirty
///   bit, and the mapping is stated in `README.md` as ours rather than measured from NT.
/// * `scan_drive` — reads every block of the device once and reports how many, so an unreadable region
///   fails the call instead of being skipped.  It is a surface *read*, not a repair.
/// * `verbose` — forwards every problem line the checker produced; without it only the summary is
///   sent.  The difference is countable in the transcript.
pub fn run_check(
    target: Option<String>,
    fs_name: Option<String>,
    correct_errors: bool,
    verbose: bool,
    check_only_if_dirty: bool,
    scan_drive: bool,
    cb: &Callback,
) -> CheckOutcome {
    // 1. The file-system name, same rule as Format: an F2FS provider asked to check something else
    //    must say so (FSNOTSUPPORTED, fmifs.h:90) rather than check it anyway.
    let Some(name) = fs_name else {
        cb.output("chkdsk: the file-system name is null or not valid UTF-16; refusing");
        return CheckOutcome { status: 2, success: false };
    };
    if !name.eq_ignore_ascii_case("f2fs") {
        cb.output(&format!(
            "chkdsk: this provider checks F2FS; the request names {name:?}. Refusing"
        ));
        cb.fs_not_supported();
        return CheckOutcome { status: 2, success: false };
    }
    let Some(path) = target else {
        cb.output("chkdsk: the target path is null or not valid UTF-16; refusing");
        return CheckOutcome { status: 2, success: false };
    };

    // 2. Read-only, deliberately: nothing below can write a byte even if a parameter asks it to.
    let dev = match FileDevice::open(&path, false) {
        Ok(dev) => dev,
        Err(e) => {
            cb.output(&format!("chkdsk: cannot open {path}: {e}"));
            return CheckOutcome { status: 2, success: false };
        }
    };
    cb.progress(0);

    // 3. `CheckOnlyIfDirty`: NT asks "is the volume dirty?"; F2FS answers with checkpoint flags.
    //    "Dirty" here is "not cleanly unmounted, or flagged as erroring, or flagged as needing fsck".
    if check_only_if_dirty {
        match Superblock::read(&dev).and_then(|sb| Checkpoint::read(&dev, &sb)) {
            Ok(ck) => {
                let dirty = !ck.is_umount() || ck.is_error_state() || ck.needs_fsck();
                if !dirty {
                    cb.output(
                        "chkdsk: the volume is cleanly unmounted and carries no error or fsck flag, \
                         so CheckOnlyIfDirty skips the audit. Nothing was checked",
                    );
                    cb.progress(100);
                    return CheckOutcome { status: 0, success: true };
                }
                cb.output(&format!(
                    "chkdsk: the volume is dirty (cleanly_unmounted={}, error_flag={}, needs_fsck={}), \
                     so the audit runs",
                    ck.is_umount(),
                    ck.is_error_state(),
                    ck.needs_fsck()
                ));
            }
            Err(e) => {
                // Cannot read the flags, so cannot rule out "dirty": checking is the safe answer.
                cb.output(&format!(
                    "chkdsk: cannot read the checkpoint to decide whether the volume is dirty ({e}); \
                     auditing anyway rather than skipping a damaged volume"
                ));
            }
        }
    }
    if cb.stopped() {
        return CheckOutcome { status: 2, success: false };
    }

    // 4. The audit itself, through the CLI's own entry point.
    cb.progress(10);
    let mut captured: Vec<u8> = Vec::new();
    let result = f2fs_cli::check(&dev, &mut captured);
    let text = String::from_utf8_lossy(&captured).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let (problems, status) = match result {
        Ok(0) => (0usize, 0u32),
        Ok(n) => (n, 1u32),
        Err(e) => {
            // The checker's own words are the diagnosis; keep them, then say it could not check.
            for line in &lines {
                cb.output(&format!("chkdsk: {line}"));
            }
            cb.output(&format!("chkdsk: could not check the volume: {e}"));
            return CheckOutcome { status: 2, success: false };
        }
    };
    // The checker's own report already ends with "N problem(s) found" (`crates/f2fs-cli/src/lib.rs`,
    // the tail of `check`), so forwarding it *and* printing a count would say it twice.  Verbose
    // forwards the checker's text as-is; without it, one line says how much was withheld.
    if verbose {
        for line in &lines {
            cb.output(&format!("chkdsk: {line}"));
        }
    } else {
        cb.output(&format!(
            "chkdsk: {problems} problem(s) found; {} checker line(s) withheld, Verbose would print \
             them",
            lines.len()
        ));
    }

    // 5. `ScanDrive`: every block read once.  A read error is a failure of the request, which is the
    //    only thing a surface scan can honestly report without a spare-sector map.
    if scan_drive {
        let total = dev.block_count();
        let mut buffer = vec![0u8; f2fs_core::layout::BLK_SIZE];
        let mut read = 0u64;
        let mut failed = None;
        for block in 0..total {
            match dev.read_block(block, &mut buffer) {
                Ok(()) => read += 1,
                Err(e) => {
                    failed = Some((block, e));
                    break;
                }
            }
        }
        match failed {
            None => {
                cb.output(&format!(
                    "chkdsk: scan read {read} of {total} blocks ({} bytes) without an I/O error",
                    read * f2fs_core::layout::BLK_SIZE as u64
                ));
            }
            Some((block, e)) => {
                cb.output(&format!("chkdsk: scan failed reading block {block} of {total}: {e}"));
                return CheckOutcome { status: 2, success: false };
            }
        }
    }

    // 6. `CorrectErrors`: refused, loudly, when there is something to correct.
    if correct_errors {
        if problems == 0 {
            cb.output("chkdsk: no problems to correct, so nothing needed repairing");
        } else {
            cb.output(&format!(
                "chkdsk: {problems} problem(s) found and CorrectErrors was requested, but this \
                 provider has no repair path — the volume is opened read-only and f2fs_cli::check \
                 never writes. Nothing was changed. Reporting failure rather than claiming a repair"
            ));
            cb.progress(100);
            return CheckOutcome { status: 1, success: false };
        }
    }

    // 7. A stop that arrived late is still a stop.  The checks above test `cb.stopped()` at the points
    //    where the request can still be abandoned, but the audit's report is *buffered* and forwarded
    //    after `f2fs_cli::check` returns (a callback that stops during those lines is answering a
    //    message the audit had already produced).  The audit cannot be un-run — it writes nothing, so
    //    that costs nothing — but the call must not answer "success" to a caller that said stop.
    if cb.stopped() {
        return CheckOutcome { status: 2, success: false };
    }
    cb.progress(100);
    CheckOutcome { status, success: true }
}
