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
pub struct FileDevice {
    file: File,
    blocks: u64,
    writable: bool,
}

impl FileDevice {
    /// Opens an image file.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the file cannot be opened or its size cannot be
    /// determined.
    pub fn open(path: impl AsRef<Path>, writable: bool) -> Result<Self> {
        // A volume target is opened through the Win32 device namespace; an image file is opened as it is.
        //
        // An NT device name (`\Device\HarddiskVolume1`) has several Win32 spellings and ReactOS accepts
        // different ones than Windows does -- and one of them (`\\?\GLOBALROOT\...`) does not fail there, it
        // blocks the caller forever -- so the candidates are tried in the order the platform has been measured
        // to answer, and the first that opens wins.
        let requested = path.as_ref();
        // An NT device (`\Device\Harddisk0\Partition1`) is opened through `NtCreateFile` first: it is the
        // one spelling the storage stack always answers, and the only one that does not make ReactOS try to
        // mount the volume first.
        let nt_device = requested.to_str().and_then(f2fs_winvol::open_nt_device);
        let candidates = requested.to_str().map(f2fs_winvol::device_path_candidates).unwrap_or_default();
        let mut opened = None;
        let mut last_error: Option<std::io::Error> = None;
        for candidate in &candidates {
            match OpenOptions::new().read(true).write(writable).open(candidate) {
                Ok(file) => {
                    opened = Some(file);
                    break;
                }
                Err(e) => last_error = Some(e),
            }
        }
        let file = match opened.or(nt_device) {
            Some(file) => file,
            None => {
                let effective = f2fs_winvol::effective_path(requested);
                match OpenOptions::new().read(true).write(writable).open(&effective) {
                    Ok(file) => file,
                    Err(e) => return Err(Error::Io(map_io(last_error.as_ref().unwrap_or(&e)))),
                }
            }
        };
        let mut len = file
            .metadata()
            .map_err(|e| Error::Io(map_io(&e)))?
            .len();
        if len == 0 {
            // Volumes report a size of zero through the file APIs; ask the storage stack instead.
            len = f2fs_winvol::volume_length(&file).unwrap_or(0);
        }
        if len < BLK_SIZE as u64 {
            return Err(Error::unsupported("device is smaller than one block"));
        }
        Ok(Self { file, blocks: len / BLK_SIZE as u64, writable })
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
        pread(&self.file, &mut buf[..BLK_SIZE], off).map_err(|e| map_io(&e))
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
        pwrite(&self.file, &buf[..BLK_SIZE], off).map_err(|e| map_io(&e))
    }

    fn is_writable(&self) -> bool {
        self.writable
    }

    fn flush(&self) -> core::result::Result<(), IoError> {
        self.file.sync_all().map_err(|e| map_io(&e))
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

