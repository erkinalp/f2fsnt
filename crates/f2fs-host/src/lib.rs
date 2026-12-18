// SPDX-License-Identifier: GPL-2.0-only
//! Host block devices for [`f2fs_core`].
//!
//! The core only knows the [`BlockDevice`] trait; this crate supplies the
//! concrete backends that a POSIX or Windows process can actually open:
//!
//! * [`FileDevice`] — a regular image file, positioned reads and writes, the
//!   backend used by every test and by the CLI.
//! * [`raw::RawVolume`] — a raw volume/block device (`\\.\X:` on Windows), the
//!   backend a `WinFsp` or NT front end uses against a real disk.
//!
//! Both are deliberately positioned-I/O based (`read_at`/`write_at`) rather
//! than `Seek` + `Read`, so that concurrent readers do not share a file cursor.

#![deny(missing_docs)]
#![warn(clippy::pedantic)]

use std::fs::{File, OpenOptions};
use std::path::Path;

use f2fs_core::error::{IoError, IoErrorKind, Result};
use f2fs_core::layout::{BLK_SIZE, SUPER_OFFSET};
use f2fs_core::{BlockDevice, Error};
#[cfg(target_os = "linux")]
unsafe extern "C" {
    /// `fallocate(2)`: the only dependency-free way to punch a hole in an image file.  Advisory to
    /// the filesystem, exactly like a device discard.
    fn fallocate(fd: core::ffi::c_int, mode: core::ffi::c_int, offset: i64, len: i64)
        -> core::ffi::c_int;
}

#[cfg(target_os = "linux")]
const FALLOC_FL_KEEP_SIZE: core::ffi::c_int = 0x01;
#[cfg(target_os = "linux")]
const FALLOC_FL_PUNCH_HOLE: core::ffi::c_int = 0x02;


pub mod raw;

/// Maps a `std::io::Error` onto the core's host-independent [`IoError`].
#[must_use]
pub fn map_io(e: &std::io::Error) -> IoError {
    use std::io::ErrorKind as K;
    let kind = match e.kind() {
        K::UnexpectedEof => IoErrorKind::UnexpectedEof,
        K::PermissionDenied => IoErrorKind::PermissionDenied,
        K::NotFound => IoErrorKind::OutOfRange,
        _ => match e.raw_os_error() {
            // Windows ERROR_CRC / ERROR_DEVICE_NOT_CONNECTED style media faults
            // and POSIX EIO both land here.
            Some(5 | 23 | 1117) => IoErrorKind::MediaError,
            _ => IoErrorKind::Other,
        },
    };
    IoError::new(kind, i64::from(e.raw_os_error().unwrap_or(0)))
}


/// A [`BlockDevice`] backed by a regular file.
#[derive(Debug)]
/// Where the bytes come from: an image file, or a volume/partition opened as an NT device.
enum Backing {
    /// An image file, read and written through the standard library.
    File(std::fs::File),
    /// A volume or partition, read and written with the NT calls at explicit offsets.
    #[cfg(windows)]
    Device(f2fs_winvol::NtDevice),
}

/// A block device backed by an image file or by a volume/partition.
pub struct FileDevice {
    backing: Backing,
    blocks: u64,
    writable: bool,
}

/// Opens a `\\Device\\...` target as an NT device; `None` when the path is not one.
#[cfg(windows)]
fn open_nt_target(path: &Path, writable: bool, length_hint: Option<u64>) -> Option<Result<FileDevice>> {
    let text = path.to_str()?;
    if !text.starts_with(r"\Device\") {
        return None;
    }
    let device = match f2fs_winvol::NtDevice::open(text) {
        Some(device) => device,
        None => return Some(Err(Error::unsupported("the device could not be opened"))),
    };
    let len = length_hint
        .or_else(|| device.length())
        .unwrap_or(0);
    if len < BLK_SIZE as u64 {
        return Some(Err(Error::unsupported("device is smaller than one block")));
    }
    Some(Ok(FileDevice {
        backing: Backing::Device(device),
        blocks: len / BLK_SIZE as u64,
        writable,
    }))
}

