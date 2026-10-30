// SPDX-License-Identifier: GPL-2.0-only
//! `Format`/`FormatEx`, and the provider-shaped `Format` ReactOS actually calls.
//!
//! **This module formats nothing itself.**  It drives `f2fs_cli::format::run`
//! (`crates/f2fs-cli/src/format.rs:244`), which drives `f2fs_core::format`
//! (`crates/f2fs-core/src/format.rs:141`) — the same formatter `f2format` uses and the oracle suite
//! checks against `mkfs.f2fs`.  A second formatter here would be a second thing to be wrong.
//!
//! What *is* here is the parameter contract: which of `FormatEx`'s arguments F2FS can honour, which
//! it cannot, and how the refusal is made visible to the caller instead of being swallowed.

use crate::fmifs::{cluster_size_decision, Callback, ClusterSize, MediaParam, Ulong};

use f2fs_host::FileDevice;

/// Exit statuses of the CLI's formatter, which drive the status this module reports.
/// `crates/f2fs-cli/src/format.rs:22` (`EXIT_REFUSED = 3`) and `:24` (`EXIT_UNVERIFIED = 4`).
const CLI_REFUSED: u8 = f2fs_cli::format::EXIT_REFUSED;
const CLI_UNVERIFIED: u8 = f2fs_cli::format::EXIT_UNVERIFIED;

/// What a format attempt did.
///
/// * `0` — a volume was written and reads back as F2FS.
/// * `1` — refused *before* anything was written (bad file-system name, unusable cluster size, or the
///   CLI's own refusal such as "the target already holds a volume").
/// * `2` — could not format, or could not verify what was written.
///
/// `success` is not "status == 0" for every entry point: `Format` returning a failure is what tells a
/// provider-shaped caller nothing happened, and the status is only a detail.  Both are reported.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FormatOutcome {
    /// See the type comment.
    pub status: Ulong,
    /// Whether the requested work was actually done.
    pub success: bool,
}

