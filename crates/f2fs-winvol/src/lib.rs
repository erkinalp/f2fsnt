// SPDX-License-Identifier: GPL-2.0-only
//! Windows volume plumbing for [`f2fs_host`].
//!
//! Two things a formatter needs that the ordinary file APIs do not answer for a volume:
//!
//! * the **device path**: callers name a volume `D:`, `D:\` or `\??\D:`, and `CreateFile` opens volumes only
//!   through the `\\.\` namespace;
//! * the **size**: `GetFileSize` reports zero for `\\.\D:`, so a formatter sizing its work from the file API
//!   would refuse every real volume.
//!
//! This crate holds both, and nothing else.  It is separate from `f2fs-host` so that the host layer stays
//! free of `unsafe` -- the workspace forbids `unsafe_code` there, and the FFI belongs in one small,
//! auditable place rather than being allowed crate-wide.

#![deny(missing_docs)]
#![warn(clippy::pedantic)]

use std::path::Path;

/// The Win32 device path for a volume target, or `None` when the target is an ordinary file.
///
/// Accepts the forms callers actually use -- `D:`, `D:\`, and the NT form `\??\D:` -- and returns `\\.\D:`.
/// A path that is already a device path of that shape is returned unchanged; anything else (an image file, a
/// `\\.\PhysicalDrive0`, an empty string) yields `None`, so the caller opens it as the file it is.
///
/// # Examples
///
/// ```
/// # use f2fs_winvol::volume_device_path;
/// assert_eq!(volume_device_path("D:").as_deref(), Some(r"\\.\D:"));
/// assert_eq!(volume_device_path(r"\??\d:\").as_deref(), Some(r"\\.\D:"));
/// assert_eq!(volume_device_path(r"C:\images\vol.img"), None);
/// ```
#[must_use]
pub fn volume_device_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let letter = if let Some(rest) = trimmed.strip_prefix(r"\??\") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix(r"\\.\") {
        // Already a device path: accept only the single-drive form, and keep it as written.
        if rest.len() == 2 && rest.ends_with(':') && rest.as_bytes()[0].is_ascii_alphabetic() {
            return Some(path.to_owned());
        }
        return None;
    } else {
        trimmed
    };
    if letter.len() == 2 && letter.ends_with(':') {
        let drive = letter.as_bytes()[0];
        if drive.is_ascii_alphabetic() {
            return Some(format!(r"\\.\{}:", (drive as char).to_ascii_uppercase()));
        }
    }
    None
}