impl core::fmt::Debug for FileDevice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let kind = match &self.backing {
            Backing::File(_) => "file",
            #[cfg(windows)]
            Backing::Device(_) => "device",
        };
        f.debug_struct("FileDevice")
            .field("backing", &kind)
            .field("blocks", &self.blocks)
            .field("writable", &self.writable)
            .finish()
    }
}

impl FileDevice {
    /// Opens an image file.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the file cannot be opened or its size cannot be
    /// determined.
    pub fn open(path: impl AsRef<Path>, writable: bool) -> Result<Self> {
        Self::open_with_hint(path, writable, None)
    }

    /// Opens an image or device when the caller already knows its byte length.
    ///
    /// `length_hint` is used for a volume or partition the platform cannot size;
    /// `None` lets the device answer for itself.
    pub fn open_with_hint(
        path: impl AsRef<Path>,
        writable: bool,
        length_hint: Option<u64>,
    ) -> Result<Self> {
        // Two kinds of target, two ways in:
        //
        // * an **image file** is opened with `OpenOptions` and read with `read_at`/`write_at`;
        // * a **volume or partition** (`\Device\Harddisk0\Partition1`, `\Device\HarddiskVolume1`) is opened
        //   through the NT object manager and read/written with `NtReadFile`/`NtWriteFile` at explicit
        //   offsets, which is exactly how ReactOS's own FAT formatter does it
        //   (`sdk/lib/fslib/vfatlib/vfatlib.c`).  `std::fs::File` cannot be used there: `CreateFileW` does not
        //   name these paths, and a volume reports a size of zero through the file APIs.  Measured: the NT open
        //   plus a marker write succeed on the partition the installer has just created, while the `File` path
        //   never reached its write.
        let requested = path.as_ref();
        #[cfg(windows)]
        if let Some(opened) = open_nt_target(requested, writable, length_hint) {
            return opened;
        }


        let effective = f2fs_winvol::effective_path(requested);
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(&effective)
            .map_err(|e| Error::Io(map_io(&e)))?;
        let mut len = file.metadata().map_err(|e| Error::Io(map_io(&e)))?.len();
        if len == 0 {
            // Volumes report a size of zero through the file APIs; ask the storage stack instead.
            len = f2fs_winvol::volume_length(&file).unwrap_or(0);
        }
        if len < BLK_SIZE as u64 {
            return Err(Error::unsupported("device is smaller than one block"));
        }
        Ok(Self { backing: Backing::File(file), blocks: len / BLK_SIZE as u64, writable })
    }

    /// Opens an image file read-only.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the file cannot be opened.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path, false)
    }

    /// Addressable blocks.
    #[must_use]
    pub fn block_count(&self) -> u64 {
        self.blocks
    }

    /// Reads the primary superblock copy.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the read fails.
    pub fn read_superblock_raw(&self) -> Result<[u8; 3072]> {
        let mut buf = [0u8; BLK_SIZE];
        self.read_block(0, &mut buf).map_err(Error::Io)?;
        let mut sb = [0u8; 3072];
        sb.copy_from_slice(&buf[SUPER_OFFSET..SUPER_OFFSET + 3072]);
        Ok(sb)
    }
}

#[cfg(unix)]
use std::os::unix::fs::FileExt;

#[cfg(unix)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    f.read_exact_at(buf, off)
}

#[cfg(unix)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    f.write_all_at(buf, off)
}

#[cfg(windows)]
use std::os::windows::fs::FileExt;

#[cfg(windows)]
fn pread(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    // `seek_read` may return short; loop until satisfied.
    let mut done = 0usize;
    while done < buf.len() {
        let n = f.seek_read(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        done += n;
    }
    Ok(())
}

#[cfg(windows)]
fn pwrite(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = f.seek_write(&buf[done..], off + done as u64)?;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
        }
        done += n;
    }
    Ok(())
}

