#include <ddk/ntddk.h>
/* `FILE_RENAME_INFORMATION` lives in ntifs.h, not ntddk.h. */
#include <ddk/ntifs.h>
#define EMIT(name, expr) const unsigned long long off_##name = (unsigned long long)(expr);
EMIT(iosl_size, sizeof(IO_STACK_LOCATION))
EMIT(iosl_first4_end, offsetof(IO_STACK_LOCATION, Control) + 1)
EMIT(iosl_params, offsetof(IO_STACK_LOCATION, Parameters))
EMIT(iosl_device, offsetof(IO_STACK_LOCATION, DeviceObject))
EMIT(iosl_file, offsetof(IO_STACK_LOCATION, FileObject))
EMIT(qf_length, offsetof(IO_STACK_LOCATION, Parameters.QueryFile.Length))
EMIT(qf_class, offsetof(IO_STACK_LOCATION, Parameters.QueryFile.FileInformationClass))
EMIT(qv_length, offsetof(IO_STACK_LOCATION, Parameters.QueryVolume.Length))
EMIT(qv_class, offsetof(IO_STACK_LOCATION, Parameters.QueryVolume.FsInformationClass))
EMIT(qd_length, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.Length))
EMIT(qd_name, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.FileName))
EMIT(qd_class, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.FileInformationClass))
EMIT(qd_index, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.FileIndex))
EMIT(dio_outlen, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.OutputBufferLength))
EMIT(dio_inlen, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.InputBufferLength))
EMIT(dio_code, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.IoControlCode))
EMIT(dio_type3, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.Type3InputBuffer))
EMIT(irp_size, sizeof(IRP))
EMIT(irp_flags, offsetof(IRP, Flags))
EMIT(irp_mdl, offsetof(IRP, MdlAddress))
/* The MDL, for the `MmGetSystemAddressForMdl` shape: ReactOS exports `MmMapLockedPages` but not
 * `MmGetSystemAddressForMdlSafe` (ntoskrnl.spec:877-879), so a driver has to do the macro's work itself and
 * needs the two fields and the two flags to do it. */
EMIT(mdl_flags, offsetof(MDL, MdlFlags))
EMIT(mdl_mapped_va, offsetof(MDL, MappedSystemVa))
EMIT(mdl_mapped_to_system_va, MDL_MAPPED_TO_SYSTEM_VA)
EMIT(mdl_source_is_nonpaged_pool, MDL_SOURCE_IS_NONPAGED_POOL)
EMIT(irp_usrbuf, offsetof(IRP, UserBuffer))
EMIT(irp_sysbuf, offsetof(IRP, AssociatedIrp.SystemBuffer))
EMIT(irp_iostatus, offsetof(IRP, IoStatus))
EMIT(irp_info, offsetof(IRP, IoStatus.Information))
EMIT(irp_stack, offsetof(IRP, Tail.Overlay.CurrentStackLocation))
EMIT(fo_fscontext, offsetof(FILE_OBJECT, FsContext))
EMIT(fo_filename, offsetof(FILE_OBJECT, FileName))
EMIT(fo_size, sizeof(FILE_OBJECT))
EMIT(do_deviceextension, offsetof(DEVICE_OBJECT, DeviceExtension))
EMIT(do_size, sizeof(DEVICE_OBJECT))
EMIT(create_security, offsetof(IO_STACK_LOCATION, Parameters.Create.SecurityContext))
EMIT(create_options, offsetof(IO_STACK_LOCATION, Parameters.Create.Options))
EMIT(create_share, offsetof(IO_STACK_LOCATION, Parameters.Create.ShareAccess))
EMIT(create_attrs, offsetof(IO_STACK_LOCATION, Parameters.Create.FileAttributes))
EMIT(us_length, offsetof(UNICODE_STRING, Length))
EMIT(us_maxlength, offsetof(UNICODE_STRING, MaximumLength))
EMIT(us_buffer, offsetof(UNICODE_STRING, Buffer))
EMIT(us_size, sizeof(UNICODE_STRING))
EMIT(mount_vpb, offsetof(IO_STACK_LOCATION, Parameters.MountVolume.Vpb))
EMIT(mount_device, offsetof(IO_STACK_LOCATION, Parameters.MountVolume.DeviceObject))
EMIT(fo_related, offsetof(FILE_OBJECT, RelatedFileObject))
EMIT(fo_flags, offsetof(FILE_OBJECT, Flags))
EMIT(fo_cbo, offsetof(FILE_OBJECT, CurrentByteOffset))
EMIT(fo_section, offsetof(FILE_OBJECT, SectionObjectPointer))
/* The FastIo dispatch table: a file system that supports memory-mapped sections must either publish an
 * FCB-shaped FsContext with a real ERESOURCE (FsRtlAcquireFileExclusiveCommon dereferences
 * FcbHeader->Resource at `fastio.c:1629`) or install the two section-synchronization fast-io entries so that
 * path is never taken.  This driver has no FCB, so it takes the second route and needs the table's size and
 * the two entries' offsets. */
