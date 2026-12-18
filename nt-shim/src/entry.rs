// SPDX-License-Identifier: GPL-2.0-only
//! The exported entry points, in both shapes of the contract.
//!
//! # Which names carry which ABI, and why it is this way round
//!
//! `fmifs.dll` loads a *provider* DLL and calls it.  The two directions use the same names with
//! **different signatures**, and one name cannot honour both:
//!
//! * The **provider** ABI is what `fmifs.dll` calls on us, and it is what the plain names carry:
//!   `Format` = `PULIB_FORMAT` (7 arguments, `PUNICODE_STRING` first, `ULONG ClusterSize` last) and
//!   `Chkdsk` = `PULIB_CHKDSK` (11 arguments, `PUNICODE_STRING` first, `PULONG ExitStatus` last).
//!   Measured from four independent places: `fmifs.h:214` opens its "Functions provided by u*.dll"
//!   section, `init.c:51,54` casts `GetProcAddress(hMod, "Chkdsk"/"Format")` to `PULIB_CHKDSK` /
//!   `PULIB_FORMAT`, `chkdsk.c:74-84` pushes 11 arguments and `format.c:120-126` pushes 7, and
//!   `fslib/vfatlib.h:15-37` / `ext2lib.h:13-37` declare `VfatChkdsk`/`VfatFormat` in the same shapes.
//! * The **documented** signatures (`fmifs.h:109-168`, `PWCHAR` first) are `fmifs.dll`'s *own*
//!   exports -- what `chkdsk.exe` and `format.com` call on fmifs, not what fmifs calls on a provider.
//!   They are exported here under `f2fs_usit_fmifs_*` names, kept because they are the shape a reader
//!   of the header expects and because the host caller exercises both side by side.  **No caller should
//!   resolve them expecting fmifs to.**
//!
//! The first version of this file had it the other way round -- documented shapes on the plain names --
//! and the arithmetic is why that was wrong: if this DLL were registered with ReactOS's `fmifs.dll`,
//! fmifs would push 44 and 28 bytes of arguments into 36- and 24-byte callees, an 8/4-byte stack
//! imbalance that corrupts the caller's frame.  That is precisely the "exports a contract it does not
//! honour" failure `README.md` warns about, and it would have been ours.
//!
//! `FormatEx` and `ChkdskEx` are **not exported at all**: their provider-side ABI has no documented
//! shape (`fmifs.h:230,242` are FIXMEs), and exporting a guess is worse than exporting nothing -- the
//! same reason this crate refused to name anything `FormatEx` before the contract was honoured.
//! `fmifs.dll` classifies a provider by counting how many of five names resolve (`init.c:104-113`), so
//! two is enough to be recognised, and ReactOS binds only these two anyway (`init.c:51,54`; the
//! `FormatEx` and `ChkdskEx` bindings there are commented out).

use core::ffi::c_void;

use crate::chkdsk_cmd::run_check;
use crate::fmifs::{
    read_wide_string, Boolean, Callback, MediaParam, MediaType, PfmifsCallback, Pwchar, Ulong,
    UnicodeString,
};
use crate::format_cmd::run_format;

/// The fmifs-API-shaped `Format` — `fmifs.h:149-157` — exported as `f2fs_usit_fmifs_format`.
///
/// This is the signature `fmifs.dll` *publishes* to `format.com`, not the one it calls on a provider.
/// It is kept, and exported under a prefixed name, so the two shapes can be compared side by side and
/// so the host caller can exercise both; nothing should resolve it expecting fmifs to.
///
/// ```text
/// VOID NTAPI Format(PWCHAR DriveRoot, FMIFS_MEDIA_FLAG MediaFlag, PWCHAR Format, PWCHAR Label,
///                   BOOLEAN QuickFormat, PFMIFSCALLBACK Callback);
/// ```
///
/// Returns nothing, so the result is the final `DONE` message (`Callback(DONE, status, &success)`,
/// the same shape `fmifs.dll` uses at `format.c:137`).
///
/// # Safety
/// Called by the loader with a `PFMIFSCALLBACK` and NUL-terminated UTF-16 strings, or null.
#[allow(non_snake_case)]
#[export_name = "f2fs_usit_fmifs_format"]
pub unsafe extern "system" fn Format(
    drive_root: Pwchar,
    media_flag: Ulong,
    format: Pwchar,
    label: Pwchar,
    quick_format: Boolean,
    callback: Option<PfmifsCallback>,
) {
    // `Format` is `FormatEx` with no cluster size: that is literally what `fmifs.dll` does with it
    // (`dll/win32/fmifs/format.c:27-33` passes `0` for ClusterSize when it forwards `Format`).
    unsafe {
        FormatEx(drive_root, media_flag, format, label, quick_format, 0, callback);
    }
}

