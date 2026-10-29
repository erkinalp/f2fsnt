// SPDX-License-Identifier: GPL-2.0-only
//! The platform-neutral half of a volume device, and the status mapping.
//!
//! A filesystem driver never owns the whole device: it is handed a *region* of one -- a
//! partition, or a file, starting at some block and some number of blocks long.  Translating
//! a block number inside the volume into the block number the underlying device understands,
//! and refusing to translate one that falls outside, is ordinary Rust that compiles and can
//! be tested on any host.  Only issuing the I/O is Windows-specific, and that is the part
//! this crate cannot verify.
//!
//! The window exists because the alternative is a real defect rather than a hypothetical one:
//! a volume whose metadata claims more blocks than its partition holds would otherwise be
//! asked for a block outside its own region, and the driver would read whatever follows it on
//! the disk.  The bound is checked here, before the device is ever called.

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::error::{Error, IoError};

use crate::status as ffi;

/// The volume's own view of a region of a device.
pub struct VolumeWindow<'a> {
    inner: &'a dyn BlockDevice,
    start_block: u64,
    blocks: u64,
}

impl<'a> VolumeWindow<'a> {
    /// Builds a window onto `blocks` blocks of `inner`, starting at `start_block`.
    #[must_use]
    pub fn new(inner: &'a dyn BlockDevice, start_block: u64, blocks: u64) -> Self {
        Self { inner, start_block, blocks }
    }

    /// The first block of the underlying device.
    #[must_use]
    pub fn start_block(&self) -> u64 {
        self.start_block
    }

    /// Refuses a block that is not inside the window.
    ///
    /// The status is carried as the `IoError`'s backend code, which is what that field is
    /// documented for, so the driver's next layer can pass it straight back to the I/O
    /// manager instead of inventing one.
    ///
    /// # Errors
    /// [`IoError`] carrying `STATUS_INVALID_PARAMETER` when `block` is outside the window.
    pub fn check(&self, block: u64) -> core::result::Result<(), IoError> {
        if block >= self.blocks {
            return Err(IoError::other(i64::from(ffi::STATUS_INVALID_PARAMETER as u32)));
        }
        Ok(())
    }
}

impl BlockDevice for VolumeWindow<'_> {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        self.check(block)?;
        self.inner.read_block(self.start_block + block, buf)
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        self.check(block)?;
        if !self.inner.is_writable() {
            // A read-only mount must not write.  The default implementation would refuse,
            // but this one overrides it, so it has to refuse on its own.
            return Err(IoError::other(i64::from(
                ffi::STATUS_MEDIA_WRITE_PROTECTED as u32,
            )));
        }
        self.inner.write_block(self.start_block + block, buf)
    }

    fn is_writable(&self) -> bool {
        self.inner.is_writable()
    }

    fn flush(&self) -> core::result::Result<(), IoError> {
        self.inner.flush()
    }
}

/// The `NTSTATUS` a core error becomes.
///
/// Two rules are worth stating, because both are places a driver silently gets it wrong:
/// an error that came from the *device* already carries its own status, so it is passed
/// through rather than flattened (an IRP's failure is not necessarily `IO_DEVICE_ERROR`);
/// and an unsupported *feature* means the volume is not ours to mount, which is
/// `STATUS_UNRECOGNIZED_VOLUME`, while an unsupported *operation* on a mounted volume is
/// `STATUS_NOT_IMPLEMENTED`.
#[must_use]
pub fn ntstatus_for(error: &Error) -> i32 {
    match error {
        Error::NotFound => ffi::STATUS_OBJECT_NAME_NOT_FOUND,
        Error::NameTooLong => ffi::STATUS_NAME_TOO_LONG,
        // A directory that still holds names.  `RemoveDirectoryW` expects exactly this status, and it is
        // what lets an installer tell "empty it first" from "this volume cannot remove directories".
        Error::NotEmpty => ffi::STATUS_DIRECTORY_NOT_EMPTY,
        Error::NoSpace => ffi::STATUS_DISK_FULL,
        Error::ReadOnly => ffi::STATUS_MEDIA_WRITE_PROTECTED,
        Error::OutOfRange => ffi::STATUS_INVALID_PARAMETER,
        Error::Corrupt(_) => ffi::STATUS_FILE_CORRUPT_ERROR,
        // Dirty is repairable; corruption is not.  Falling through to STATUS_NOT_SUPPORTED hid
        // that the repair path would have worked.
        Error::NeedsRepair { .. } => ffi::STATUS_VOLUME_DIRTY,
        Error::BadSuperblock { .. } | Error::UnsupportedFeature { .. } => {
            ffi::STATUS_UNRECOGNIZED_VOLUME
        }
        Error::Unsupported { .. } => ffi::STATUS_NOT_IMPLEMENTED,
        Error::Io(io) => {
            // An NTSTATUS is recognised by its severity in bits 30 and 31: `00` success, `01`
            // informational, `10` **warning**, `11` error.  Testing for `11` alone -- which
            // this did at first -- silently rewrites every *warning* status as
            // `IO_DEVICE_ERROR`, and `STATUS_BUFFER_OVERFLOW` is a warning.  Anything that is
            // not success or informational is a status worth passing through.
            let code = io.code as u32;
            if code >> 30 >= 0b10 {
                io.code as i32
            } else {
                ffi::STATUS_IO_DEVICE_ERROR
            }
        }
        // Anything the core adds later: declining is safe, and never a wrong answer.
        _ => ffi::STATUS_NOT_SUPPORTED,
    }
}

