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
/// `BOOLEAN`, which is one byte and widens to a stack word as an argument.
pub type BOOLEAN = u8;
/// `KPROCESSOR_MODE`, a four-byte enum (`KernelMode` 0, `UserMode` 1).  `IRP.RequestorMode` holds
/// the same values in one byte.
pub type KPROCESSOR_MODE = u32;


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

/// An object's attributes, as `ZwOpenKey` wants them.
///
/// Layout is the documented one: `Length`, the root directory, the name, the attributes and an optional
/// security descriptor.  `ObjectAttributes` carries `OBJ_CASE_INSENSITIVE` for a registry path, which is how
/// every reference driver opens one -- the names are case-insensitive by contract, so a value read without
/// the flag is a value read by a different rule than the one the registry documents.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ObjectAttributes {
    /// Byte length of this structure, set by the caller.
    pub Length: ULONG,
    /// Unused for a registry path rooted at a fixed key.
    pub RootDirectory: PVOID,
    /// The path, as a counted UTF-16 string.
    pub ObjectName: *mut UnicodeString,
    /// `OBJ_CASE_INSENSITIVE`.
    pub Attributes: ULONG,
    /// Optional owner descriptor; not needed for a read.
    pub SecurityDescriptor: PVOID,
    /// Optional quality of service; not needed for a read, **but not optional in the structure**.
    ///
    /// Omitting it was a measured defect: without this field the structure is 20 bytes on i386 where the
    /// reference (`recon/mingw_winternl.h:141`) is 24, so `Length` disagreed with what the kernel validates and
    /// the registry read never returned a value -- a write-back volume silently stayed write-through.  The
    /// diagnostic driver the measurement round built was named `objattr24`, which is this size.
    pub SecurityQualityOfService: PVOID,
}

// The two sizes the kernel checks are the two this must have.  On i386 every member is four bytes and the
// reference is 24; on x64 the two pointers are eight and the padding after `Length` and `Attributes` makes it
// 48.  A `repr(C)` mismatch here is a silent ABI failure, so it is asserted at compile time rather than
// discovered on a guest.
const _: () = {
    let expected = if cfg!(target_pointer_width = "64") { 48 } else { 24 };
    assert!(core::mem::size_of::<ObjectAttributes>() == expected);
};

/// A `KEY_VALUE_PARTIAL_INFORMATION`'s header, followed by the value's bytes.
///
/// The value is in the buffer after this header, which is why the class is *partial*: the driver reads only
/// what it asked for rather than the full key.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KeyValuePartialInformation {
    /// The value's title index, which this driver does not use.
    pub TitleIndex: ULONG,
    /// `REG_DWORD` is 4, and that is the only type accepted.
    pub Type: ULONG,
    /// Byte length of the value in `Data`.
    pub DataLength: ULONG,
    /// The first byte of the value; the field is declared as one byte so the struct can be an
    /// over-aligned backend for a larger buffer.
    pub Data: [u8; 4],
}

