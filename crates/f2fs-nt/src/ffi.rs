// SPDX-License-Identifier: GPL-2.0-only
//! Raw NT kernel declarations.
//!
//! Hand-written rather than taken from a bindings crate, because a driver in
//! ReactOS's `"File System"` group may link nothing but `ntoskrnl.exe` and
//! `hal.dll`.  Only what this scaffold references is declared.
//!
//! The `DRIVER_OBJECT` field order below is the documented `ntddk.h` layout.  It
//! has **not** been verified against a header or a running kernel, and it is the
//! one thing here that a shape error would silently corrupt — see
//! `docs/verification.md`.

// Every declaration here is used by a later step; the ones not referenced yet are
// kept so the surface is reviewable in one place rather than appearing piecemeal.
#![allow(non_snake_case, non_camel_case_types, missing_docs, dead_code)]

use core::ffi::c_void;

/// `PVOID`.
pub type PVOID = *mut c_void;
/// `CSHORT`.
pub type CSHORT = i16;
/// `ULONG`.
pub type ULONG = u32;
/// `USHORT`.
pub type USHORT = u16;
/// `POOL_TYPE`.
pub type POOL_TYPE = u32;


/// `NonPagedPool`: safe to touch at any IRQL, which driver metadata must be.
pub const NON_PAGED_POOL: POOL_TYPE = 0;

/// `UNICODE_STRING`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UnicodeString {
    /// Length in bytes, excluding a terminator.
    pub Length: USHORT,
    /// Allocated size in bytes.
    pub MaximumLength: USHORT,
    /// UTF-16 buffer, not necessarily NUL-terminated.
    pub Buffer: *mut u16,
}

/// `DRIVER_OBJECT`, truncated after `MajorFunction`.
#[repr(C)]
pub struct DriverObject {
    pub Type: CSHORT,
    pub Size: CSHORT,
    pub DeviceObject: PVOID,
    pub Flags: ULONG,
    pub DriverStart: PVOID,
    pub DriverSize: ULONG,
    pub DriverSection: PVOID,
    pub DriverExtension: PVOID,
    pub DriverName: UnicodeString,
    pub HardwareDatabase: PVOID,
    pub FastIoDispatch: PVOID,
    pub DriverInit: PVOID,
    pub DriverStartIo: PVOID,
    pub DriverUnload: PVOID,
    pub MajorFunction: [Option<IrpHandler>; super::majors::DISPATCH_TABLE_LEN],
}

/// A `PDRIVER_DISPATCH`.
pub type IrpHandler = unsafe extern "system" fn(PVOID, PVOID) -> NTSTATUS;

unsafe extern "system" {
    /// Registers the driver with the I/O manager so it is offered volumes.
    pub fn IoRegisterFileSystem(DeviceObject: PVOID);
    /// Allocates from a pool.
    pub fn ExAllocatePoolWithTag(PoolType: POOL_TYPE, NumberOfBytes: usize, Tag: ULONG) -> PVOID;
    /// Frees a pool allocation.
    pub fn ExFreePoolWithTag(P: PVOID, Tag: ULONG);
    /// Writes to the kernel debugger.
    pub fn DbgPrint(Format: *const u8, ...) -> ULONG;
}

// The values are re-exported so the kernel-facing code keeps reading `ffi::STATUS_*`; they
// are *defined* in `status` because the platform-neutral code needs them too.
pub use crate::status::*;