/// The Win32 form of an NT device path (`\Device\HarddiskVolume1`), or `None` when the path is not one.
///
/// The setup names a volume by its NT device name (`\Device\HarddiskVolume1`), which `CreateFile` cannot open
/// directly; the Win32-accessible spelling of the same object is `\\?\GLOBALROOT\Device\HarddiskVolume1`.
#[must_use]
pub fn globalroot_path(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches(['\\', '/']);
    let device = trimmed.strip_prefix(r"\Device\")?;
    if device.is_empty() {
        return None;
    }
    Some(format!(r"\\?\GLOBALROOT\Device\{device}"))
}

/// Every spelling of a device path worth trying, in the order a Win32 `CreateFile` is most likely to accept
/// them.
///
/// The setup names a volume by its NT device name (`\Device\HarddiskVolume1`).  Win32 cannot open that
/// spelling directly; the documented accessor is `\\?\GLOBALROOT\Device\...`, and some builds also accept
/// the path verbatim or with an `\??\` prefix (an NT path that `RtlDosPathNameToNtPathName` passes through).
/// Rather than guessing which one this platform honours, the caller tries them in order.
#[must_use]
pub fn device_path_candidates(path: &str) -> Vec<String> {
    let Some(text) = path.to_str_opt() else { return Vec::new() };
    let trimmed = text.trim_end_matches(['\\', '/']);
    if !trimmed.starts_with(r"\Device\") {
        return Vec::new();
    }
    vec![
        format!(r"\??\{}", &trimmed[1..]),
        trimmed.to_owned(),
        format!(r"\\?\GLOBALROOT{trimmed}"),
    ]
}

/// Small helper so the candidate builder reads the same on every edition.
trait StrOpt {
    fn to_str_opt(&self) -> Option<&str>;
}

impl StrOpt for str {
    fn to_str_opt(&self) -> Option<&str> {
        Some(self)
    }
}

/// Opens a volume or image through the right namespace: drive letters as `\\.\X:`, NT device paths through
/// `\\?\GLOBALROOT`, files as given.
#[must_use]
pub fn effective_path(path: &Path) -> std::path::PathBuf {
    let Some(text) = path.to_str() else { return path.to_path_buf() };
    if let Some(mapped) = volume_device_path(text) {
        return std::path::PathBuf::from(mapped);
    }
    if let Some(mapped) = globalroot_path(text) {
        return std::path::PathBuf::from(mapped);
    }
    path.to_path_buf()
}

/// The length of a volume, through `IOCTL_DISK_GET_LENGTH_INFO`.
///
/// Returns `None` when the handle is not a volume (an image file answers through `File::metadata` instead) or
/// the device does not answer.  On non-Windows platforms this always returns `None`: there is no equivalent
/// question to ask, and callers use the file size.
#[must_use]
#[cfg(windows)]
pub fn volume_length(file: &std::fs::File) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// `CTL_CODE(IOCTL_DISK_BASE, 0x0017, METHOD_BUFFERED, FILE_ANY_ACCESS)` (`winioctl.h`); the Win32
    /// bindings do not carry the disk IOCTLs, so the value is spelled out with its derivation.
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    let mut length: i64 = 0;
    let mut returned: u32 = 0;
    // SAFETY: the handle belongs to a live `File`, and the output buffer is a live `i64` of the size passed.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_DISK_GET_LENGTH_INFO,
            core::ptr::null(),
            0,
            core::ptr::addr_of_mut!(length).cast(),
            core::mem::size_of::<i64>() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok != 0 && length > 0 { Some(length as u64) } else { None }
}

/// No volume length to ask for on this platform.
#[must_use]
#[cfg(not(windows))]
pub fn volume_length(_file: &std::fs::File) -> Option<u64> {
    None
}


/// The NT device name of a partition, from the setup's own disk and partition numbers.
///
/// This is the name the storage stack actually uses (`\Device\Harddisk0\Partition1`) and the only one that
/// does not go through the mount manager: opening a *volume* (`C:` or `\Device\HarddiskVolume1`) for raw
/// writes makes ReactOS try to mount it first, and while the setup holds the volume that open blocks forever
/// (measured: the installer's format step froze with nothing written).  The partition object has no such
/// entanglement.
#[must_use]
pub fn partition_device_path(disk: u32, partition: u32) -> String {
    format!(r"\Device\Harddisk{disk}\Partition{partition}")
}

