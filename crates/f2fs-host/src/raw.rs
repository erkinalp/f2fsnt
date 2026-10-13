// SPDX-License-Identifier: GPL-2.0-only
//! Raw volume access.
//!
//! On Windows this opens `\\.\X:` (a volume without a mounted filesystem) with
//! `FILE_FLAG_NO_BUFFERING`-compatible alignment requirements; on POSIX it
//! opens a block device node.  Both are called out as `raw-volume` because they
//! need privileges and are only used by the mount front ends.

#![deny(missing_docs)]

use f2fs_core::error::{IoError, IoErrorKind, Result};
use f2fs_core::layout::BLK_SIZE;
use f2fs_core::BlockDevice;

/// A [`BlockDevice`] over a raw volume or block-device node.
#[derive(Debug)]
pub struct RawVolume {
    inner: crate::FileDevice,
}

impl RawVolume {
    /// Opens a raw volume path for reading only.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the volume cannot be opened.
    pub fn open_read_only(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self { inner: crate::FileDevice::open_read_only(path)? })
    }

    /// Opens a raw volume path for read/write.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if the volume cannot be opened.
    pub fn open_read_write(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self { inner: crate::FileDevice::open(path, true)? })
    }

    /// The canonical Windows device path for a drive letter, e.g. `\\.\D:`.
    #[must_use]
    pub fn windows_device_path(letter: char) -> String {
        format!(r"\\.\{}:", letter.to_ascii_uppercase())
    }

    /// Aligns a length up to the device block size.
    ///
    /// Raw devices reject unaligned transfers, so front ends use this when
    /// sizing buffers.
    #[must_use]
    pub const fn align_up(len: usize) -> usize {
        len.div_ceil(BLK_SIZE) * BLK_SIZE
    }
}

impl BlockDevice for RawVolume {
    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        self.inner.read_block(block, buf)
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        self.inner.write_block(block, buf)
    }

    fn is_writable(&self) -> bool {
        self.inner.is_writable()
    }

    fn flush(&self) -> core::result::Result<(), IoError> {
        self.inner.flush()
    }
}

/// Rejects a buffer that a raw device would refuse.
///
/// # Errors
/// Returns [`IoErrorKind::Other`] if `buf` is not block aligned in length.
pub fn require_aligned(buf: &[u8]) -> core::result::Result<(), IoError> {
    if buf.len() % BLK_SIZE == 0 {
        Ok(())
    } else {
        Err(IoError::new(IoErrorKind::Other, 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_device_paths_are_canonical() {
        assert_eq!(RawVolume::windows_device_path('d'), r"\\.\D:");
        assert_eq!(RawVolume::windows_device_path('C'), r"\\.\C:");
    }

    #[test]
    fn alignment_helper_rounds_up() {
        assert_eq!(RawVolume::align_up(0), 0);
        assert_eq!(RawVolume::align_up(1), BLK_SIZE);
        assert_eq!(RawVolume::align_up(BLK_SIZE), BLK_SIZE);
        assert_eq!(RawVolume::align_up(BLK_SIZE + 1), 2 * BLK_SIZE);
        assert!(require_aligned(&[0u8; BLK_SIZE]).is_ok());
        assert!(require_aligned(&[0u8; 3]).is_err());
    }
}
