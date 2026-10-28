// SPDX-License-Identifier: GPL-2.0-only
//! The IRP-based device: how this driver reads and writes the volume's blocks.
//!
//! Everything above this layer is ordinary Rust and is tested on Linux -- the block-to-byte
//! arithmetic in [`crate::volume`] and the status mapping beside it.  This module is the part
//! that cannot be: it issues `IRP_MJ_READ`, `IRP_MJ_WRITE` and `IRP_MJ_FLUSH_BUFFERS` to the
//! disk device the volume lives on, and there is no Windows host in this environment to run
//! it.  It is **compile-verified only**, and `docs/verification.md` says so.
//!
//! Three things here are easy to get wrong and are stated rather than left implicit:
//!
//! * **A blocking wait is only legal at `PASSIVE_LEVEL`.**  Waiting at `DISPATCH_LEVEL` does
//!   not fail politely; it faults.  `KeGetCurrentIrql` is checked first and the request is
//!   refused above `PASSIVE_LEVEL`, which turns a crash into an error code.
//!
//! * **Who frees the IRP depends on the return value.**  If `IoCallDriver` returns
//!   `STATUS_PENDING`, the completing driver owns the IRP and frees it; if it returns anything
//!   else, *this* code owns it and must free it.  Freeing it twice, or not at all, is the
//!   classic driver bug and it is not visible in the types.
//!
//! * **A short transfer is a failure.**  The device reports how many bytes it moved, and a
//!   read that moved fewer than asked for leaves the caller's buffer partly stale.  The
//!   count is compared rather than trusted.
//!
//! The event is a `NotificationEvent` initialised fresh per request.  Its argument state does
//! not have to be cleared because it is never reused, which is also why either event type
//! would do here.

/// Prints every block request, for placing a stall.  One line per read is a lot of console for a
/// working volume, so it is a switch rather than an edit.
const TRACE_IO: bool = false;

use core::ffi::c_void;

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::error::IoError;

use crate::ffi;
use crate::status;
use crate::volume::{byte_offset, BLOCK_SIZE};

/// A block device backed by IRPs sent to another driver.
pub struct IrpBlockDevice {
    /// The device the volume lives on -- `Vpb->RealDevice`, not the volume device.
    target: *mut c_void,
    /// How many blocks the volume holds.
    blocks: u64,
    /// Whether the underlying device is writable.
    writable: bool,
}

// SAFETY: the device object outlives the volume, and the driver only issues requests from
// its own threads under the volume's locks.  Stating the invariant is what makes it
// reviewable.
unsafe impl Send for IrpBlockDevice {}

impl IrpBlockDevice {
    /// Builds a device over `target`, whose volume is `blocks` blocks long.
    #[must_use]
    pub fn new(target: *mut c_void, blocks: u64, writable: bool) -> Self {
        Self { target, blocks, writable }
    }

    /// Issues one request, waiting for it to finish.
    ///
    /// # Errors
    /// An [`IoError`] whose code is the failing `NTSTATUS`, so the layer above can pass it
    /// back to the I/O manager unchanged; or `STATUS_INVALID_DEVICE_REQUEST` when called
    /// above `PASSIVE_LEVEL`.
    fn issue(
        &self,
        major: u32,
        buffer: *mut c_void,
        length: usize,
        offset: Option<i64>,
    ) -> core::result::Result<(), IoError> {
        // SAFETY: `KeGetCurrentIrql` reads a per-processor value; it has no preconditions and
        // is callable at any IRQL.
        let irql = unsafe { ffi::current_irql() };
        if TRACE_IO {
            use core::fmt::Write;
            let mut line = crate::allocator::PanicBuffer::new();
            let _ = write!(line, "f2fs.sys: io off={:?} len={length}\n", offset);
            // SAFETY: NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
            unsafe { ffi::DbgPrint(line.as_c_str()) };
        }
        if irql != ffi::PASSIVE_LEVEL {
            // A wait above PASSIVE_LEVEL faults, so refuse instead.
            return Err(IoError::other(i64::from(
                status::STATUS_INVALID_DEVICE_REQUEST as u32,
            )));
        }

        // SAFETY: both are plain structures the kernel fills in; zero is a valid starting
        // state for each, and the event is initialised before use.
        let mut event: ffi::KEvent = unsafe { core::mem::zeroed() };
        let mut iosb: ffi::IoStatusBlock = unsafe { core::mem::zeroed() };
        let mut starting = ffi::LargeInteger { QuadPart: offset.unwrap_or(0) };
        let starting_ptr = if offset.is_some() {
            &mut starting as *mut ffi::LargeInteger
        } else {
            core::ptr::null_mut()
        };
        // SAFETY: the event is ours and outlives the request.
        unsafe { ffi::KeInitializeEvent(&mut event, ffi::NOTIFICATION_EVENT, false) };

        // SAFETY: all the pointers point at live locals or the caller's buffer, which the
        // caller guarantees is `length` bytes and, for a read or write, block-aligned.
        // A length the I/O manager cannot express is refused, not truncated: casting would ask
        // for the low 32 bits of a larger transfer and be told it succeeded.
        let length = crate::volume::request_length(length)?;
        let irp = unsafe {
            ffi::IoBuildSynchronousFsdRequest(
                major,
                self.target,
                buffer,
                length,
                starting_ptr,
                &mut event,
                &mut iosb,
            )
        };
        if irp.is_null() {
            return Err(IoError::other(i64::from(
                status::STATUS_INSUFFICIENT_RESOURCES as u32,
            )));
        }

        // SAFETY: the IRP was just built by the call above and is valid.
        let status = unsafe { ffi::IoCallDriver(self.target, irp) };
        if status == ffi::STATUS_PENDING {
            // The completing driver owns the IRP from here and frees it, so this must not.
            // SAFETY: the event is live and this is the only waiter.
            unsafe {
                ffi::KeWaitForSingleObject(
                    (&raw mut event).cast::<c_void>(),
                    ffi::EXECUTIVE,
                    ffi::KERNEL_MODE,
                    false,
                    core::ptr::null(),
                );
            }
        } else {
            // Nobody else will free it: the request completed, or never started.
            // SAFETY: the IRP is still ours because the call did not return `STATUS_PENDING`.
            unsafe { ffi::IoFreeIrp(irp) };
        }

        // SAFETY: the status block was filled by the completing driver before the event was
        // signalled, and the wait above established that ordering.
        if iosb.Status != status::STATUS_SUCCESS {
            return Err(IoError::other(i64::from(iosb.Status as u32)));
        }
        if length != 0 && iosb.Information != length as usize {
            // A short transfer leaves the caller's buffer partly stale; say so rather than
            // return data the device did not write.
            return Err(IoError::other(i64::from(
                status::STATUS_IO_DEVICE_ERROR as u32,
            )));
        }
        Ok(())
    }

