// SPDX-License-Identifier: GPL-2.0-only
//! The block-device seam.
//!
//! Everything below this trait is host independent, which is what lets the same
//! core drive a POSIX image file, a raw Windows volume (`\\.\X:`), a ReactOS/NT
//! device object, or an in-memory test buffer.
//!
//! Devices take `&self` rather than `&mut self` so a mounted volume can be
//! shared by concurrent readers.  Devices that mutate therefore own their
//! interior mutability (`RefCell` here, a Windows `FILE` handle in the front
//! ends); they never require `unsafe`.

use alloc::vec::Vec;
use core::cell::RefCell;

use crate::error::{Error, IoError, IoErrorKind, Result};
use crate::layout::BLK_SIZE;

/// A random-access device addressed in [`BLK_SIZE`] byte blocks.
///
/// # Contract
///
/// * `read_block` fills the whole block or fails; a short read is reported as
///   [`IoErrorKind::UnexpectedEof`].
/// * `write_block` persists the whole block or fails.
/// * Device reads and writes are not reordered with respect to each other.
pub trait BlockDevice {
    /// Number of addressable blocks.  Reads at or beyond this must fail with
    /// [`IoErrorKind::OutOfRange`].
    fn block_count(&self) -> u64;

    /// Reads exactly one block into `buf`.
    ///
    /// # Errors
    /// Returns an [`IoError`] if the block cannot be read.
    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError>;

    /// Writes exactly one block from `buf`.
    ///
    /// # Errors
    /// Read-only devices return [`IoErrorKind::PermissionDenied`].
    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        let _ = (block, buf);
        Err(IoError::new(IoErrorKind::PermissionDenied, 0))
    }

    /// Whether this device can accept writes.
    fn is_writable(&self) -> bool {
        false
    }

    /// Tells the device that a byte range holds no live data.
    ///
    /// A **hint**, like every discard: a device may ignore it, a host image may punch a hole, and
    /// nothing may depend on it for correctness.  The default is a no-op so an in-memory device
    /// needs no code.  The range is in bytes and need not be block aligned; callers pass whole
    /// segments, because a segment is the unit a flash device can erase.
    ///
    /// # Errors
    /// A device that cannot discard may report the failure; callers treat it as advisory.
    fn discard(&self, offset: u64, len: u64) -> core::result::Result<(), IoError> {
        let _ = (offset, len);
        Ok(())
    }

    /// Flushes any device-level write cache.
    ///
    /// # Errors
    /// Returns an [`IoError`] if the flush fails.
    fn flush(&self) -> core::result::Result<(), IoError> {
        Ok(())
    }

    /// Reads consecutive blocks starting at `block` into `buf`.
    ///
    /// # Errors
    /// Fails if `buf` is not block sized or the device errors.
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        if buf.len() % BLK_SIZE != 0 {
            return Err(IoError::new(IoErrorKind::Other, 0));
        }
        for (i, chunk) in buf.chunks_mut(BLK_SIZE).enumerate() {
            self.read_block(block + i as u64, chunk)?;
        }
        Ok(())
    }
}

/// Resolves `(block, len)` into a checked byte range of `total` bytes.
///
/// # Errors
/// Returns [`IoErrorKind::OutOfRange`] on overflow or if the range escapes.
fn checked_range(block: u64, len: usize, total: usize) -> core::result::Result<usize, IoError> {
    let off = usize::try_from(block)
        .ok()
        .and_then(|b| b.checked_mul(BLK_SIZE))
        .ok_or_else(|| IoError::new(IoErrorKind::OutOfRange, 0))?;
    if off.checked_add(len).is_none_or(|end| end > total) {
        return Err(IoError::new(IoErrorKind::OutOfRange, 0));
    }
    Ok(off)
}

/// A read-only device over a borrowed byte slice.
///
/// Used by tests and by tooling that already holds the image in memory.
#[derive(Debug)]
pub struct MemDevice<'a> {
    data: &'a [u8],
}

impl<'a> MemDevice<'a> {
    /// Wraps a byte slice as a read-only device.
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] if the length is not block aligned.
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.len() % BLK_SIZE != 0 {
            return Err(Error::unsupported("image length is not a multiple of 4096"));
        }
        Ok(Self { data })
    }
}

