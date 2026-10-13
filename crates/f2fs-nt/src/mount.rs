// SPDX-License-Identifier: GPL-2.0-only
//! Claiming a volume.
//!
//! ReactOS and Windows offer **every** volume to **every** registered
//! filesystem, so `IRP_MN_MOUNT_VOLUME` must produce a verdict for arbitrary
//! bytes — a foreign filesystem, a zeroed disk, a volume smaller than one block,
//! a damaged F2FS volume — without panicking and without claiming something it
//! cannot serve.
//!
//! That decision is not reimplemented here: it is
//! [`f2fs_core::vfs::probe_volume`], which is exercised on Linux against real
//! `mkfs.f2fs`, `sload.f2fs` and formatted images.  This module only maps its
//! verdict onto NT status codes.

use core::ffi::c_void;

use f2fs_core::vfs::ProbeOutcome;
use f2fs_core::BlockDevice;

use crate::ffi::{self, NTSTATUS};

/// The NT status for a probe verdict.
///
/// The distinction that matters: refusing a volume is
/// `STATUS_UNRECOGNIZED_VOLUME` so the I/O manager tries the next filesystem,
/// while a *damaged* F2FS volume is `STATUS_FILE_CORRUPT_ERROR` and a failing
/// device is `STATUS_IO_DEVICE_ERROR` — reporting either as "unrecognised" would
/// hide a real fault behind a format mismatch.
#[must_use]
pub fn status_for(outcome: ProbeOutcome) -> NTSTATUS {
    match outcome {
        ProbeOutcome::Mountable { .. } => ffi::STATUS_SUCCESS,
        ProbeOutcome::NotF2fs | ProbeOutcome::UnsupportedFeature(_) => {
            ffi::STATUS_UNRECOGNIZED_VOLUME
        }
        ProbeOutcome::Damaged(_) => ffi::STATUS_FILE_CORRUPT_ERROR,
        ProbeOutcome::DeviceFailed => ffi::STATUS_IO_DEVICE_ERROR,
        // `ProbeOutcome` is `#[non_exhaustive]`, so a newer core may add a
        // verdict.  Declining is the safe default: it makes the volume available
        // to the next filesystem rather than claiming one this driver may not be
        // able to serve.
        _ => ffi::STATUS_UNRECOGNIZED_VOLUME,
    }
}

/// Decides whether to claim a volume presented on `dev`.
#[must_use]
pub fn probe(dev: &dyn BlockDevice) -> NTSTATUS {
    status_for(f2fs_core::vfs::probe_volume(dev))
}

/// A volume device the driver has claimed.
///
/// Held as a raw device object because the IRP-based [`BlockDevice`] that turns
/// `IRP_MJ_READ` into block reads is **not implemented yet** — that is the next
/// piece of work in `docs/verification.md`, and it is why this struct does not
/// yet implement `BlockDevice`: returning fabricated block counts from a stub
/// would let `probe()` claim a volume it cannot actually read.
#[derive(Debug)]
pub struct VolumeDevice {
    /// The `DEVICE_OBJECT` created for this volume.
    pub device_object: *mut c_void,
    /// The real device the volume lives on (`Vpb->RealDevice`).
    pub real_device: *mut c_void,
}

// SAFETY: the device object is owned by the driver for the lifetime of the
// volume and is only dereferenced on the driver's own threads under the volume's
// locks.  The raw pointer is not `Send` by default, and stating the invariant is
// what makes the claim reviewable.
unsafe impl Send for VolumeDevice {}