/// Opens an NT device (`\Device\...`) for positioned reads and writes.
///
/// `NtOpenFile` is used directly: `CreateFileW` cannot name these paths, and its `\\?\GLOBALROOT` spelling
/// blocks on ReactOS.  The returned `File` is an ordinary handle to the same object, so `read_at`/`write_at`
/// work on it; a volume or partition reports a size of zero through the file APIs, which is why
/// [`volume_length`] exists.
///
/// The declarations come from Microsoft's `windows-sys` (windows-rs) rather than from hand-written blocks:
/// the struct layouts (`OBJECT_ATTRIBUTES`, `UNICODE_STRING`, `IO_STATUS_BLOCK`) and the flag values are the
/// documented ones, which is exactly what hand-rolling got wrong here before.
#[must_use]
#[cfg(windows)]
pub fn open_nt_device(path: &str) -> Option<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_NON_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT, NtOpenFile};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::Kernel::OBJ_CASE_INSENSITIVE;

    let mut wide: Vec<u16> = path.encode_utf16().collect();
    let mut name = UNICODE_STRING {
        Length: (wide.len() * 2) as u16,
        MaximumLength: (wide.len() * 2 + 2) as u16,
        Buffer: wide.as_mut_ptr(),
    };
    let mut attributes = OBJECT_ATTRIBUTES {
        Length: core::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: core::ptr::null_mut(),
        ObjectName: &mut name,
        Attributes: OBJ_CASE_INSENSITIVE as u32,
        SecurityDescriptor: core::ptr::null(),
        SecurityQualityOfService: core::ptr::null(),
    };
    let mut iosb = IO_STATUS_BLOCK {
        Anonymous: windows_sys::Win32::System::IO::IO_STATUS_BLOCK_0 { Status: 0 },
        Information: 0,
    };
    let mut handle: HANDLE = core::ptr::null_mut();
    // SAFETY: every pointer above refers to a live local; the handle is checked before it is wrapped.
    let status = unsafe {
        NtOpenFile(
            &mut handle,
            GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
            &mut attributes,
            &mut iosb,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
        )
    };
    if status < 0 || handle.is_null() {
        return None;
    }
    // SAFETY: `handle` is an open handle owned by the caller from here on.
    Some(unsafe { std::fs::File::from_raw_handle(handle as std::os::windows::raw::HANDLE) })
}

/// No NT device to open on this platform.
#[must_use]
#[cfg(not(windows))]
pub fn open_nt_device(_path: &str) -> Option<std::fs::File> {
    None
}

#[cfg(test)]
mod tests {
    use super::volume_device_path;

    #[test]
    fn drive_letters_become_device_paths() {
        assert_eq!(volume_device_path("D:").as_deref(), Some(r"\\.\D:"));
        assert_eq!(volume_device_path("d:\\").as_deref(), Some(r"\\.\D:"));
        assert_eq!(volume_device_path(r"\??\D:").as_deref(), Some(r"\\.\D:"));
        assert_eq!(volume_device_path(r"\\.\d:").as_deref(), Some(r"\\.\d:"));
    }

    #[test]
    fn device_path_candidates_try_the_documented_spellings_first() {
        use super::device_path_candidates;
        let candidates = device_path_candidates(r"\Device\HarddiskVolume1");
        assert_eq!(candidates.first().map(String::as_str), Some(r"\??\Device\HarddiskVolume1"));
        assert_eq!(candidates.get(1).map(String::as_str), Some(r"\Device\HarddiskVolume1"));
        assert_eq!(candidates.last().map(String::as_str),
                   Some(r"\\?\GLOBALROOT\Device\HarddiskVolume1"));
        assert!(device_path_candidates("C:").is_empty());
        assert!(device_path_candidates(r"C:\images\vol.img").is_empty());
    }

    #[test]
    fn partition_paths_name_the_partition_object() {
        use super::partition_device_path;
        assert_eq!(partition_device_path(0, 1), r"\Device\Harddisk0\Partition1");
        assert_eq!(partition_device_path(2, 4), r"\Device\Harddisk2\Partition4");
    }

    #[test]
    fn nt_device_paths_go_through_globalroot() {
        use super::globalroot_path;
        assert_eq!(globalroot_path(r"\Device\HarddiskVolume1").as_deref(),
                   Some(r"\\?\GLOBALROOT\Device\HarddiskVolume1"));
        assert_eq!(globalroot_path(r"\Device\Harddisk0\Partition1").as_deref(),
                   Some(r"\\?\GLOBALROOT\Device\Harddisk0\Partition1"));
        assert_eq!(globalroot_path(r"\??\D:"), None);
        assert_eq!(globalroot_path("C:"), None);
    }

    #[test]
    fn images_and_other_devices_are_left_alone() {
        assert_eq!(volume_device_path(r"C:\images\vol.img"), None);
        assert_eq!(volume_device_path("vol.img"), None);
        assert_eq!(volume_device_path(r"\\.\PhysicalDrive0"), None);
        assert_eq!(volume_device_path(""), None);
        assert_eq!(volume_device_path("AB:"), None);
    }
}