    /// The byte offset of `block`, or an error if the volume is not that large.
    fn offset_of(&self, block: u64) -> core::result::Result<i64, IoError> {
        if block >= self.blocks {
            return Err(IoError::other(i64::from(
                status::STATUS_INVALID_PARAMETER as u32,
            )));
        }
        byte_offset(block)
            .ok_or_else(|| IoError::other(i64::from(status::STATUS_INVALID_PARAMETER as u32)))
    }
}

/// How many block operations have been sampled: enough to cover the first writes of a copy and the reads that
/// follow them, few enough to leave the serial log readable.
static WRITE_SAMPLES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static READ_SAMPLES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// **Separate budgets, and large enough to reach the payload.**  Sixteen was measured to be too few: the first
/// sixteen writes were all metadata (dentries, SIT, NAT), so the data block the question is about never appeared.
/// Two hundred covers a small copy's metadata and its file data, which is what a write/read pair has to be found in.
///
/// **Separate budgets, deliberately.**  One shared counter was measured to be useless: mounting reads a dozen
/// blocks before the first write arrives, so every sample went to a read and the writes -- the half the question is
/// about -- were never logged.
fn claims_write_sample() -> bool {
    WRITE_SAMPLES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200
}

fn claims_read_sample() -> bool {
    READ_SAMPLES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200
}

/// Logs a block operation's address and its first two bytes.
///
/// This is the instrument the whole search has been missing: the core's writes and reads are both correct on every
/// device the tests provide, so the question is whether the address the writer asks for is the address the device
/// serves.  A write/read pair logged with the same block number and the same leading bytes means the device layer
/// is faithful; different addresses for the same content mean the mapping is not.
fn sample(kind: &str, block: u64, buf: &[u8]) {
    let a = buf.first().copied().unwrap_or(0);
    let b = buf.get(1).copied().unwrap_or(0);
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = core::fmt::Write::write_fmt(
        &mut line,
        format_args!("f2fs.sys: block {} n={} first={:02x}{:02x}\n", kind, block, a, b),
    );
    // SAFETY: NUL-terminated by `as_c_str`.
    unsafe { crate::ffi::DbgPrint(line.as_c_str()) };
}

impl BlockDevice for IrpBlockDevice {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
        if buf.len() as u64 != BLOCK_SIZE {
            return Err(IoError::other(i64::from(
                status::STATUS_INVALID_PARAMETER as u32,
            )));
        }
        let offset = self.offset_of(block)?;
        let result = self.issue(ffi::IRP_MJ_READ, buf.as_mut_ptr().cast::<c_void>(), buf.len(), Some(offset));
        if claims_read_sample() && result.is_ok() {
            sample("read", block, buf);
        }
        result
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
        if !self.writable {
            return Err(IoError::other(i64::from(
                status::STATUS_MEDIA_WRITE_PROTECTED as u32,
            )));
        }
        if buf.len() as u64 != BLOCK_SIZE {
            return Err(IoError::other(i64::from(
                status::STATUS_INVALID_PARAMETER as u32,
            )));
        }
        let offset = self.offset_of(block)?;
        if claims_write_sample() {
            sample("write", block, buf);
        }
        self.issue(ffi::IRP_MJ_WRITE, buf.as_ptr().cast_mut().cast::<c_void>(), buf.len(), Some(offset))
    }

    fn is_writable(&self) -> bool {
        self.writable
    }

    fn flush(&self) -> core::result::Result<(), IoError> {
        self.issue(ffi::IRP_MJ_FLUSH_BUFFERS, core::ptr::null_mut(), 0, None)
    }
}