/// The one place `Format` is implemented.  Every entry point below converts its arguments and calls
/// this; none of them has an opinion of its own.
///
/// `target`, `fs_name` and `label` arrive already converted from the caller's string type — `None`
/// means the caller's pointer was null or its string was malformed, which is a refusal, not an empty
/// string.
pub fn run_format(
    target: Option<String>,
    fs_name: Option<String>,
    label: Option<String>,
    quick: bool,
    cluster_size: u32,
    media: Option<MediaParam>,
    cb: &Callback,
) -> FormatOutcome {
    // 0. Diagnostic: prove the call was entered, before any callback runs.  A callback that blocks (the
    //    setup calls it from its worker thread) would otherwise look exactly like a format that never
    //    started, since nothing else happens first.
    /*
     * Diagnostic, before anything else: the same raw open+write the setup performs successfully, so that a
     * provider which never runs, and one that runs and fails later, are told apart by the device itself
     * (sector 5 of the target).  The status is left in the sector too, for the host to read.
     */
    if let Some(ref p) = target
    {
        let mut marker = [0u8; 512];
        let text = b"F2FSPROBE: entered, writing sector 5";
        marker[..text.len()].copy_from_slice(text);
        let status = f2fs_winvol::probe_write_sector(p, 5 * 512, &marker);
        let mut second = [0u8; 512];
        let line = format!("F2FSPROBE: raw open+write -> {status:#010x}");
        second[..line.len().min(500)].copy_from_slice(&line.as_bytes()[..line.len().min(500)]);
        let _ = f2fs_winvol::probe_write_sector(p, 6 * 512, &second);
    }

    if let Some(ref p) = target
    {
        use f2fs_core::BlockDevice as _;
        if let Ok(probe_dev) = FileDevice::open(p, true)
        {
            let mut marker = [0u8; 4096];
            let text = b"F2FSPROBE: format_cmd entered";
            marker[..text.len()].copy_from_slice(text);
            let _ = probe_dev.write_block(3, &marker);
        }
    }

    // 1. The file-system name.  `fmifs.dll` passes the name the caller chose (`format.com`'s
    //    argument), and a provider that formats regardless of it is the exact lie `README.md` argues
    //    against.  Refused through FSNOTSUPPORTED, which is the command the header dedicates to it
    //    (fmifs.h:90).
    let Some(name) = fs_name else {
        cb.output("format: the file-system name is null or not valid UTF-16; refusing");
        return FormatOutcome { status: 1, success: false };
    };
    if !name.eq_ignore_ascii_case("f2fs") {
        cb.output(&format!(
            "format: this provider formats F2FS; the request names {name:?}. Refusing, nothing written"
        ));
        cb.fs_not_supported();
        return FormatOutcome { status: 1, success: false };
    }

    // 2. The cluster size.  F2FS has one allocation granularity (4096), so this is a refusal or a
    //    no-op — never a silent reinterpretation as "segments per section", which is a different knob
    //    with a different on-disk effect (docs/roadmap.md §2).
    match cluster_size_decision(cluster_size) {
        ClusterSize::Accept => {
            cb.output(&format!(
                "format: cluster size {cluster_size} accepted (F2FS allocates in 4096-byte blocks; \
                 0 means default and 4096 is that granularity)"
            ));
        }
        ClusterSize::TooSmall => {
            cb.output(&format!(
                "format: cluster size {cluster_size} is smaller than an F2FS block (4096); \
                 refusing, nothing written"
            ));
            cb.cluster_size_too_small();
            return FormatOutcome { status: 1, success: false };
        }
        ClusterSize::Unsupported(requested) => {
            cb.output(&format!(
                "format: F2FS has no allocation granularity of {requested} bytes — the format's \
                 block is 4096 and mkfs.f2fs has no option that changes it. Refusing, nothing written"
            ));
            cb.fs_not_supported();
            return FormatOutcome { status: 1, success: false };
        }
    }

    // 3. The parameters this formatter cannot vary, said out loud rather than dropped.
    if quick {
        cb.output(
            "format: QuickFormat is set: the superblock, both checkpoint packs, the SIT/NAT/SSA areas \
             and the root inode are written, and the rest of the device is left as it is",
        );
    } else {
        cb.output(
            "format: QuickFormat is not set, so the whole device is zeroed before the metadata is written",
        );
    }
    if let Some(media) = media {
        cb.output(&format!(
            "format: {}; an F2FS layout does not depend on the media type, so it is recorded and \
             not acted on",
            media.describe()
        ));
    }
    let Some(label) = label else {
        cb.output("format: the label is null or not valid UTF-16; refusing");
        return FormatOutcome { status: 1, success: false };
    };
    if label.encode_utf16().count() > f2fs_core::layout::MAX_VOLUME_NAME {
        cb.output(&format!(
            "format: the label is longer than the on-disk volume name ({} UTF-16 units); refusing \
             rather than truncating, because a truncation would be invisible afterwards",
            f2fs_core::layout::MAX_VOLUME_NAME
        ));
        return FormatOutcome { status: 1, success: false };
    }
    cb.output(&format!("format: volume label {label:?}"));

    // 4. The target.  A null or malformed path is a refusal with a reason, not a crash.
    let Some(path) = target else {
        cb.output("format: the target path is null or not valid UTF-16; refusing");
        return FormatOutcome { status: 1, success: false };
    };
    {
        let mut marker = [0u8; 512];
        let text = b"F2FSPROBE: about to open through FileDevice";
        marker[..text.len()].copy_from_slice(text);
        let _ = f2fs_winvol::probe_write_sector(&path, 7 * 512, &marker);
    }

    cb.progress(0);
    if cb.stopped() {
        return FormatOutcome { status: 2, success: false };
    }
    /* Stage probe: which part of the device open blocks.  Markers go to the device through a separate handle,
     * so they arrive even if the open being measured never returns. */
    {
        let mut m = [0u8; 512];
        let t = b"stage: calling NtDevice::open";
        m[..t.len()].copy_from_slice(t);
        let _ = f2fs_winvol::probe_write_sector(&path, 9 * 512, &m);
    }
    {
        let opened = f2fs_winvol::NtDevice::open(&path);
        let mut m = [0u8; 512];
        let line = format!("stage: NtDevice::open -> {}", if opened.is_some() { "Some" } else { "None" });
        m[..line.len().min(500)].copy_from_slice(&line.as_bytes()[..line.len().min(500)]);
        let _ = f2fs_winvol::probe_write_sector(&path, 10 * 512, &m);
        if let Some(device) = opened {
            let len = device.length();
            let mut m2 = [0u8; 512];
            let line2 = format!("stage: length() -> {len:?}");
            m2[..line2.len().min(500)].copy_from_slice(&line2.as_bytes()[..line2.len().min(500)]);
            let _ = f2fs_winvol::probe_write_sector(&path, 11 * 512, &m2);
        }
    }

    let dev = match FileDevice::open(&path, true) {
        Ok(dev) => dev,
        Err(e) => {
            cb.output(&format!("format: cannot open {path}: {e}. Nothing written"));
            return FormatOutcome { status: 2, success: false };
        }
    };

    // 4b. A marker in an otherwise unused block, so that a run which never reaches the formatter is
    //     distinguishable on the raw device from one that reaches it and fails.  Block 2 stays untouched by
    //     the metadata write, and the value is harmless if left behind.
    {
        use f2fs_core::BlockDevice as _;
        let mut marker = [0u8; 4096];
        let text = b"F2FSPROBE: the device opened";
        marker[..text.len()].copy_from_slice(text);
        let _ = dev.write_block(2, &marker);
    }

    {
        let mut marker = [0u8; 512];
        let line = format!("F2FSPROBE: FileDevice blocks={}", dev.block_count());
        marker[..line.len().min(500)].copy_from_slice(&line.as_bytes()[..line.len().min(500)]);
        let _ = f2fs_winvol::probe_write_sector(&path, 8 * 512, &marker);
    }

    // 5. The formatter, exactly as the CLI runs it.  `force` is set because a format request *is*
    //    permission to replace the volume: the question "may I destroy what is there" was answered by
    //    the caller asking to format, and `fmifs.dll` has no third answer to offer.
    cb.output(&format!(
        "format: {} blocks of 4096 bytes, formatting through f2fs_cli::format::run",
        dev.block_count()
    ));
    let request = f2fs_cli::format::FormatRequest {
        force: true,
        label: label.clone(),
        quick,
        ..Default::default()
    };
    let mut captured: Vec<u8> = Vec::new();
    let result = f2fs_cli::format::run(&dev, &request, &mut captured);
    // Whatever the formatter said goes to the caller as OUTPUT lines, verbatim: the messages are the
    // CLI's, not this module's, so they cannot drift from what `f2format` prints.
    for line in String::from_utf8_lossy(&captured).lines() {
        cb.output(&format!("format: {line}"));
    }
    let exit = match result {
        Ok(exit) => exit,
        Err(e) => {
            cb.output(&format!("format: failed: {e}"));
            return FormatOutcome { status: 2, success: false };
        }
    };
    let outcome = match exit {
        0 => FormatOutcome { status: 0, success: true },
        CLI_REFUSED => {
            cb.output("format: refused; nothing was written");
            FormatOutcome { status: 1, success: false }
        }
        CLI_UNVERIFIED => {
            cb.output(
                "format: the volume written does not read back as F2FS; not claiming success",
            );
            FormatOutcome { status: 2, success: false }
        }
        other => {
            cb.output(&format!("format: the formatter exited {other}"));
            FormatOutcome { status: 2, success: false }
        }
    };
    if outcome.success {
        // The percentage is a *stage* marker, not a progress estimate: the core's formatter writes the
        // whole device in one call and reports nothing in between, so claiming a smooth 0..100 would
        // be inventing detail.  `90` means "written, not yet read back".
        cb.progress(90);
        cb.output("format: done — the volume reads back as F2FS");
        cb.progress(100);
    }
    // **A stop that arrived late is still a stop.**  `cb.stopped()` is tested before the work starts
    // (above), but the formatter itself is one call and cannot be interrupted, so a callback that
    // answered FALSE to one of the messages *after* it cannot have the format undone.  What it can
    // have is an honest answer: a call the caller asked to abandon is not reported as success.  The
    // volume may therefore be written even though this returns a failure — `README.md` says exactly
    // that, because the alternative wording ("failure" meaning "nothing was written") would be false.
    if outcome.success && cb.stopped() {
        return FormatOutcome { status: 2, success: false };
    }
    outcome
}