EMIT(fastio_size, sizeof(FAST_IO_DISPATCH))
EMIT(fastio_sizeof, offsetof(FAST_IO_DISPATCH, SizeOfFastIoDispatch))
EMIT(fastio_acquire_section, offsetof(FAST_IO_DISPATCH, AcquireFileForNtCreateSection))
EMIT(fastio_release_section, offsetof(FAST_IO_DISPATCH, ReleaseFileForNtCreateSection))
/* The cache manager's fast-I/O entries.  Once a file object has a private cache map, ReactOS's
 * NtReadFile/NtWriteFile insist on these being non-null (io/iomgr/iofunc.c:2884 asserts
 * FastIoRead != NULL), so a driver that creates a cache map owes the I/O manager both. */
EMIT(fastio_read, offsetof(FAST_IO_DISPATCH, FastIoRead))
EMIT(fastio_write, offsetof(FAST_IO_DISPATCH, FastIoWrite))
/* The status block a fast-I/O routine fills in. */
EMIT(iosb_size, sizeof(IO_STATUS_BLOCK))
EMIT(iosb_status, offsetof(IO_STATUS_BLOCK, Status))
EMIT(iosb_information, offsetof(IO_STATUS_BLOCK, Information))
/* The FSRTL_COMMON_FCB_HEADER a file object's FsContext must point at when the memory manager reads a
 * section: `MmMakeSegmentResident` reads `((PFSRTL_COMMON_FCB_HEADER)FileObject->FsContext)->ValidDataLength`
 * to decide whether a page is readable or is a zero-filled hole (`ntoskrnl/mm/section.c:1802`).  A driver
 * whose FsContext is not this shape gives the memory manager a garbage VDL, and the guest page-faults in
 * with zeros without ever asking the filesystem for the bytes. */
EMIT(fcb_size, sizeof(FSRTL_COMMON_FCB_HEADER))
EMIT(fcb_nodetype, offsetof(FSRTL_COMMON_FCB_HEADER, NodeTypeCode))
EMIT(fcb_nodesize, offsetof(FSRTL_COMMON_FCB_HEADER, NodeByteSize))
EMIT(fcb_flags, offsetof(FSRTL_COMMON_FCB_HEADER, Flags))
EMIT(fcb_resource, offsetof(FSRTL_COMMON_FCB_HEADER, Resource))
EMIT(fcb_paging_resource, offsetof(FSRTL_COMMON_FCB_HEADER, PagingIoResource))
EMIT(fcb_allocation, offsetof(FSRTL_COMMON_FCB_HEADER, AllocationSize))
EMIT(fcb_filesize, offsetof(FSRTL_COMMON_FCB_HEADER, FileSize))
EMIT(fcb_vdl, offsetof(FSRTL_COMMON_FCB_HEADER, ValidDataLength))
EMIT(eresource_size, sizeof(ERESOURCE))
EMIT(fo_fscontext2, offsetof(FILE_OBJECT, FsContext2))
/* The cache manager's two structures.  `CcInitializeCacheMap` reads a CC_FILE_SIZES -- three
 * LARGE_INTEGERs, in this order -- and a CACHE_MANAGER_CALLBACKS table of four function pointers;
 * both are passed by address and laid out by the caller, so their offsets are measured rather than
 * assumed like every other structure this driver hands the kernel. */
