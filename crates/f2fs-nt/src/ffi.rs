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
    /// Asks the I/O manager to deliver `IRP_MJ_SHUTDOWN` to this device.  Without the registration
    /// the handler exists but never runs, which is worse than not having one: the volume would look
    /// clean-down capable and silently never be marked clean.
    pub fn IoRegisterShutdownNotification(DeviceObject: PVOID) -> PVOID;
    pub fn IoRegisterFileSystem(DeviceObject: PVOID);
    /// Allocates from a pool.
    pub fn ExAllocatePoolWithTag(PoolType: POOL_TYPE, NumberOfBytes: usize, Tag: ULONG) -> PVOID;
    /// Frees a pool allocation.
    pub fn ExFreePoolWithTag(P: PVOID, Tag: ULONG);
    /// Writes to the kernel debugger.

    pub fn IoBuildSynchronousFsdRequest(
        MajorFunction: ULONG,
        DeviceObject: PVOID,
        Buffer: PVOID,
        Length: ULONG,
        StartingOffset: *mut LargeInteger,
        Event: *mut KEvent,
        IoStatusBlock: *mut IoStatusBlock,
    ) -> PVOID;
    pub fn IoCallDriver(DeviceObject: PVOID, Irp: PVOID) -> NTSTATUS;
    pub fn IoFreeIrp(Irp: PVOID);
    pub fn KeSetEvent(Event: PVOID, Increment: i32, Wait: bool) -> i32;
    pub fn KeInitializeEvent(Event: *mut KEvent, Type: ULONG, State: bool);
    pub fn KeWaitForSingleObject(
        Object: PVOID,
        WaitReason: ULONG,
        WaitMode: u8,
        Alertable: bool,
        Timeout: *const LargeInteger,
    ) -> NTSTATUS;
    pub fn IoCompleteRequest(Irp: PVOID, PriorityBoost: i8);
    /// The prototype is `wdm.h`'s, read rather than recalled: driver object, extension size,
    /// optional name, device type, characteristics, exclusivity, and where the new device goes.
    pub fn IoCreateDevice(
        DriverObject: PVOID,
        DeviceExtensionSize: ULONG,
        DeviceName: *mut UnicodeString,
        DeviceType: ULONG,
        DeviceCharacteristics: ULONG,
        Exclusive: bool,
        DeviceObject: *mut PVOID,
    ) -> NTSTATUS;
}

// The values are re-exported so the kernel-facing code keeps reading `ffi::STATUS_*`; they
// are *defined* in `status` because the platform-neutral code needs them too.
pub use crate::status::*;

/// `LARGE_INTEGER`, whose only field is the quadword; the union around it is a compiler
/// detail.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct LargeInteger {
    /// `QuadPart`.
    pub QuadPart: i64,
}

/// `IO_STATUS_BLOCK`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct IoStatusBlock {
    /// `Status`.
    pub Status: NTSTATUS,
    /// `Information`: the bytes transferred, for a read or write.
    pub Information: usize,
}

/// `LIST_ENTRY`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ListEntry {
    /// `Flink`.
    pub Flink: PVOID,
    /// `Blink`.
    pub Blink: PVOID,
}

/// `DISPATCHER_HEADER`, whose widest member is a `LONG`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DispatcherHeader {
    /// The type/size union, whose widest member is four bytes.
    pub Kind: u32,
    /// `SignalState`.
    pub SignalState: i32,
    /// `WaitListHead`.
    pub WaitListHead: ListEntry,
}

/// `KEVENT`.
///
/// Its size is **derived from its fields** rather than asserted: four bytes of union, a
/// `LONG`, and a two-pointer `LIST_ENTRY` -- 24 bytes on x64, which is what a `KEVENT`
/// occupies.  A `[u8; 24]` blob would have compiled just as happily with a wrong length, and
/// the kernel writes to this structure; fields let the compiler check the arithmetic.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KEvent {
    /// `Header`.
    pub Header: DispatcherHeader,
}

/// `Executive`: the wait reason for an ordinary driver wait.
pub const EXECUTIVE: u32 = 0;
/// `KernelMode`: the wait mode a driver waits in.
pub const KERNEL_MODE: u8 = 0;
/// `NotificationEvent`: what a driver's own event should be.
pub const NOTIFICATION_EVENT: u32 = 0;

/// `DO_BUFFERED_IO`, measured: the volume's requests are buffered, so a caller's buffer arrives in
/// `AssociatedIrp.SystemBuffer` and a filesystem needs no MDL work.
pub const DO_BUFFERED_IO: u32 = 4;

// The variadic exports, which are cdecl on i386 while `extern "system"` is stdcall there.
//
// `DbgPrint` is the only one this driver uses.  Declaring it in the `system` block above was
// harmless on x86-64 -- where `system` and `C` are the same convention -- and wrong on i386, where a
// variadic function cannot be stdcall at all.  The link is what surfaced it: this symbol has no
// `@N` in the i386 import list, because a cdecl symbol is not decorated.
unsafe extern "C" {
    pub fn DbgPrint(Format: *const u8, ...) -> ULONG;
}

/// `SynchronizationEvent`, measured: 1.  An auto-resetting event, which is a binary gate.
pub const SYNCHRONIZATION_EVENT: u32 = 1;

/// `IO_NO_INCREMENT`: the priority boost a filesystem passes for a request that has no thread
/// waiting on it, which is every query.
pub const IO_NO_INCREMENT: i8 = 0;

/// `PASSIVE_LEVEL`, the only IRQL at which this crate's blocking waits are legal.
pub const PASSIVE_LEVEL: u8 = 0;

/// `IRP_MJ_READ`.
pub const IRP_MJ_READ: ULONG = 0x03;
/// `IRP_MJ_WRITE`.
pub const IRP_MJ_WRITE: ULONG = 0x04;
/// `IRP_MJ_FLUSH_BUFFERS`.
pub const IRP_MJ_FLUSH_BUFFERS: ULONG = 0x09;
/// `STATUS_PENDING`.
pub const STATUS_PENDING: NTSTATUS = 0x0000_0103;

/// The current IRQL.
///
/// **Not an import.**  `KeGetCurrentIrql` is a `wdm.h` *macro* over the processor control region --
/// `fs:[0x24]` on x86, `gs:[0x24]` on x86-64 -- and Windows happens to also export a function of that
/// name while **ReactOS does not**.  Importing it made the i386 image unloadable against ReactOS with
/// `MiResolveImageReferences failed ... missing API 'KeGetCurrentIrql'`, which is a property of the
/// host, not of the driver, so the read is done here instead and the import disappears.
///
/// # Safety
/// Reads the current processor's KPCR, which exists in kernel mode at any IRQL.  Callable from user
/// mode it would fault, which is the same contract the exported function has.
#[must_use]
pub unsafe fn current_irql() -> u8 {
    #[cfg(target_arch = "x86")]
    {
        let value: u32;
        // SAFETY: see above -- the KPCR is mapped in kernel mode.
        unsafe { core::arch::asm!("mov {0:e}, dword ptr fs:[0x24]", out(reg) value, options(nostack, readonly, preserves_flags)) };
        (value & 0xff) as u8
    }
    #[cfg(target_arch = "x86_64")]
    {
        let value: u32;
        // SAFETY: as above.
        unsafe { core::arch::asm!("mov {0:e}, dword ptr gs:[0x24]", out(reg) value, options(nostack, readonly, preserves_flags)) };
        (value & 0xff) as u8
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        compile_error!("the KPCR offset is architecture-specific")
    }
}
