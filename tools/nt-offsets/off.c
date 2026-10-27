#include <ddk/ntddk.h>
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
/* mingw's `IO_STACK_LOCATION.Parameters.QueryDirectory` stops at `FileIndex`; the NT struct continues
   with two BOOLEANs.  The mirror below carries them, and the static assertions prove its first four
   fields sit exactly where the header says -- so the two extras are a layout measurement rather than a
   remembered offset. */
struct qd_full {
    ULONG Length;
    PUNICODE_STRING FileName;
    FILE_INFORMATION_CLASS FileInformationClass;
    ULONG POINTER_ALIGNMENT FileIndex;   /* the header's alignment, or x86-64 disagrees */
    BOOLEAN ReturnSingleEntry;
    BOOLEAN RestartScan;
};
/* The header's offsets are absolute within IO_STACK_LOCATION; the mirror's are relative to itself. */
#define QD_BASE ((unsigned long long)offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory))
#define QD_REL(m) ((unsigned long long)offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.m) - QD_BASE)
_Static_assert(offsetof(struct qd_full, Length) == QD_REL(Length), "prefix");
_Static_assert(offsetof(struct qd_full, FileName) == QD_REL(FileName), "prefix");
_Static_assert(offsetof(struct qd_full, FileInformationClass) == QD_REL(FileInformationClass), "prefix");
_Static_assert(offsetof(struct qd_full, FileIndex) == QD_REL(FileIndex), "prefix");
EMIT(qd_single, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory) + offsetof(struct qd_full, ReturnSingleEntry))
EMIT(qd_restart, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory) + offsetof(struct qd_full, RestartScan))
EMIT(qd_index, offsetof(IO_STACK_LOCATION, Parameters.QueryDirectory.FileIndex))
EMIT(dio_outlen, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.OutputBufferLength))
EMIT(dio_inlen, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.InputBufferLength))
EMIT(dio_code, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.IoControlCode))
EMIT(dio_type3, offsetof(IO_STACK_LOCATION, Parameters.DeviceIoControl.Type3InputBuffer))
EMIT(irp_size, sizeof(IRP))
EMIT(irp_flags, offsetof(IRP, Flags))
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
EMIT(setfile_length, offsetof(IO_STACK_LOCATION, Parameters.SetFile.Length))
EMIT(setfile_class, offsetof(IO_STACK_LOCATION, Parameters.SetFile.FileInformationClass))
EMIT(eof_size, sizeof(FILE_END_OF_FILE_INFORMATION))
EMIT(eof_offset, offsetof(FILE_END_OF_FILE_INFORMATION, EndOfFile))
EMIT(disp_size, sizeof(FILE_DISPOSITION_INFORMATION))
EMIT(disp_offset, offsetof(FILE_DISPOSITION_INFORMATION, DeleteFile))
EMIT(pos_size, sizeof(FILE_POSITION_INFORMATION))
EMIT(pos_offset, offsetof(FILE_POSITION_INFORMATION, CurrentByteOffset))