EMIT(cc_file_sizes_size, sizeof(CC_FILE_SIZES))
EMIT(cc_fs_allocation, offsetof(CC_FILE_SIZES, AllocationSize))
EMIT(cc_fs_size, offsetof(CC_FILE_SIZES, FileSize))
EMIT(cc_fs_vdl, offsetof(CC_FILE_SIZES, ValidDataLength))
EMIT(cc_callbacks_size, sizeof(CACHE_MANAGER_CALLBACKS))
EMIT(cc_cb_lazy_acquire, offsetof(CACHE_MANAGER_CALLBACKS, AcquireForLazyWrite))
EMIT(cc_cb_lazy_release, offsetof(CACHE_MANAGER_CALLBACKS, ReleaseFromLazyWrite))
EMIT(cc_cb_ahead_acquire, offsetof(CACHE_MANAGER_CALLBACKS, AcquireForReadAhead))
EMIT(cc_cb_ahead_release, offsetof(CACHE_MANAGER_CALLBACKS, ReleaseFromReadAhead))
EMIT(fo_sync_io, FO_SYNCHRONOUS_IO)
EMIT(irp_paging_io, IRP_PAGING_IO)
EMIT(vpb_size, sizeof(VPB))
EMIT(vpb_realdevice, offsetof(VPB, RealDevice))
EMIT(vpb_deviceobject, offsetof(VPB, DeviceObject))
EMIT(vpb_serial, offsetof(VPB, SerialNumber))
EMIT(vpb_flags, offsetof(VPB, Flags))
EMIT(file_device_disk, FILE_DEVICE_DISK)
EMIT(irp_mj_fsctl, IRP_MJ_FILE_SYSTEM_CONTROL)
EMIT(irp_mj_create_, IRP_MJ_CREATE)
EMIT(non_paged_pool, NonPagedPool)
EMIT(paged_pool, PagedPool)
EMIT(memory_alignment, MEMORY_ALLOCATION_ALIGNMENT)
EMIT(file_device_file_system, FILE_DEVICE_FILE_SYSTEM)
EMIT(file_device_disk_file_system, FILE_DEVICE_DISK_FILE_SYSTEM)
EMIT(read_length, offsetof(IO_STACK_LOCATION, Parameters.Read.Length))
EMIT(read_key, offsetof(IO_STACK_LOCATION, Parameters.Read.Key))
EMIT(read_offset, offsetof(IO_STACK_LOCATION, Parameters.Read.ByteOffset))
EMIT(dev_flags, offsetof(DEVICE_OBJECT, Flags))
EMIT(do_buffered_io, DO_BUFFERED_IO)
EMIT(do_direct_io, DO_DIRECT_IO)
EMIT(kevent_size, sizeof(KEVENT))
EMIT(notification_event, NotificationEvent)
EMIT(synchronization_event, SynchronizationEvent)
EMIT(write_length, offsetof(IO_STACK_LOCATION, Parameters.Write.Length))
EMIT(write_key, offsetof(IO_STACK_LOCATION, Parameters.Write.Key))
EMIT(write_offset, offsetof(IO_STACK_LOCATION, Parameters.Write.ByteOffset))
/* **`IO_STACK_LOCATION.Flags`**, the byte that says what kind of request this really is.  `SL_OPEN_TARGET_DIRECTORY`
   is a bit in it (`xdk/iotypes.h:1854`): a rename or a link asks for the directory that *contains* the name.
   fastfat answers it by opening `Fcb->ParentDcb` (`drivers/filesystems/fastfat/create.c:1328-1340`). */
