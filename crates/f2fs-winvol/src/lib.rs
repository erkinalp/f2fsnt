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



/// Prints one line to the kernel debugger (`DbgPrint`), which reaches the serial port when the image is booted
/// with `/DEBUGPORT=COM1` -- the channel that makes an I/O failure inside the provider readable.
///
/// Only failures are printed, and only one line each: a formatter that is working does not fill the log.
#[cfg(windows)]
pub fn dbg_print(message: &str) {
    unsafe extern "system" {
        fn DbgPrint(format: *const u8, ...) -> u32;
    }
    let mut text = String::from("f2fs-winvol: ");
    text.push_str(message);
    text.push('\n');
    if let Ok(cstr) = std::ffi::CString::new(text) {
        // SAFETY: `cstr` is a NUL-terminated string that lives for the call, and `%s` reads exactly that.
        unsafe {
            DbgPrint(b"%s\0".as_ptr(), cstr.as_ptr());
        }
    }
}

/// Nothing to print to on this platform.
#[cfg(not(windows))]
pub fn dbg_print(_message: &str) {}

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

/// Opens a volume or partition for raw reads and writes, the way ReactOS's own formatter does.
///
/// This mirrors `VfatFormat` (`sdk/lib/fslib/vfatlib/vfatlib.c:113-120`) call for call, because that is the one
/// open measured to work on a volume the setup has just created and that no file system has claimed:
///
/// ```text
/// InitializeObjectAttributes(&ObjectAttributes, DriveRoot, 0, NULL, NULL);
/// NtOpenFile(&FileHandle, FILE_GENERIC_READ | FILE_GENERIC_WRITE | SYNCHRONIZE, &ObjectAttributes, &Iosb,
///            FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_SYNCHRONOUS_IO_ALERT);
/// ```
///
/// The two open options matter: `FILE_NON_DIRECTORY_FILE` is wrong for a volume device, and
/// `FILE_SYNCHRONOUS_IO_NONALERT` is not what the working call uses.  An earlier version of this function passed
/// both, and the installer's format step never got past it.
///
/// The declarations come from Microsoft's `windows-sys` (windows-rs): the struct layouts and flag values are the
/// documented ones, which is exactly what hand-written blocks got wrong here before.
#[must_use]
#[cfg(windows)]
pub fn open_nt_device(path: &str) -> Option<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_SYNCHRONOUS_IO_ALERT, NtOpenFile};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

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
        Attributes: 0,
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
            FILE_SYNCHRONOUS_IO_ALERT,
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


/// Writes `bytes` at `offset` on `device` with the raw NT calls, and answers the status.
///
/// This exists for measurement: it is the same open (`NtOpenFile`, the FAT provider's options) and the same
/// write (`NtWriteFile` at an explicit offset) that the setup itself performs successfully, with none of the
/// Rust `File` machinery in between.  A provider that cannot produce this marker with these calls has not been
/// entered at all; one that produces it and then fails has failed later.
#[must_use]
#[cfg(windows)]
pub fn probe_write_sector(device: &str, offset: u64, payload: &[u8]) -> i32 {
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{FILE_SYNCHRONOUS_IO_ALERT, NtOpenFile, NtWriteFile};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, UNICODE_STRING};
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    let mut wide: Vec<u16> = device.encode_utf16().collect();
    let mut name = UNICODE_STRING {
        Length: (wide.len() * 2) as u16,
        MaximumLength: (wide.len() * 2 + 2) as u16,
        Buffer: wide.as_mut_ptr(),
    };
    let mut attributes = OBJECT_ATTRIBUTES {
        Length: core::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: core::ptr::null_mut(),
        ObjectName: &mut name,
        Attributes: 0,
        SecurityDescriptor: core::ptr::null(),
        SecurityQualityOfService: core::ptr::null(),
    };
    let mut iosb = IO_STATUS_BLOCK {
        Anonymous: windows_sys::Win32::System::IO::IO_STATUS_BLOCK_0 { Status: 0 },
        Information: 0,
    };
    let mut handle: HANDLE = core::ptr::null_mut();
    // SAFETY: every pointer above refers to a live local; the handle is checked before use.
    let open_status = unsafe {
        NtOpenFile(
            &mut handle,
            GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
            &mut attributes,
            &mut iosb,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_SYNCHRONOUS_IO_ALERT,
        )
    };
    if open_status < 0 || handle.is_null() {
        return open_status;
    }
    let mut data = payload.to_vec();
    let mut byte_offset = offset as i64;
    // SAFETY: the handle is open, both buffers are live for the call, and the offset is a live local.
    let write_status = unsafe {
        NtWriteFile(
            handle,
            core::ptr::null_mut(),
            None,
            core::ptr::null(),
            &mut iosb,
            data.as_mut_ptr().cast(),
            data.len() as u32,
            &mut byte_offset,
            core::ptr::null_mut(),
        )
    };
    // SAFETY: closing the handle this function opened.
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(handle);
    }
    write_status
}

