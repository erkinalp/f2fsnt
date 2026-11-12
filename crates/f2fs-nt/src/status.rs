// SPDX-License-Identifier: GPL-2.0-only
//! `NTSTATUS` values.
//!
//! These are numbers, not Windows API calls, so they live outside the Windows-only module
//! that declares the kernel entry points: the platform-neutral half of the driver needs them
//! too, and a constant that only compiles on one host is a constant that is only *tested* on
//! one host.  The values are `mingw-w64`'s `ntstatus.h`, and the tests in `volume` pin the
//! ones the driver returns.

/// `NTSTATUS`: a 32-bit status code, signed by convention so that success and failure are
/// distinguishable by sign as well as by the severity bits.
pub type NTSTATUS = i32;

/// `STATUS_INSUFFICIENT_RESOURCES`.
pub const STATUS_INSUFFICIENT_RESOURCES: NTSTATUS = 0xC000_009Au32 as NTSTATUS;
/// `FILE_DEVICE_DISK_FILE_SYSTEM`, measured: **8**.  This is the type a filesystem's control device
/// must have, and the choice is not cosmetic.
///
/// ReactOS's `IoRegisterFileSystem` (`ntoskrnl/io/iomgr/volume.c`) picks a queue by
/// `DeviceObject->DeviceType` -- the disk list for this value, the network, CD-ROM and tape lists
/// for theirs -- and if none matches, `FsList` stays null and the device is **not registered at
/// all**.  `FILE_DEVICE_FILE_SYSTEM` is 9, one away, and reads like the obvious name for the job; a
/// driver that used it would register nothing, never be offered a volume, and look like a driver
/// whose mount path simply never runs.
pub const FILE_DEVICE_DISK_FILE_SYSTEM: u32 = 8;

/// `FILE_DEVICE_DISK`, measured from the DDK headers rather than assumed: an earlier round
/// deliberately left a `DEVICE_TYPE` unasserted because it could not be grounded, and this is the
/// same value once it could be.
pub const FILE_DEVICE_DISK: u32 = 0x7;

/// `STATUS_WRONG_VOLUME`: the volume under a device is not the one that was mounted.  `0xC0000012`,
/// checked against the header -- `0xC0000014` would have been a plausible and wrong guess.
pub const STATUS_WRONG_VOLUME: NTSTATUS = 0xC000_0012u32 as NTSTATUS;

/// `STATUS_INVALID_INFO_CLASS`: the answer for a query class this driver does not serve.
pub const STATUS_INVALID_INFO_CLASS: NTSTATUS = 0xC000_0003u32 as NTSTATUS;
/// `STATUS_NO_MORE_FILES`: the enumeration has ended.
pub const STATUS_NO_MORE_FILES: NTSTATUS = 0x8000_0006u32 as NTSTATUS;
/// `STATUS_NO_SUCH_FILE`: an **initial** directory query found nothing to return.
///
/// Distinct from [`STATUS_NO_MORE_FILES`], and the reference depends on the difference: ReactOS's fastfat
/// answers `STATUS_NO_SUCH_FILE` when the first query of an enumeration returns no entry and
/// `STATUS_NO_MORE_FILES` when a later one does (`dirctrl.c:797-815`).  Measured `0xC000_000F`.
pub const STATUS_NO_SUCH_FILE: NTSTATUS = 0xC000_000Fu32 as NTSTATUS;

/// `STATUS_BUFFER_OVERFLOW`.
///
/// A **warning**, severity `10`, which is why the status pass-through in `volume` must not
/// test for the error severity alone.
pub const STATUS_BUFFER_OVERFLOW: NTSTATUS = 0x8000_0005u32 as NTSTATUS;

/// `STATUS_PENDING`.
pub const STATUS_PENDING: NTSTATUS = 0x0000_0103;

/// `STATUS_TIMEOUT`: what a wait with a relative timeout returns when it expires.
///
/// The gate's wait uses it to turn a stuck holder into a diagnostic line instead of silence.
pub const STATUS_TIMEOUT: NTSTATUS = 0x0000_0102;

/// `STATUS_SUCCESS`.
pub const STATUS_SUCCESS: NTSTATUS = 0;
/// `STATUS_NOT_IMPLEMENTED`.
pub const STATUS_NOT_IMPLEMENTED: NTSTATUS = 0xC000_0002u32 as NTSTATUS;
/// `STATUS_UNRECOGNIZED_VOLUME`.
pub const STATUS_UNRECOGNIZED_VOLUME: NTSTATUS = 0xC000_014Fu32 as NTSTATUS;
/// `STATUS_FILE_CORRUPT_ERROR`.
pub const STATUS_FILE_CORRUPT_ERROR: NTSTATUS = 0xC000_0102u32 as NTSTATUS;