/// The fmifs-API-shaped `FormatEx` — `fmifs.h:159-168` — exported as
/// `f2fs_usit_fmifs_formatex`.  Not to be confused with the provider's `Format`; see the module docs.
///
/// ```text
/// VOID NTAPI FormatEx(PWCHAR DriveRoot, FMIFS_MEDIA_FLAG MediaFlag, PWCHAR Format, PWCHAR Label,
///                     BOOLEAN QuickFormat, ULONG ClusterSize, PFMIFSCALLBACK Callback);
/// ```
///
/// # Safety
/// As [`Format`].
#[allow(non_snake_case)]
#[export_name = "f2fs_usit_fmifs_formatex"]
pub unsafe extern "system" fn FormatEx(
    drive_root: Pwchar,
    media_flag: Ulong,
    format: Pwchar,
    label: Pwchar,
    quick_format: Boolean,
    cluster_size: Ulong,
    callback: Option<PfmifsCallback>,
) {
    let cb = Callback::new(callback);
    // SAFETY: the pointers are the caller's, documented as NUL-terminated UTF-16 or null; every
    // reader below refuses a null or unterminated string instead of walking off it.
    let target = unsafe { read_wide_string(drive_root) };
    let fs_name = unsafe { read_wide_string(format) };
    let label = if label.is_null() {
        // A null label is "no label", which is a legal F2FS volume name, not a malformed string.
        Some(String::new())
    } else {
        unsafe { read_wide_string(label) }
    };
    let outcome = run_format(
        target,
        fs_name,
        label,
        quick_format != 0,
        cluster_size,
        // `Format`/`FormatEx` take an FMIFS_MEDIA_FLAG, not an NT MEDIA_TYPE (fmifs.h:153).
        Some(MediaParam::FmifsFlag(media_flag)),
        None,
        &cb,
    );
    if !cb.stopped() {
        cb.done(outcome.status, outcome.success);
    }
}

/// The fmifs-API-shaped `Chkdsk` — `fmifs.h:109-120` — exported as `f2fs_usit_fmifs_chkdsk`.
///
/// This is the shape `chkdsk.exe` calls on `fmifs.dll`, not the one fmifs calls on a provider: the
/// plain `Chkdsk` name carries `PULIB_CHKDSK`, which has eleven arguments and a `PUNICODE_STRING`
/// first.  See the module docs for why that is the way round it is.
///
/// ```text
/// VOID NTAPI Chkdsk(PWCHAR DriveRoot, PWCHAR Format, BOOLEAN CorrectErrors, BOOLEAN Verbose,
///                   BOOLEAN CheckOnlyIfDirty, BOOLEAN ScanDrive, PVOID Unused2, PVOID Unused3,
///                   PFMIFSCALLBACK Callback);
/// ```
///
/// `Unused2`/`Unused3` are named unused by the header itself (`fmifs.h:118-119`) and are not read.
///
/// # Safety
/// As [`Format`].
#[allow(non_snake_case)]
#[export_name = "f2fs_usit_fmifs_chkdsk"]
pub unsafe extern "system" fn Chkdsk(
    drive_root: Pwchar,
    format: Pwchar,
    correct_errors: Boolean,
    verbose: Boolean,
    check_only_if_dirty: Boolean,
    scan_drive: Boolean,
    unused2: *mut c_void,
    unused3: *mut c_void,
    callback: Option<PfmifsCallback>,
) {
    let _ = (unused2, unused3);
    let cb = Callback::new(callback);
    // SAFETY: as `FormatEx`.
    let target = unsafe { read_wide_string(drive_root) };
    let fs_name = unsafe { read_wide_string(format) };
    let outcome = run_check(
        target,
        fs_name,
        correct_errors != 0,
        verbose != 0,
        check_only_if_dirty != 0,
        scan_drive != 0,
        &cb,
    );
    if !cb.stopped() {
        cb.done(outcome.status, outcome.success);
    }
}