EMIT(iosl_flags, offsetof(IO_STACK_LOCATION, Flags))
EMIT(setfile_length, offsetof(IO_STACK_LOCATION, Parameters.SetFile.Length))
EMIT(setfile_class, offsetof(IO_STACK_LOCATION, Parameters.SetFile.FileInformationClass))
/* **The target's parent directory, which the I/O manager opens for a rename or a link.**  ReactOS's
   `IopOpenLinkOrRenameTarget` opens it and stores the file object here (`io/iomgr/iofunc.c:1101`), while
   leaving `FileName` as the full NT path -- which is why a FSD that resolves the name as a path instead
   answers `STATUS_OBJECT_PATH_NOT_FOUND` for a name it just opened. */
EMIT(setfile_fileobject, offsetof(IO_STACK_LOCATION, Parameters.SetFile.FileObject))
/* IRP_MJ_LOCK_CONTROL: { PLARGE_INTEGER Length; ULONG POINTER_ALIGNMENT Key; LARGE_INTEGER ByteOffset;
 * BOOLEAN FailImmediately; BOOLEAN ExclusiveLock; } -- Length is a POINTER and Key is POINTER_ALIGNMENT, so
 * neither offset may be assumed.  **This mingw DDK declares a NARROWER struct than fltkernel.h:327-334**: it has
 * no ProcessId and no FailImmediately (the compiler rejects each as a member), so the process must come from the
 * IRP/thread and the flags from wherever the FSD's own view puts them -- both to be established, not assumed. */
EMIT(lockcontrol_length, offsetof(IO_STACK_LOCATION, Parameters.LockControl.Length))
EMIT(lockcontrol_key, offsetof(IO_STACK_LOCATION, Parameters.LockControl.Key))
EMIT(lockcontrol_byteoffset, offsetof(IO_STACK_LOCATION, Parameters.LockControl.ByteOffset))
/* `FILE_RENAME_INFORMATION` -- the structure the driver used to refuse a rename over, on the claim that
   this header did not declare it.  It does (ddk/ntifs.h:3125). */
EMIT(rename_replace, offsetof(FILE_RENAME_INFORMATION, ReplaceIfExists))
EMIT(rename_root, offsetof(FILE_RENAME_INFORMATION, RootDirectory))
EMIT(rename_length, offsetof(FILE_RENAME_INFORMATION, FileNameLength))
EMIT(rename_name, offsetof(FILE_RENAME_INFORMATION, FileName))
EMIT(eof_size, sizeof(FILE_END_OF_FILE_INFORMATION))
/* `FILE_BASIC_INFORMATION`, which `SetFileTime` and `SetFileAttributes` send.  Four `LARGE_INTEGER`s
   and a `ULONG`, then padding: the buffer's length is the driver's to check, so its size is measured
   rather than remembered. */
EMIT(basic_size, sizeof(FILE_BASIC_INFORMATION))
EMIT(basic_creation, offsetof(FILE_BASIC_INFORMATION, CreationTime))
EMIT(basic_access, offsetof(FILE_BASIC_INFORMATION, LastAccessTime))
EMIT(basic_write, offsetof(FILE_BASIC_INFORMATION, LastWriteTime))
EMIT(basic_change, offsetof(FILE_BASIC_INFORMATION, ChangeTime))
EMIT(basic_attributes, offsetof(FILE_BASIC_INFORMATION, FileAttributes))
EMIT(eof_offset, offsetof(FILE_END_OF_FILE_INFORMATION, EndOfFile))
EMIT(disp_size, sizeof(FILE_DISPOSITION_INFORMATION))
EMIT(disp_offset, offsetof(FILE_DISPOSITION_INFORMATION, DeleteFile))
EMIT(pos_size, sizeof(FILE_POSITION_INFORMATION))
EMIT(pos_offset, offsetof(FILE_POSITION_INFORMATION, CurrentByteOffset))