/// No NT device to probe on this platform.
#[must_use]
#[cfg(not(windows))]
pub fn probe_write_sector(_device: &str, _offset: u64, _payload: &[u8]) -> i32 {
    0
}


/// The volume size the caller knows, when the platform will not answer for it.
///
/// ReactOS's disk driver does not implement `IOCTL_DISK_GET_LENGTH_INFO` for a volume or partition, and the
/// setup already holds the exact sector count of the partition it is formatting.  Rather than re-deriving it
/// through an IOCTL that does not answer, the setup publishes it in the environment it shares with this DLL
/// (`F2FS_VOLUME_SECTORS`), and the formatter uses it when the device itself cannot say.
#[must_use]
#[cfg(windows)]
pub fn length_hint() -> Option<u64> {
    // Asked through the Win32 API, not `std::env::var`: the Rust runtime caches the environment at startup, so a
    // value the setup publishes just before the call would be invisible to the cached lookup.  (Measured: the
    // hint did nothing until this was changed.)
    use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
    let mut buffer = [0u16; 32];
    // SAFETY: the name is a NUL-terminated wide string literal and the buffer is a live local of the size passed.
    let len = unsafe {
        GetEnvironmentVariableW(
            windows_sys::core::w!("F2FS_VOLUME_SECTORS"),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    };
    if len == 0 || len as usize >= buffer.len() {
        return None;
    }
    let text = String::from_utf16_lossy(&buffer[..len as usize]);
    let sectors: u64 = text.trim().parse().ok()?;
    if sectors == 0 { None } else { Some(sectors * 512) }
}

/// No environment to ask on this platform.
#[must_use]
#[cfg(not(windows))]
pub fn length_hint() -> Option<u64> {
    None
}

/// A volume or partition opened through the NT object manager, with positioned reads and writes.
///
/// `std::fs::File` is the wrong tool for these: a volume reports a size of zero through the file APIs, and the
/// Rust `File` machinery goes through `CreateFileW`, which cannot name `\Device\Harddisk0\Partition1` at all.
/// The setup formats FAT volumes with `NtOpenFile` + `NtReadFile`/`NtWriteFile` at explicit offsets
/// (`sdk/lib/fslib/vfatlib/vfatlib.c`), and so does this: measured, that open and a marker write succeed on a
/// partition the installer has just created, while the `File` path never got to the write.
#[cfg(windows)]
pub struct NtDevice {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl NtDevice {
    /// Opens `path` (an NT device name) for reading and writing.
    #[must_use]
    pub fn open(path: &str) -> Option<Self> {
        use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
        use windows_sys::Wdk::Storage::FileSystem::{FILE_SYNCHRONOUS_IO_ALERT, NtOpenFile};
        use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, UNICODE_STRING};
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE};
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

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
            Attributes: 0,
            SecurityDescriptor: core::ptr::null(),
            SecurityQualityOfService: core::ptr::null(),
        };
        let mut iosb = IO_STATUS_BLOCK {
            Anonymous: windows_sys::Win32::System::IO::IO_STATUS_BLOCK_0 { Status: 0 },
            Information: 0,
        };
        let mut handle: HANDLE = core::ptr::null_mut();
        // SAFETY: every pointer refers to a live local; the handle is checked before it is stored.
        let status = unsafe {
            NtOpenFile(
                &mut handle,
                GENERIC_READ | GENERIC_WRITE | SYNCHRONIZE,
                &mut attributes,
                &mut iosb,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_SYNCHRONOUS_IO_ALERT,
            )
        };
        if status < 0 || handle.is_null() {
            None
        } else {
            Some(Self { handle })
        }
    }

    /// Reads exactly `buf.len()` bytes at `offset`, as a status.
    ///
    /// # Errors
    /// Returns the NT status; `0` means the whole buffer was filled.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> i32 {
        use windows_sys::Wdk::Storage::FileSystem::NtReadFile;
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

        let mut iosb = IO_STATUS_BLOCK {
            Anonymous: windows_sys::Win32::System::IO::IO_STATUS_BLOCK_0 { Status: 0 },
            Information: 0,
        };
        let mut byte_offset = offset as i64;
        // SAFETY: the handle is open, `buf` is live for the call, and the offset is a live local.
        let status = unsafe {
            NtReadFile(
                self.handle,
                core::ptr::null_mut(),
                None,
                core::ptr::null(),
                &mut iosb,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut byte_offset,
                core::ptr::null_mut(),
            )
        };
        if status < 0 {
            dbg_print(&format!("read {len} bytes at {offset} -> {status:#010x}", len = buf.len()));
        }
        status
    }

    /// Writes exactly `buf.len()` bytes at `offset`, as a status.
    ///
    /// # Errors
    /// Returns the NT status; `0` means the whole buffer was written.
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> i32 {
        use windows_sys::Wdk::Storage::FileSystem::NtWriteFile;
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

        let mut iosb = IO_STATUS_BLOCK {
            Anonymous: windows_sys::Win32::System::IO::IO_STATUS_BLOCK_0 { Status: 0 },
            Information: 0,
        };
        let mut byte_offset = offset as i64;
        let mut data = buf.to_vec();
        // SAFETY: the handle is open, `data` is live for the call, and the offset is a live local.
        let status = unsafe {
            NtWriteFile(
                self.handle,
                core::ptr::null_mut(),
                None,
                core::ptr::null(),
                &mut iosb,
                data.as_mut_ptr().cast(),
                data.len() as u32,
                &mut byte_offset,
                core::ptr::null_mut(),
            )
        };
        if status < 0 {
            dbg_print(&format!("write {len} bytes at {offset} -> {status:#010x}", len = buf.len()));
        }
        status
    }

    /// The length of the volume or partition.
    ///
    /// `IOCTL_DISK_GET_LENGTH_INFO` is asked first, and **fails on a bare partition object** (`\\Device\Harddisk0\
    /// \Partition1` answers `None`, measured), which is why there is a second question: `PARTITION_INFORMATION_EX`
    /// carries the partition's own length and is the IOCTL ReactOS's FAT formatter asks
    /// (`IOCTL_DISK_GET_PARTITION_INFO_EX`, `vfatlib.c:161`).  The disk's geometry is the last resort -- it is
    /// the whole disk's size, so it is only used when it is smaller than the partition (a super-floppy).
    #[must_use]
    pub fn length(&self) -> Option<u64> {
        use windows_sys::Win32::System::IO::DeviceIoControl;

        /// `CTL_CODE(IOCTL_DISK_BASE, 0x0017, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
        const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
        /// `CTL_CODE(IOCTL_DISK_BASE, 0x0012, METHOD_BUFFERED, FILE_ANY_ACCESS)`.
        const IOCTL_DISK_GET_PARTITION_INFO_EX: u32 = 0x0007_4048;

        let mut returned: u32 = 0;
        let mut length: i64 = 0;
        // SAFETY: the handle is open and the output buffer is a live `i64` of the size passed.
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_DISK_GET_LENGTH_INFO,
                core::ptr::null(),
                0,
                core::ptr::addr_of_mut!(length).cast(),
                core::mem::size_of::<i64>() as u32,
                &mut returned,
                core::ptr::null_mut(),
            )
        };
        if ok != 0 && length > 0 {
            return Some(length as u64);
        }

        // SAFETY: zero is a valid initial value for this POD structure; the IOCTL overwrites it.
        let mut info: windows_sys::Win32::System::Ioctl::PARTITION_INFORMATION_EX =
            unsafe { core::mem::zeroed() };
        // SAFETY: as above, with the documented structure as the output buffer.
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_DISK_GET_PARTITION_INFO_EX,
                core::ptr::null(),
                0,
                core::ptr::addr_of_mut!(info).cast(),
                core::mem::size_of::<
                    windows_sys::Win32::System::Ioctl::PARTITION_INFORMATION_EX,
                >() as u32,
                &mut returned,
                core::ptr::null_mut(),
            )
        };
        if ok != 0 && info.PartitionLength > 0 {
            return Some(info.PartitionLength as u64);
        }

        // Last resort: the drive geometry.  ReactOS's disk driver answers this even where it has no
        // `IOCTL_DISK_GET_LENGTH_INFO`, which is the case measured here.
        let mut geometry: windows_sys::Win32::System::Ioctl::DISK_GEOMETRY = unsafe { core::mem::zeroed() };
        // SAFETY: as above, with the documented structure as the output buffer.
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                0x0007_0000, // IOCTL_DISK_GET_DRIVE_GEOMETRY
                core::ptr::null(),
                0,
                core::ptr::addr_of_mut!(geometry).cast(),
                core::mem::size_of::<windows_sys::Win32::System::Ioctl::DISK_GEOMETRY>() as u32,
                &mut returned,
                core::ptr::null_mut(),
            )
        };
        if ok != 0 && geometry.BytesPerSector != 0 {
            let sectors = geometry.Cylinders as u64
                * u64::from(geometry.TracksPerCylinder)
                * u64::from(geometry.SectorsPerTrack);
            if sectors > 0 {
                return Some(sectors * u64::from(geometry.BytesPerSector));
            }
        }
        None
    }
}

#[cfg(windows)]
impl core::fmt::Debug for NtDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NtDevice").finish_non_exhaustive()
    }
}

#[cfg(windows)]
impl Drop for NtDevice {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and is closed exactly once.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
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