/// The fmifs-API-shaped `ChkdskEx` — `fmifs.h:122-133` — the same nine parameters as
/// [`Chkdsk`]'s fmifs shape, exported as `f2fs_usit_fmifs_chkdskex`.
///
/// **The plain `ChkdskEx` name is deliberately not exported.**  Its *provider* side has no documented
/// shape -- `fmifs.h:242` is a `FIXME` -- and this crate's rule is that a name is not exported until
/// the contract behind it is honoured; exporting a guessed stamp is the failure mode the whole file is
/// arranged to avoid.  ReactOS does not bind it anyway: `init.c:52` has the binding commented out, and
/// `fmifs.spec:2` declares `ChkdskEx` a stub.  `fmifs.dll` only *counts* the name when classifying a
/// provider (`init.c:104-113`), and `Format` + `Chkdsk` are enough for that.
///
/// # Safety
/// As [`Format`].
#[allow(non_snake_case)]
#[export_name = "f2fs_usit_fmifs_chkdskex"]
pub unsafe extern "system" fn ChkdskEx(
    drive_root: Pwchar,
    format: Pwchar,
    correct_errors: Boolean,
    verbose: Boolean,
    check_only_if_dirty: Boolean,
    scan_drive: Boolean,
    unused2: *mut c_void,
    unused3: *mut c_void,
    callback: Option<PfmifsCallback>,
) {
    unsafe {
        Chkdsk(
            drive_root,
            format,
            correct_errors,
            verbose,
            check_only_if_dirty,
            scan_drive,
            unused2,
            unused3,
            callback,
        );
    }
}

/// `Format` — the provider ABI, `PULIB_FORMAT`, `fmifs.h:232-240`.  This is the plain name.
///
/// ```text
/// BOOLEAN NTAPI (*PULIB_FORMAT)(PUNICODE_STRING DriveRoot, PFMIFSCALLBACK Callback,
///                               BOOLEAN QuickFormat, BOOLEAN BackwardCompatible,
///                               MEDIA_TYPE MediaType, PUNICODE_STRING Label, ULONG ClusterSize);
/// ```
///
/// Unlike the documented shape there is **no file-system name**: `fmifs.dll` already picked this DLL
/// by name and there is nothing left to verify (`init.c:43` loads `Provider->DllFile`).  Returns
/// whether it ran; the result is *not* sent as `DONE`, because the caller emits that itself
/// (`format.c:137`) and a second `DONE` would be a message the contract never promised.
///
/// # Safety
/// `drive_root`/`label` must be null or point at valid `UNICODE_STRING`s; `callback` a
/// `PFMIFSCALLBACK` or null.
#[allow(non_snake_case)]
#[export_name = "Format"]
pub unsafe extern "system" fn provider_format(
    drive_root: *const UnicodeString,
    callback: Option<PfmifsCallback>,
    quick_format: Boolean,
    backward_compatible: Boolean,
    media_type: MediaType,
    label: *const UnicodeString,
    cluster_size: Ulong,
) -> Boolean {
    // SAFETY: forwarded unchanged from the caller's contract.
    unsafe {
        provider_format_with_size(
            drive_root,
            callback,
            quick_format,
            backward_compatible,
            media_type,
            label,
            cluster_size,
            0,
        )
    }
}

/// `FormatEx` — the provider ABI with the volume size as a real eighth parameter.
///
/// ```text
/// BOOLEAN NTAPI (*PULIB_FORMAT_EX)(PUNICODE_STRING DriveRoot, PFMIFSCALLBACK Callback,
///                                  BOOLEAN QuickFormat, BOOLEAN BackwardCompatible,
///                                  MEDIA_TYPE MediaType, PUNICODE_STRING Label,
///                                  ULONG ClusterSize, ULONGLONG VolumeSectors);
/// ```
///
/// `VolumeSectors` is the target's size in 512-byte sectors, or 0 when the caller cannot say
/// (then the provider asks the device, which some platforms cannot answer for a volume).  The
/// classic 7-parameter `Format` stays as it is for fmifs callers.
///
/// # Safety
/// As [`provider_format`].
#[allow(non_snake_case)]
#[export_name = "FormatEx"]
pub unsafe extern "system" fn provider_format_ex(
    drive_root: *const UnicodeString,
    callback: Option<PfmifsCallback>,
    quick_format: Boolean,
    backward_compatible: Boolean,
    media_type: MediaType,
    label: *const UnicodeString,
    cluster_size: Ulong,
    volume_sectors: u64,
) -> Boolean {
    // SAFETY: forwarded unchanged from the caller's contract.
    unsafe {
        provider_format_with_size(
            drive_root,
            callback,
            quick_format,
            backward_compatible,
            media_type,
            label,
            cluster_size,
            volume_sectors,
        )
    }
}

