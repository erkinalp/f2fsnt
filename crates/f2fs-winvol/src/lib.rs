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

/// Opens a volume or image through the right namespace: volumes as `\\.\X:`, files as given.
#[must_use]
pub fn effective_path(path: &Path) -> std::path::PathBuf {
    path.to_str()
        .and_then(volume_device_path)
        .map_or_else(|| path.to_path_buf(), std::path::PathBuf::from)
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

    #[repr(C)]
    struct LengthInfo {
        length: i64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut core::ffi::c_void,
            code: u32,
            in_buffer: *mut core::ffi::c_void,
            in_size: u32,
            out_buffer: *mut core::ffi::c_void,
            out_size: u32,
            returned: *mut u32,
            overlapped: *mut core::ffi::c_void,
        ) -> i32;
    }

    /// `CTL_CODE(IOCTL_DISK_BASE, 0x0017, METHOD_BUFFERED, FILE_ANY_ACCESS)` (`winioctl.h`).
    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    let mut info = LengthInfo { length: 0 };
    let mut returned = 0u32;
    // SAFETY: the handle comes from an open `File` that outlives the call, the output buffer is ours for
    // `size_of::<LengthInfo>()` bytes, and the kernel writes at most that many.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast(),
            IOCTL_DISK_GET_LENGTH_INFO,
            core::ptr::null_mut(),
            0,
            core::ptr::addr_of_mut!(info).cast(),
            core::mem::size_of::<LengthInfo>() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok != 0 && info.length > 0 { Some(info.length as u64) } else { None }
}

/// No volume length to ask for on this platform.
#[must_use]
#[cfg(not(windows))]
pub fn volume_length(_file: &std::fs::File) -> Option<u64> {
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
    fn images_and_other_devices_are_left_alone() {
        assert_eq!(volume_device_path(r"C:\images\vol.img"), None);
        assert_eq!(volume_device_path("vol.img"), None);
        assert_eq!(volume_device_path(r"\\.\PhysicalDrive0"), None);
        assert_eq!(volume_device_path(""), None);
        assert_eq!(volume_device_path("AB:"), None);
    }
}