unsafe extern "system" {
    /// Registers the driver with the I/O manager so it is offered volumes.
    /// Asks the I/O manager to deliver `IRP_MJ_SHUTDOWN` to this device.  Without the registration
    /// the handler exists but never runs, which is worse than not having one: the volume would look
    /// clean-down capable and silently never be marked clean.
    pub fn IoRegisterShutdownNotification(DeviceObject: PVOID) -> PVOID;
    /// Opens a registry key.  `DesiredAccess` is `KEY_READ`.
    pub fn ZwOpenKey(KeyHandle: *mut PVOID, DesiredAccess: ULONG, ObjectAttributes: *mut ObjectAttributes) -> NTSTATUS;
    /// Reads one value from a key, partially: the type, the length and the bytes.
    pub fn ZwQueryValueKey(
        KeyHandle: PVOID,
        ValueName: *const UnicodeString,
        ValueInformationClass: ULONG,
        ValueInformation: PVOID,
        Length: ULONG,
        ResultLength: *mut ULONG,
    ) -> NTSTATUS;
    /// Closes a handle opened by `ZwOpenKey`.
    pub fn ZwClose(Handle: PVOID) -> NTSTATUS;
    /// Maps an MDL's pages into system virtual address space.
    ///
    /// **This is the export ReactOS has.**  `MmGetSystemAddressForMdlSafe` is *not* in its `ntoskrnl.spec`
    /// (measured 2026-10-28: `:877-879` list `MmMapLockedPages`, `MmMapLockedPagesSpecifyCache` and
    /// `MmMapLockedPagesWithReservedMapping`), and a driver built with the Safe variant failed to load at all --
    /// `sc start f2fs` left `D:` unmounted and no `f2fs.sys:` line appeared.  So the documented
    /// `MmGetSystemAddressForMdl` shape is done here: the flags first, this call only when they say nothing is
    /// mapped yet.
    pub fn MmMapLockedPages(MemoryDescriptorList: PVOID, AccessMode: ULONG) -> PVOID;
    /// Releases a mapping made by [`MmMapLockedPages`].
    ///
    /// **Mapping without unmapping is a leak the memory manager asserts on.**  Every
    /// `MmMapLockedPages` takes a reference on each page of the MDL; a paging IRP carries a fresh MDL, so a
    /// driver that maps and never unmaps adds one reference per request.  Measured: while `smss.exe` was
    /// creating the paging file (thousands of paging writes) the guest hit
    /// `ASSERT(OldRefCount < 2500)` in `MiLockVirtualMemory` (`ntoskrnl/mm/ARM3/miarm.h:1730`) -- the
    /// page-lock counter of a page mapped that many times over.
    pub fn MmUnmapLockedPages(BaseAddress: PVOID, MemoryDescriptorList: PVOID);
    /// Unlocks the pages of an MDL.
    ///
    /// **The IRP's MDL is the driver's to release once it claims the IRP.**  The block layer's completion
    /// routine returns `STATUS_MORE_PROCESSING_REQUIRED` so it can free the IRP itself, and that stops the
    /// I/O manager **before** its own `MmUnlockPages` + `IoFreeMdl` step -- so without these calls every
    /// block request leaves its buffer's pages locked, one reference each.  Measured: the paging file's
    /// extension (thousands of block writes through the same pool page) drove a page's lock count past 2500
    /// and the guest asserted in `MiLockVirtualMemory` (`ntoskrnl/mm/ARM3/miarm.h:1730`).
    pub fn MmUnlockPages(MemoryDescriptorList: PVOID);
    /// Frees an MDL allocated by the I/O manager for an `IoBuild*FsdRequest`.
    pub fn IoFreeMdl(Mdl: PVOID);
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
    /// Builds an IRP for a lower driver **without** asking the I/O manager to complete it through a
    /// thread APC.  Paired with [`IoSetCompletionRoutineEx`], the completion routine signals an event the
    /// caller waits on, which is the only shape that works when the wait happens with kernel APCs deferred.
    ///
    /// Measured, and the reason this driver switched: a paging write from the memory manager's section
    /// flush issued `IoBuildSynchronousFsdRequest`'s disk read, `IoCallDriver` answered
    /// `STATUS_PENDING`, and the wait never returned -- the synchronous request's event is signalled from
    /// the I/O manager's completion APC, which is not delivered in that context.  The serial trace showed
    /// `io: built=3`, `io: called=259`, and no `io: waited`.
    pub fn IoBuildAsynchronousFsdRequest(
        MajorFunction: ULONG,
        DeviceObject: PVOID,
        Buffer: PVOID,
        Length: ULONG,
        StartingOffset: *mut LargeInteger,
        IoStatusBlock: *mut IoStatusBlock,
    ) -> PVOID;
    /// Sets a completion routine that runs at DISPATCH_LEVEL, inside `IoCompleteRequest`.
    ///
    /// Seven arguments, exported by ReactOS (`ntoskrnl.spec:485`) and declared by mingw
    /// (`ddk/wdm.h:12627`).  The routine must return `STATUS_MORE_PROCESSING_REQUIRED` so the I/O manager
    /// leaves the IRP to this driver, which frees it after the wait.
    pub fn IoSetCompletionRoutineEx(
        DeviceObject: PVOID,
        Irp: PVOID,
        CompletionRoutine: Option<unsafe extern "system" fn(PVOID, PVOID, PVOID) -> NTSTATUS>,
        Context: PVOID,
        InvokeOnSuccess: bool,
        InvokeOnError: bool,
        InvokeOnCancel: bool,
    ) -> NTSTATUS;
    pub fn IoCallDriver(DeviceObject: PVOID, Irp: PVOID) -> NTSTATUS;
    pub fn IoFreeIrp(Irp: PVOID);
    pub fn KeSetEvent(Event: PVOID, Increment: i32, Wait: bool) -> i32;
    pub fn KeInitializeEvent(Event: *mut KEvent, Type: ULONG, State: bool);
    /// Reads the current system time as 100-nanosecond ticks since 1601 into `SystemTime`.
    ///
    /// This is the clock a volume's timestamps come from.  Without it every inode this driver wrote claimed one
    /// fixed instant, which is not metadata -- and a write then overwrote a time a caller had set through
    /// `SetFileTime`.
    pub fn KeQuerySystemTime(SystemTime: *mut i64);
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

    /// Asks the kernel whether a security context may have the access it wants to an object.
    ///
    /// The ten arguments are measured twice over.  LiberNT's `ntoskrnl/ntoskrnl.spec:1481` and
    /// ReactOS master's `ntoskrnl/ntoskrnl.spec` (the same line, `@ stdcall SeAccessCheck(ptr ptr
    /// ptr long long ptr ptr long ptr ptr)`) both declare ten stack words, and both kernels'
    /// `sdk/include/xdk/sefuncs.h` spell the same ten parameters out: descriptor, subject context,
    /// whether that context is already locked, the desired and previously granted access, the
    /// privilege set, the generic mapping, the access mode, and the two out-parameters.  The
    /// compiler agrees: calling it from a probe against mingw-w64's `ddk/ntddk.h` produces the
    /// undefined symbol `__imp__SeAccessCheck@40` on i686 -- 10 words, stdcall -- and the
    /// undecorated `SeAccessCheck` on x86-64, which is what `scripts/make-ntoskrnl-def.py` turns
    /// into an import.
    ///
    /// `Privileges` is **optional and passed as null**, the way the two in-tree reference FSDs pass
    /// it (`drivers/filesystems/ntfs_new/create.c` and `btrfs/create.c`): the kernel only
    /// dereferences it in the zero-desired-access branch, and the caller here never asks for zero
    /// (an empty `SECURITY_INFORMATION` mask is not gated at all).  Passing a non-null out-pointer
    /// would make the caller responsible for `SeFreePrivileges`, which this driver does not need.
    pub fn SeAccessCheck(
        SecurityDescriptor: PVOID,
        SubjectSecurityContext: PVOID,
        SubjectContextLocked: BOOLEAN,
        DesiredAccess: ULONG,
        PreviouslyGrantedAccess: ULONG,
        Privileges: *mut PVOID,
        GenericMapping: PVOID,
        AccessMode: KPROCESSOR_MODE,
        GrantedAccess: *mut ULONG,
        AccessStatus: *mut NTSTATUS,
    ) -> BOOLEAN;
    /// Captures the calling thread's security context into the caller's
    /// `SECURITY_SUBJECT_CONTEXT`, which is the input `SeAccessCheck` needs for a request that was
    /// not a create (a create is handed one by the I/O manager).
    ///
    /// One argument, so `SeCaptureSubjectContext@4` on i386 -- measured the same way as
    /// `SeAccessCheck`, and exported by both kernels (`ntoskrnl.spec:1492` in LiberNT,
    /// `:1371` in ReactOS master).
    pub fn SeCaptureSubjectContext(SubjectSecurityContext: PVOID);
    /// Releases what [`SeCaptureSubjectContext`] captured.  Every capture is released: the context
    /// holds references to the thread's tokens.
    pub fn SeReleaseSubjectContext(SubjectSecurityContext: PVOID);
    /// The generic-rights mapping for file objects, which an access check needs to turn
    /// `GENERIC_READ` into the specific bits a DACL grants.
    ///
    /// Exported with no arguments (`IoGetFileObjectGenericMapping@0` on i386).
    pub fn IoGetFileObjectGenericMapping() -> PVOID;

    /// Allocates **and initialises** a `FILE_LOCK`, returning null when the pool is exhausted.
    ///
    /// A `FILE_LOCK` is the object the lock package keeps one per inode in the reference FSDs
    /// (`fastfat` embeds it in the FCB and calls `FsRtlInitializeFileLock` on it,
    /// `strucsup.c:1555`; this driver has no inode object that outlives a request, so it allocates
    /// one and keeps it in the inode's table entry instead).  Both callbacks are optional and this
    /// driver passes null for each: the default completion is `IoCompleteRequest`, and the default
    /// unlock is none.
    ///
    /// Exported by ReactOS (`ntoskrnl.spec:191`, `@ stdcall FsRtlAllocateFileLock(ptr ptr)`), so
    /// the i386 import is `FsRtlAllocateFileLock@8`.
    pub fn FsRtlAllocateFileLock(CompleteLockIrpRoutine: PVOID, UnlockRoutine: PVOID) -> PVOID;

    /// Performs one `IRP_MJ_LOCK_CONTROL` request: lock, unlock-single, unlock-all, unlock-by-key.
    ///
    /// **It completes the IRP itself** -- immediately for a grant, a conflict, an unlock or an
    /// invalid minor function, and later (with the IRP marked pending and queued) for a blocking lock
    /// that conflicts.  `FsRtlPrivateLock` calls `FsRtlCompleteLockIrpReal` on every non-pending
    /// path and `IoMarkIrpPending`/`IoCsqInsertIrpEx` on the pending one
    /// (`ntoskrnl/fsrtl/filelock.c:324-660`).  So the dispatcher must not complete this IRP a second
    /// time; `irp::completes_itself` is that decision, and it is tested.
    ///
    /// The return is the request's `NTSTATUS` (`filelock.c:1156`), not a boolean: `STATUS_SUCCESS`,
    /// `STATUS_FILE_LOCK_CONFLICT`, `STATUS_RANGE_NOT_LOCKED` or `STATUS_PENDING`.
    pub fn FsRtlProcessFileLock(FileLock: PVOID, Irp: PVOID, Context: PVOID) -> NTSTATUS;

    /// Whether a read over `[FileOffset, FileOffset + Length)` is allowed.
    ///
    /// **TRUE means the I/O is allowed**, which is the polarity every reference FSD uses:
    /// `btrfs/fastio.c:188,191` passes the result straight back as "not conflicting" and
    /// `btrfs/fsctl.c:3371` negates it.  A lock whose `Process` differs and which overlaps the range
    /// refuses the read.
    ///
    /// `Process` must be the same value the lock was recorded with.  The package records
    /// `IoGetRequestorProcess(Irp)` when the lock arrives (`filelock.c:1185`) and compares it here
    /// (`filelock.c:776`), so passing a different notion of "the process" would refuse the owner's
    /// own reads -- which is why the caller passes `IoGetRequestorProcess` rather than guessing.
    pub fn FsRtlFastCheckLockForRead(
        FileLock: PVOID,
        FileOffset: *const LargeInteger,
        Length: *const LargeInteger,
        Key: ULONG,
        FileObject: PVOID,
        Process: PVOID,
    ) -> BOOLEAN;

    /// Whether a write over the same range is allowed.  TRUE means allowed, as for the read side.
    pub fn FsRtlFastCheckLockForWrite(
        FileLock: PVOID,
        FileOffset: *const LargeInteger,
        Length: *const LargeInteger,
        Key: ULONG,
        FileObject: PVOID,
        Process: PVOID,
    ) -> BOOLEAN;

    /// Drops **one file object's** locks -- this process's ranges on this handle, not the inode's
    /// whole state.
    ///
    /// That is the call `cleanup` makes when a handle closes: locks belong to
    /// `(process, file object, range)`, so closing one of two handles on a file must take away exactly
    /// that handle's locks.  The reference does the same on every cleanup (`fastfat/cleanup.c:719`).
    /// Returns `STATUS_RANGE_NOT_LOCKED` when this object held none, which is not an error here.
    pub fn FsRtlFastUnlockAll(
        FileLock: PVOID,
        FileObject: PVOID,
        Process: PVOID,
        Context: PVOID,
    ) -> NTSTATUS;

    /// Releases the lock package's per-inode state, without freeing the `FILE_LOCK` itself.
    pub fn FsRtlUninitializeFileLock(FileLock: PVOID);

    /// Frees a `FILE_LOCK` allocated by [`FsRtlAllocateFileLock`].
    pub fn FsRtlFreeFileLock(FileLock: PVOID);

    /// Creates (or joins) the cache manager's shared cache map for a file object and gives the
    /// handle its private cache map.
    ///
    /// ReactOS 0.4.16 (`ntoskrnl/cc/fs.c:78` -> `cc/view.c:1286`) stores the sizes and callbacks in a
    /// `SharedCacheMap` published through `SectionObjectPointer->SharedCacheMap`, allocates a
    /// `PrivateCacheMap` per file object, and -- for the first handle -- creates the cache's own
    /// section over this driver's file object with `MmCreateSection(PAGE_READWRITE, SEC_RESERVE)`.
    ///
    /// **It returns `void` and raises on failure** (`ExRaiseStatus` in `cc/fs.c:99`), so the caller
    /// must hand it inputs that cannot fail: a non-null section pointer (this driver's per-inode
    /// block), sizes whose allocation is not zero (a zero-size section is refused with
    /// `STATUS_MAPPED_FILE_SIZE_ZERO`), and a live callback table.
    pub fn CcInitializeCacheMap(
        FileObject: PVOID,
        FileSizes: PVOID,
        PinAccess: bool,
        Callbacks: PVOID,
        LazyWriterContext: PVOID,
    );
    /// Drops this handle's private cache map; the last handle deletes the shared one.
    pub fn CcUninitializeCacheMap(FileObject: PVOID, TruncateSize: PVOID, UninitializeEvent: PVOID);
    /// Republishes a file's sizes into its shared cache map after a write or a truncation.
    pub fn CcSetFileSizes(FileObject: PVOID, FileSizes: PVOID);
    /// Copies `Length` bytes out of the cache into `Buffer`, paging them in if needed.
    pub fn CcCopyRead(
        FileObject: PVOID,
        FileOffset: *mut LargeInteger,
        Length: ULONG,
        Wait: bool,
        Buffer: PVOID,
        IoStatus: PVOID,
    ) -> u8;
    /// Copies `Length` bytes into the cache, marking them dirty.
    pub fn CcCopyWrite(
        FileObject: PVOID,
        FileOffset: *mut LargeInteger,
        Length: ULONG,
        Wait: bool,
        Buffer: PVOID,
    ) -> u8;
    /// Drops the cached pages of a range (or of the whole file when the offset is null).
    ///
    /// Used after a write that went to the volume **without** the cache manager's knowledge: the raw
    /// write path.  Without it a later cached read serves the previous contents, which is exactly what
    /// eleven rows measured when the fast path was first enabled.
    pub fn CcPurgeCacheSection(
        SectionObjectPointer: PVOID,
        FileOffset: *mut LargeInteger,
        Length: ULONG,
        Flags: ULONG,
    ) -> u8;

    /// Writes the dirty part of a range back to the file, through this driver's paging write path.
    pub fn CcFlushCache(
        SectionObjectPointer: PVOID,
        FileOffset: *mut LargeInteger,
        Length: ULONG,
        IoStatus: PVOID,
    ) -> u8;

    /// Takes an `ERESOURCE` exclusively; FALSE when `Wait` is FALSE and it would block.
    pub fn ExAcquireResourceExclusiveLite(Resource: PVOID, Wait: bool) -> u8;
    /// Takes an `ERESOURCE` shared; what the cache manager's lazy-write callback takes.
    pub fn ExAcquireResourceSharedLite(Resource: PVOID, Wait: bool) -> u8;
    /// Releases an `ERESOURCE` for a thread.
    ///
    /// **`ExReleaseResourceLite` is `FASTCALL` in ReactOS 0.4.16** (`ex/resource.c:1820-1826`), which
    /// an `extern "system"` declaration would call with the wrong stack layout; the kernel's own Lite
    /// wrapper is literally this call with `ExGetCurrentResourceThread()`, and
    /// `ExGetCurrentResourceThread()` is `(ULONG_PTR)PsGetCurrentThread()` (mingw `ddk/wdm.h:13610`).
    /// So this driver calls the stdcall function the wrapper calls, with the thread it computes.
    pub fn ExReleaseResourceForThreadLite(Resource: PVOID, ThreadId: usize);
    /// The current thread object, which is the value a resource records as its owner.
    pub fn KeGetCurrentThread() -> PVOID;
    /// Sets the top-level IRP marker; the cache manager's callbacks set `FSRTL_CACHE_TOP_LEVEL_IRP`.
    pub fn IoSetTopLevelIrp(Irp: PVOID) -> PVOID;
    /// Reads the top-level IRP marker.
    pub fn IoGetTopLevelIrp() -> PVOID;

    /// Initialises an `ERESOURCE` in the caller's storage.
    ///
    /// The inode block's `FSRTL_COMMON_FCB_HEADER.Resource` points at one: the memory manager's
    /// section path reads the header, and any `FsRtl` routine that acquires a file's main resource
    /// will acquire this.  Exported by ReactOS (`ntoskrnl.spec:98`).
    pub fn ExInitializeResourceLite(Resource: PVOID) -> NTSTATUS;
    /// Releases an `ERESOURCE` initialised by [`ExInitializeResourceLite`].
    pub fn ExDeleteResourceLite(Resource: PVOID) -> NTSTATUS;

    /// The process that issued an IRP: the thread's process, or the environment the request was
    /// issued under (`IoGetRequestorProcess`, exported at `ntoskrnl.spec:430`).
    ///
    /// This is the process identity the lock package records and compares, so it is the one an
    /// enforcement check must pass.
    pub fn IoGetRequestorProcess(Irp: PVOID) -> PVOID;

    /// The probe primitives the `METHOD_NEITHER` path uses, with the exception frame built in
    /// `seh-shim.c`: an inaccessible address raises, and the shim's handler turns that raise into a
    /// return value.  The driver itself never calls them -- the C object does -- but declaring them
    /// here is what puts them in the import library the object links against.
    pub fn ProbeForRead(Address: *const c_void, Length: usize, Alignment: u32);
    /// The write-side counterpart of [`ProbeForRead`].
    pub fn ProbeForWrite(Address: *mut c_void, Length: usize, Alignment: u32);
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

unsafe extern "system" {
    /// Allocates the opaque `NOTIFY_SYNC` a directory-watch list is serialized by.
    ///
    /// ReactOS's signature takes a **pointer to the slot** (`FsRtlNotifyInitializeSync(PNOTIFY_SYNC
    /// *)`) and allocates the structure itself (`ntoskrnl/fsrtl/notify.c:1596`), which is why the
    /// argument is `*mut PVOID` rather than `PVOID`.
    pub fn FsRtlNotifyInitializeSync(NotifySync: *mut PVOID);

    /// Frees a `NOTIFY_SYNC` from [`FsRtlNotifyInitializeSync`].
    pub fn FsRtlNotifyUninitializeSync(NotifySync: *mut PVOID);

    /// Queues `NotifyIrp` as a directory-change watch on `FullDirectoryName`.
    ///
    /// `FsContext` is the per-handle context `FsRtlNotifyCleanup` is later given; `NotifyList` is
    /// the per-volume list the watches are linked into.  `FullDirectoryName` is a **Unicode**
    /// string, and the package keeps the pointer rather than copying it, so the buffer must outlive
    /// the watch.
    pub fn FsRtlNotifyFullChangeDirectory(
        NotifySync: PVOID,
        NotifyList: *mut ListEntry,
        FsContext: PVOID,
        FullDirectoryName: *mut UnicodeString,
        WatchTree: BOOLEAN,
        IgnoreBuffer: BOOLEAN,
        CompletionFilter: ULONG,
        NotifyIrp: PVOID,
        TraverseCallback: PVOID,
        SubjectContext: PVOID,
    );

    /// Reports one change, completing watches whose filter matches.
    ///
    /// `FullTargetName` is the full Unicode path of the changed name, and `TargetNameOffset` is the
    /// byte offset of its **last component** (the convention `fatprocs.h:2169` records: the byte
    /// before that offset is the separating backslash).
    pub fn FsRtlNotifyFullReportChange(
        NotifySync: PVOID,
        NotifyList: *mut ListEntry,
        FullTargetName: *mut UnicodeString,
        TargetNameOffset: USHORT,
        StreamName: *mut UnicodeString,
        NormalizedParentName: *mut UnicodeString,
        FilterMatch: ULONG,
        Action: ULONG,
        TargetContext: PVOID,
    );

    /// Cancels the watches a file object owns, on cleanup.
    pub fn FsRtlNotifyCleanup(NotifySync: PVOID, NotifyList: *mut ListEntry, FsContext: PVOID);
}

/// `FSRTL_CACHE_TOP_LEVEL_IRP`: the `IoSetTopLevelIrp` marker fastfat sets while the cache manager is
/// the top level (`fastfat/resrcsup.c:479-486`), so a re-entered request is not mistaken for a
/// recursive one.
pub const FSRTL_CACHE_TOP_LEVEL_IRP: usize = 0x02;

/// `SynchronizationEvent`, measured: 1.  An auto-resetting event, which is a binary gate.
pub const SYNCHRONIZATION_EVENT: u32 = 1;

/// `IO_NO_INCREMENT`: the priority boost a filesystem passes for a request that has no thread
/// waiting on it, which is every query.
pub const IO_NO_INCREMENT: i8 = 0;

/// `PASSIVE_LEVEL`, where ordinary requests and all of this driver's own waits run.
pub const PASSIVE_LEVEL: u8 = 0;

/// `APC_LEVEL`.
///
/// **Paging I/O arrives here, not at `PASSIVE_LEVEL`.**  ReactOS's section page-in raises to
/// `APC_LEVEL` before it calls `IoPageRead` (`ntoskrnl/mm/section.c:1397`, measured as `entry major=3
/// irql=1` on the guest), and this driver's waits -- `KeWaitForSingleObject` on an event signalled by a
/// completion routine, pool allocation from non-paged pool -- are legal at this level.  Refusing them
/// made every mapped read fail its page-in.
pub const APC_LEVEL: u8 = 1;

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
    #[cfg(target_arch = "aarch64")]
    {
        // **ARM64 reads IRQL through x18, which holds the current PCR on Windows and on this tree.**
        // Measured against the target kernel's own headers rather than guessed: `sdk/include/ndk/arm64/`
        // `ketypes.h:1020` defines `ARM64_KPCR_CURRENT_IRQL 0x038`, and `ketypes.h:1086-1092` spells the
        // accessor exactly as `ldrb %w0, [x18, #0x38]`.  `x18` is the platform register, reserved by the
        // OS on ARM64, and this is the same register the kernel keeps the PCR in
        // (`KeArm64PcrRegister`, `ketypes.h:1053`).
        let value: u32;
        // SAFETY: as above -- x18 holds the current processor's PCR in kernel mode.
        unsafe {
            // No `readonly`: the header's version carries a full `"memory"` clobber, and `readonly`
            // would let the compiler move this read across the memory operations it orders.
            core::arch::asm!(
                "ldrb {0:w}, [x18, #0x38]",
                out(reg) value,
                options(nostack, preserves_flags)
            )
        };
        (value & 0xff) as u8
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    {
        compile_error!("the KPCR offset is architecture-specific")
    }
}