impl BlockDevice for MemDevice<'_> {
    fn block_count(&self) -> u64 {
        (self.data.len() / BLK_SIZE) as u64
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        let off = checked_range(block, BLK_SIZE, self.data.len())?;
        buf[..BLK_SIZE].copy_from_slice(&self.data[off..off + BLK_SIZE]);
        Ok(())
    }
}

/// A read-write device owning an in-memory image.
///
/// Mutation goes through a [`RefCell`], so `write_block` needs only `&self`
/// exactly like a real file handle.
#[derive(Debug)]
pub struct VecDevice {
    data: RefCell<Vec<u8>>,
}

impl VecDevice {
    /// Wraps an owned image buffer.
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] if the length is not block aligned.
    pub fn new(data: Vec<u8>) -> Result<Self> {
        if data.len() % BLK_SIZE != 0 {
            return Err(Error::unsupported("image length is not a multiple of 4096"));
        }
        Ok(Self { data: RefCell::new(data) })
    }

    /// Allocates a zeroed image of `blocks` blocks.
    #[must_use]
    pub fn zeroed(blocks: u64) -> Self {
        let len = usize::try_from(blocks).unwrap_or(0).saturating_mul(BLK_SIZE);
        Self { data: RefCell::new(alloc::vec![0u8; len]) }
    }

    /// Borrows the underlying image.
    #[must_use]
    pub fn with_data<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(&self.data.borrow())
    }

    /// Consumes the device, returning the image.
    #[must_use]
    pub fn into_inner(self) -> Vec<u8> {
        self.data.into_inner()
    }
}

impl BlockDevice for VecDevice {
    fn block_count(&self) -> u64 {
        (self.data.borrow().len() / BLK_SIZE) as u64
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        let d = self.data.borrow();
        let off = checked_range(block, BLK_SIZE, d.len())?;
        buf[..BLK_SIZE].copy_from_slice(&d[off..off + BLK_SIZE]);
        Ok(())
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        let mut d = self.data.borrow_mut();
        let total = d.len();
        let off = checked_range(block, BLK_SIZE, total)?;
        d[off..off + BLK_SIZE].copy_from_slice(&buf[..BLK_SIZE]);
        Ok(())
    }

    fn is_writable(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_device_reads_blocks_and_refuses_out_of_range() {
        let mut data = alloc::vec![0u8; 8192];
        data[0] = 0xAA;
        data[4096] = 0xBB;
        let dev = MemDevice::new(&data).unwrap();
        assert_eq!(dev.block_count(), 2);
        let mut b = [0u8; BLK_SIZE];
        dev.read_block(0, &mut b).unwrap();
        assert_eq!(b[0], 0xAA);
        dev.read_block(1, &mut b).unwrap();
        assert_eq!(b[0], 0xBB);
        assert_eq!(
            dev.read_block(2, &mut b).unwrap_err().kind,
            IoErrorKind::OutOfRange
        );
        assert!(!dev.is_writable());
        assert_eq!(
            dev.write_block(0, &b).unwrap_err().kind,
            IoErrorKind::PermissionDenied
        );
    }

    #[test]
    fn vec_device_round_trips_writes() {
        let dev = VecDevice::zeroed(4);
        let mut b = [0u8; BLK_SIZE];
        b[7] = 0x5A;
        dev.write_block(3, &b).unwrap();
        let mut out = [0u8; BLK_SIZE];
        dev.read_block(3, &mut out).unwrap();
        assert_eq!(out[7], 0x5A);
        assert!(dev.is_writable());
        assert_eq!(dev.into_inner()[3 * BLK_SIZE + 7], 0x5A);
    }

    #[test]
    fn unaligned_lengths_are_rejected() {
        assert!(MemDevice::new(&[0u8; 4097]).is_err());
        assert!(VecDevice::new(alloc::vec![0u8; 4097]).is_err());
    }

    #[test]
    fn read_blocks_walks_consecutive_blocks() {
        let mut data = alloc::vec![0u8; 3 * BLK_SIZE];
        data[0] = 1;
        data[BLK_SIZE] = 2;
        data[2 * BLK_SIZE] = 3;
        let dev = MemDevice::new(&data).unwrap();
        let mut buf = alloc::vec![0u8; 3 * BLK_SIZE];
        dev.read_blocks(0, &mut buf).unwrap();
        assert_eq!((buf[0], buf[BLK_SIZE], buf[2 * BLK_SIZE]), (1, 2, 3));
    }
}