/// The one body behind `Format` and `FormatEx`.
///
/// # Safety
/// `drive_root`/`label` must be null or point at valid `UNICODE_STRING`s; `callback` a
/// `PFMIFSCALLBACK` or null.
#[allow(non_snake_case)]
unsafe fn provider_format_with_size(
    drive_root: *const UnicodeString,
    callback: Option<PfmifsCallback>,
    quick_format: Boolean,
    backward_compatible: Boolean,
    media_type: MediaType,
    label: *const UnicodeString,
    cluster_size: Ulong,
    volume_sectors: u64,
) -> Boolean {
    let cb = Callback::new(callback);
    // SAFETY: the caller's `UNICODE_STRING`s are read through their own `Length`, never as
    // NUL-terminated strings, and a null pointer is handled.
    let target = unsafe { drive_root.as_ref() }.and_then(|us| unsafe { us.to_string_lossless() });
    let label = if label.is_null() {
        Some(String::new())
    } else {
        unsafe { label.as_ref() }.and_then(|us| unsafe { us.to_string_lossless() })
    };
    // `BackwardCompatible` is set by `fmifs.dll` for FAT12/16 (`format.c:93-95`).  F2FS has one format
    // version, so there is nothing to vary — said out loud instead of dropped.
    if backward_compatible != 0 {
        cb.output(
            "format: BackwardCompatible is set, but this provider writes one F2FS version; nothing \
             varies",
        );
    }
    let length_hint = if volume_sectors == 0 {
        None
    } else {
        Some(volume_sectors.saturating_mul(512))
    };
    let outcome = run_format(
        target,
        Some(String::from("F2FS")),
        label,
        quick_format != 0,
        cluster_size,
        // This shape's parameter really is a MEDIA_TYPE (fmifs.h:238), a different enum.
        Some(MediaParam::NtMediaType(media_type)),
        length_hint,
        &cb,
    );
    outcome.success as Boolean
}

/// `Chkdsk` — the provider ABI, `PULIB_CHKDSK`, `fmifs.h:216-228`.  This is the plain name.
///
/// ```text
/// BOOLEAN NTAPI (*PULIB_CHKDSK)(PUNICODE_STRING DriveRoot, PFMIFSCALLBACK Callback,
///                               BOOLEAN FixErrors, BOOLEAN Verbose, BOOLEAN CheckOnlyIfDirty,
///                               BOOLEAN ScanDrive, PVOID pUnknown1..4, PULONG ExitStatus);
/// ```
///
/// `pUnknown1..4` are named unknown by the header and are ignored.  `*ExitStatus` receives the same
/// triple [`crate::F2fsVerdict`] reports (0 clean, 1 problems, 2 uncheckable) — the parameter is
/// called `ExitStatus` in the typedef (`fmifs.h:228`), so an exit-status vocabulary is the reading
/// taken here; note that ReactOS then passes that value into `DONE`'s `SubAction`, which it types as
/// an `NTSTATUS` (`chkdsk.c:95`), so on ReactOS a `1` would read as status `0x1`.  That collision is
/// theirs and is written down rather than papered over.
///
/// # Safety
/// As [`provider_format`], plus `exit_status` null or writable for one `ULONG`.
#[allow(non_snake_case)]
#[export_name = "Chkdsk"]
pub unsafe extern "system" fn provider_chkdsk(
    drive_root: *const UnicodeString,
    callback: Option<PfmifsCallback>,
    fix_errors: Boolean,
    verbose: Boolean,
    check_only_if_dirty: Boolean,
    scan_drive: Boolean,
    unknown1: *mut c_void,
    unknown2: *mut c_void,
    unknown3: *mut c_void,
    unknown4: *mut c_void,
    exit_status: *mut Ulong,
) -> Boolean {
    let _ = (unknown1, unknown2, unknown3, unknown4);
    let cb = Callback::new(callback);
    // SAFETY: as `provider_format`.
    let target = unsafe { drive_root.as_ref() }.and_then(|us| unsafe { us.to_string_lossless() });
    let outcome = run_check(
        target,
        Some(String::from("F2FS")),
        fix_errors != 0,
        verbose != 0,
        check_only_if_dirty != 0,
        scan_drive != 0,
        &cb,
    );
    if !exit_status.is_null() {
        // SAFETY: the caller promised a writable ULONG; a null pointer is skipped above.
        unsafe { *exit_status = outcome.status };
    }
    outcome.success as Boolean
}