impl BlockDevice for FileDevice {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        let off = block
            .checked_mul(BLK_SIZE as u64)
            .ok_or_else(|| IoError::new(IoErrorKind::OutOfRange, 0))?;
        if block >= self.blocks {
            return Err(IoError::new(IoErrorKind::OutOfRange, 0));
        }
        match &self.backing {
            Backing::File(file) => pread(file, &mut buf[..BLK_SIZE], off).map_err(|e| map_io(&e)),
            #[cfg(windows)]
            Backing::Device(device) => nt_result(device.read_at(off, &mut buf[..BLK_SIZE])),
        }
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        if !self.writable {
            return Err(IoError::new(IoErrorKind::PermissionDenied, 0));
        }
        let off = block
            .checked_mul(BLK_SIZE as u64)
            .ok_or_else(|| IoError::new(IoErrorKind::OutOfRange, 0))?;
        if block >= self.blocks {
            return Err(IoError::new(IoErrorKind::OutOfRange, 0));
        }
        match &self.backing {
            Backing::File(file) => pwrite(file, &buf[..BLK_SIZE], off).map_err(|e| map_io(&e)),
            #[cfg(windows)]
            Backing::Device(device) => nt_result(device.write_at(off, &buf[..BLK_SIZE])),
        }
    }

    fn is_writable(&self) -> bool {
        self.writable
    }

    fn discard(&self, offset: u64, len: u64) -> core::result::Result<(), IoError> {
        if !self.writable {
            return Ok(());
        }
        match &self.backing {
            Backing::File(file) => {
                #[cfg(target_os = "linux")]
                {
                    use std::os::unix::io::AsRawFd;
                    let bytes = self.blocks.saturating_mul(BLK_SIZE as u64);
                    let end = offset.saturating_add(len).min(bytes);
                    if end > offset {
                        let off = i64::try_from(offset)
                            .map_err(|_| IoError::new(IoErrorKind::OutOfRange, 0))?;
                        let length = i64::try_from(end - offset)
                            .map_err(|_| IoError::new(IoErrorKind::OutOfRange, 0))?;
                        // SAFETY: `as_raw_fd` is a live descriptor for this file, the mode is a
                        // kernel constant, and the range is checked against the image size.
                        let rc = unsafe {
                            fallocate(
                                file.as_raw_fd(),
                                FALLOC_FL_KEEP_SIZE | FALLOC_FL_PUNCH_HOLE,
                                off,
                                length,
                            )
                        };
                        if rc != 0 {
                            return Err(map_io(&std::io::Error::last_os_error()));
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                let _ = (offset, len, file);
                Ok(())
            }
            // A device needs a storage-level trim (an SRB), which this host path does not issue;
            // the filesystem's correctness never depends on the hint.
            #[cfg(windows)]
            Backing::Device(_) => Ok(()),
        }
    }

    fn flush(&self) -> core::result::Result<(), IoError> {
        match &self.backing {
            Backing::File(file) => file.sync_all().map_err(|e| map_io(&e)),
            // A device write is already on its way to the medium when `NtWriteFile` returns under
            // `FILE_SYNCHRONOUS_IO_ALERT`; there is no user-mode buffer left to flush, and `FSCTL_...FLUSH` is
            // the volume owner's job, not a formatter's.
            #[cfg(windows)]
            Backing::Device(_) => Ok(()),
        }
    }
}

/// Turns an NT status from a device read or write into the crate's error.
#[cfg(windows)]
fn nt_result(status: i32) -> core::result::Result<(), IoError> {
    if status >= 0 {
        Ok(())
    } else {
        Err(IoError::new(IoErrorKind::Other, i64::from(status)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_device_reads_and_bounds_checks() {
        let dir = std::env::temp_dir().join("f2fsnt-host-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.bin");
        std::fs::write(&path, vec![0u8; BLK_SIZE * 4]).unwrap();

        let dev = FileDevice::open_read_only(&path).unwrap();
        assert_eq!(dev.block_count(), 4);
        let mut b = [0u8; BLK_SIZE];
        dev.read_block(3, &mut b).unwrap();
        assert_eq!(dev.read_block(4, &mut b).unwrap_err().kind, IoErrorKind::OutOfRange);
        assert_eq!(
            dev.write_block(0, &b).unwrap_err().kind,
            IoErrorKind::PermissionDenied
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn too_small_device_is_rejected() {
        let dir = std::env::temp_dir().join("f2fsnt-host-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny.bin");
        std::fs::write(&path, vec![0u8; 100]).unwrap();
        assert!(FileDevice::open_read_only(&path).is_err());
        std::fs::remove_file(&path).ok();
    }
}