/// Verified against ReactOS `ntstatus.h`.  Dirty is *repairable*, corruption is not: this is the
/// status the mount path returns when `open_repairing` would succeed.
pub const STATUS_VOLUME_DIRTY: i32 = 0xC000_0806_u32 as i32;
/// `STATUS_IO_DEVICE_ERROR`.
pub const STATUS_IO_DEVICE_ERROR: NTSTATUS = 0xC000_0185u32 as NTSTATUS;
/// `STATUS_INVALID_PARAMETER`.
pub const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000Du32 as NTSTATUS;
/// `STATUS_OBJECT_NAME_INVALID`.
pub const STATUS_OBJECT_NAME_INVALID: NTSTATUS = 0xC000_0033u32 as NTSTATUS;
/// `STATUS_NAME_TOO_LONG`.
///
/// `0xC0000106`, not `0xC0000108`: checked against `mingw-w64`'s `ntstatus.h`, where the
/// neighbouring values are `STATUS_NOT_A_DIRECTORY` at `0xC0000103` and
/// `STATUS_DIRECTORY_NOT_EMPTY` at `0xC0000101`.  An early round had this wrong.
pub const STATUS_NAME_TOO_LONG: NTSTATUS = 0xC000_0106u32 as NTSTATUS;
/// `STATUS_INVALID_DEVICE_REQUEST`.
pub const STATUS_INVALID_DEVICE_REQUEST: NTSTATUS = 0xC000_0010u32 as NTSTATUS;
/// `STATUS_ACCESS_DENIED`.
pub const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022u32 as NTSTATUS;
/// `STATUS_OBJECT_NAME_NOT_FOUND`.
pub const STATUS_OBJECT_NAME_NOT_FOUND: NTSTATUS = 0xC000_0034u32 as NTSTATUS;
/// `STATUS_INVALID_SECURITY_DESCR`: the descriptor could not be parsed, or says something a POSIX mode
/// cannot represent.
pub const STATUS_INVALID_SECURITY_DESCR: NTSTATUS = 0xC000_0079u32 as NTSTATUS;
/// `STATUS_BUFFER_TOO_SMALL`: the buffer was smaller than the result, and the byte count says how big
/// it needed to be.
pub const STATUS_BUFFER_TOO_SMALL: NTSTATUS = 0xC000_0023u32 as NTSTATUS;
/// `STATUS_INVALID_USER_BUFFER`: a `METHOD_NEITHER` buffer could not be copied from or to the
/// caller.  It is what `MmCopyVirtualMemory`'s `STATUS_PARTIAL_COPY` means for an FSCTL: the
/// address was bad, not the request.
pub const STATUS_INVALID_USER_BUFFER: NTSTATUS = 0xC000_00A0u32 as NTSTATUS;
/// `STATUS_OBJECT_NAME_COLLISION`.
pub const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = 0xC000_0035u32 as NTSTATUS;
/// `STATUS_OBJECT_PATH_NOT_FOUND`.
pub const STATUS_OBJECT_PATH_NOT_FOUND: NTSTATUS = 0xC000_003Au32 as NTSTATUS;
/// `STATUS_DISK_CORRUPT_ERROR`.
pub const STATUS_DISK_CORRUPT_ERROR: NTSTATUS = 0xC000_0032u32 as NTSTATUS;
/// `STATUS_DISK_FULL`.
pub const STATUS_DISK_FULL: NTSTATUS = 0xC000_007Fu32 as NTSTATUS;
/// `STATUS_NOT_SUPPORTED`.
pub const STATUS_NOT_SUPPORTED: NTSTATUS = 0xC000_00BBu32 as NTSTATUS;
/// `STATUS_MEDIA_WRITE_PROTECTED`.
pub const STATUS_MEDIA_WRITE_PROTECTED: NTSTATUS = 0xC000_00A2u32 as NTSTATUS;
/// `STATUS_END_OF_FILE`.
pub const STATUS_END_OF_FILE: NTSTATUS = 0xC000_0011u32 as NTSTATUS;
/// `STATUS_DIRECTORY_NOT_EMPTY`.
pub const STATUS_DIRECTORY_NOT_EMPTY: NTSTATUS = 0xC000_0101u32 as NTSTATUS;
/// `STATUS_FILE_IS_A_DIRECTORY`.
pub const STATUS_FILE_IS_A_DIRECTORY: NTSTATUS = 0xC000_00BAu32 as NTSTATUS;
/// `STATUS_NOT_A_DIRECTORY`.
pub const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as NTSTATUS;
/// `STATUS_FILE_LOCK_CONFLICT`: another process holds a byte-range lock overlapping the request.
///
/// Checked against mingw-w64's `ntstatus.h:328` (`0xC0000054`), and it is what the reference returns
/// from a read or a write that a lock refuses (`fastfat/read.c:1104`, `write.c:1814`).  The lock
/// package returns the same status from `FsRtlProcessFileLock` when the range is already locked and
/// the caller asked not to wait.
pub const STATUS_FILE_LOCK_CONFLICT: NTSTATUS = 0xC000_0054u32 as NTSTATUS;

/// `STATUS_MORE_PROCESSING_REQUIRED`: a completion routine's answer that tells the I/O manager to stop
/// processing the IRP, leaving it to the driver that set the routine.
pub const STATUS_MORE_PROCESSING_REQUIRED: NTSTATUS = 0xC000_0016u32 as NTSTATUS;