/// The byte offset of a block inside a volume, as the I/O manager wants it.
///
/// Every request to the underlying device is addressed in **bytes**, not blocks, so this is
/// where a block number becomes one -- and where an overflow has to be refused rather than
/// allowed to wrap.  A wrapped offset is negative, which the device layer reads as a request
/// before the start of the disk: the wrong data, silently, or a corrupted volume on a write.
/// `None` means the volume claims more addressable space than an `LARGE_INTEGER` can hold,
/// which is a corrupt superblock rather than a large disk -- a 4 KiB block volume would have
/// to claim more than 8 EiB.
#[must_use]
pub fn byte_offset(block: u64) -> Option<i64> {
    block
        .checked_mul(crate::volume::BLOCK_SIZE)?
        .try_into()
        .ok()
}

/// The size of a block, and the unit every `BlockDevice` is addressed in.
pub const BLOCK_SIZE: u64 = 4096;

/// The length of a request, as the I/O manager takes it.
///
/// `IoBuildSynchronousFsdRequest` takes a `ULONG`, so a transfer larger than 4 GiB cannot be
/// expressed in one request -- and casting the length to it truncates silently, turning a large
/// request into a small one that reports success.  A caller that gets that wrong writes part of
/// a block range and believes it wrote all of it.  Every caller today passes one block, which is
/// why this is a guard rather than a fix to a live bug: it is here so that a caller who does not
/// is refused rather than misled.
///
/// # Errors
/// [`IoError`] carrying `STATUS_INVALID_PARAMETER`.
pub fn request_length(len: usize) -> core::result::Result<u32, IoError> {
    u32::try_from(len)
        .map_err(|_| IoError::other(i64::from(ffi::STATUS_INVALID_PARAMETER as u32)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2fs_core::blockdev::VecDevice;

    /// A window translates block numbers, and refuses one that is not inside it -- without
    /// asking the device, which is the point.
    #[test]
    fn a_window_translates_blocks_and_refuses_to_leave_itself() {
        let dev = VecDevice::zeroed(64);
        dev.write_block(10, &[0xAA; 4096]).unwrap();
        dev.write_block(11, &[0xBB; 4096]).unwrap();
        let window = VolumeWindow::new(&dev, 10, 2);
        assert_eq!(window.block_count(), 2, "the window's length, not the device's");
        assert_eq!(window.start_block(), 10);

        let mut buf = [0u8; 4096];
        window.read_block(0, &mut buf).unwrap();
        assert_eq!(buf[0], 0xAA, "block 0 of the window is block 10 of the device");
        window.read_block(1, &mut buf).unwrap();
        assert_eq!(buf[0], 0xBB);

        // Past the end: refused, and the code is the one the driver should return.
        let err = window.read_block(2, &mut buf).unwrap_err();
        assert_eq!(err.code as u32, ffi::STATUS_INVALID_PARAMETER as u32);
        assert!(window.write_block(2, &[0u8; 4096]).is_err());

        // A write lands at the same translated block.
        window.write_block(1, &[0xCC; 4096]).unwrap();
        let mut raw = [0u8; 4096];
        dev.read_block(11, &mut raw).unwrap();
        assert_eq!(raw[0], 0xCC);
        // ...and the device's blocks outside the window are untouched.
        let mut outside = [0u8; 4096];
        dev.read_block(12, &mut outside).unwrap();
        assert_eq!(outside[0], 0, "nothing leaked past the window");
    }

    /// The status constants are the header's, and the mapping distinguishes a device error
    /// that already carries a status from one that does not.
    #[test]
    fn statuses_are_the_headers_and_a_devices_status_passes_through() {
        let pairs: [(i32, u32); 13] = [
            (ffi::STATUS_SUCCESS, 0x0000_0000),
            (ffi::STATUS_NAME_TOO_LONG, 0xC000_0106),
            (ffi::STATUS_NOT_A_DIRECTORY, 0xC000_0103),
            (ffi::STATUS_DIRECTORY_NOT_EMPTY, 0xC000_0101),
            (ffi::STATUS_OBJECT_NAME_NOT_FOUND, 0xC000_0034),
            (ffi::STATUS_OBJECT_NAME_COLLISION, 0xC000_0035),
            (ffi::STATUS_OBJECT_PATH_NOT_FOUND, 0xC000_003A),
            (ffi::STATUS_DISK_FULL, 0xC000_007F),
            (ffi::STATUS_FILE_CORRUPT_ERROR, 0xC000_0102),
            (ffi::STATUS_UNRECOGNIZED_VOLUME, 0xC000_014F),
            (ffi::STATUS_IO_DEVICE_ERROR, 0xC000_0185),
            (ffi::STATUS_MEDIA_WRITE_PROTECTED, 0xC000_00A2),
            (ffi::STATUS_FILE_LOCK_CONFLICT, 0xC000_0054),
        ];
        for (got, want) in pairs {
            assert_eq!(got as u32, want, "status {want:#010X}");
        }

        // A device failure that is already an NTSTATUS keeps it...
        let error = Error::Io(IoError::other(i64::from(0xC000_00CDu32)));
        assert_eq!(ntstatus_for(&error) as u32, 0xC000_00CD);
        // ...and one that is not becomes an I/O error rather than being invented as a status.
        let error = Error::Io(IoError::other(5));
        assert_eq!(ntstatus_for(&error) as u32, ffi::STATUS_IO_DEVICE_ERROR as u32);
        // A *warning* status is a status too: `STATUS_BUFFER_OVERFLOW` is `0x80000005`, whose
        // severity is `10`, and an error-only test would have flattened it.
        let error = Error::Io(IoError::other(i64::from(0x8000_0005u32)));
        assert_eq!(ntstatus_for(&error) as u32, 0x8000_0005);
        // ...and an informational one, `0x00000000`-severity, is not.
        let error = Error::Io(IoError::other(i64::from(0x4000_0000u32)));
        assert_eq!(ntstatus_for(&error) as u32, ffi::STATUS_IO_DEVICE_ERROR as u32);

        assert_eq!(
            ntstatus_for(&Error::NotFound) as u32,
            ffi::STATUS_OBJECT_NAME_NOT_FOUND as u32
        );
        assert_eq!(
            ntstatus_for(&Error::Unsupported { what: "level 2 indirect nodes" }) as u32,
            ffi::STATUS_NOT_IMPLEMENTED as u32
        );
        assert_eq!(
            ntstatus_for(&Error::NoSpace) as u32,
            ffi::STATUS_DISK_FULL as u32
        );
    }
    /// A block number becomes a byte offset, and one that would not fit is refused rather
    /// than wrapped into a negative offset.
    #[test]
    fn a_block_becomes_a_byte_offset_or_is_refused() {
        assert_eq!(byte_offset(0), Some(0));
        assert_eq!(byte_offset(1), Some(4096));
        assert_eq!(byte_offset(1024), Some(4_194_304));
        // The largest block an i64 can address: i64::MAX / 4096, rounded down.
        let last = (i64::MAX as u64) / BLOCK_SIZE;
        assert_eq!(byte_offset(last), Some((last * BLOCK_SIZE) as i64));
        // One block further overflows, and must not wrap into a negative offset.
        assert_eq!(byte_offset(last + 1), None);
        assert_eq!(byte_offset(u64::MAX), None);
    }

    /// A length the I/O manager cannot express is refused rather than truncated.
    #[test]
    fn a_length_above_four_gigabytes_is_refused() {
        assert_eq!(request_length(0), Ok(0));
        assert_eq!(request_length(4096), Ok(4096));
        assert_eq!(request_length(u32::MAX as usize), Ok(u32::MAX));
        // One byte more than a `ULONG` holds: truncating would ask for four bytes and be told
        // the transfer had succeeded.
        assert_eq!(
            request_length(u32::MAX as usize + 1).unwrap_err().code as u32,
            ffi::STATUS_INVALID_PARAMETER as u32
        );
        assert_eq!(
            request_length(u64::MAX as usize).unwrap_err().code as u32,
            ffi::STATUS_INVALID_PARAMETER as u32
        );
    }

}
