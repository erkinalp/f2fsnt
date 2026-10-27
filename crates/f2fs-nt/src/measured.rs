// SPDX-License-Identifier: GPL-2.0-only
//! The measured NT layouts, one set per architecture.
//!
//! **NOT COMPILED.**  `lib.rs` selects `measured_x64.rs` or `measured_i386.rs` by `#[path]` and
//! `target_pointer_width`; this file is an earlier combined draft, left in the tree and out of
//! the build.  Its own claim to be "the only place these numbers appear" was false, and it was
//! what a reader (and the headers of both real files) believed, so it is labelled here rather
//! than silently kept.  Delete it and nothing changes.
//!
//! **Generated** by `tools/nt-offsets/measure.py` from the constants mingw-w64's compilers emit for
//! `sizeof` and `offsetof` against the DDK headers.  Do not edit it by hand: run the tool and diff.
//!
//! Two sets exist because a pointer is four bytes on i386 and eight on x86-64, so *every* field after
//! a pointer moves and the two structures change size -- `IRP` is 208 bytes on x86-64 and 112 on
//! i386, and `Tail.Overlay.CurrentStackLocation` is 184 against 96.  Reusing one set for the other
//! architecture would not fail to compile; it would misread every structure the driver is handed,
//! which is why the port is a re-measurement rather than a rebuild.
//!
//! The values below are the only place these numbers appear.  `irp.rs` reads them through
//! `measured::` and nowhere else, so there is one set to keep correct and one tool that produces it.

#![allow(dead_code, reason = "each architecture compiles only one of the two modules")]

/// x86-64, measured with `x86_64-w64-mingw32-gcc`.
#[cfg(target_pointer_width = "64")]
pub mod measured {
    /// Measured for x86-64: `create_attrs`.
    pub const CREATE_ATTRS: usize = 24;
    /// Measured for x86-64: `create_options`.
    pub const CREATE_OPTIONS: usize = 16;
    /// Measured for x86-64: `create_security`.
    pub const CREATE_SECURITY: usize = 8;
    /// Measured for x86-64: `create_share`.
    pub const CREATE_SHARE: usize = 26;
    /// Measured for x86-64: `dev_flags`.
    pub const DEV_FLAGS: usize = 48;
    /// Measured for x86-64: `do_buffered_io`.
    pub const DO_BUFFERED_IO: usize = 4;
    /// Measured for x86-64: `do_deviceextension`.
    pub const DO_DEVICEEXTENSION: usize = 64;
    /// Measured for x86-64: `do_direct_io`.
    pub const DO_DIRECT_IO: usize = 16;
    /// Measured for x86-64: `do_size`.
    pub const DO_SIZE: usize = 328;
    /// Measured for x86-64: `file_device_disk`.
    pub const FILE_DEVICE_DISK: usize = 7;
    /// Measured for x86-64: `file_device_disk_file_system`.
    pub const FILE_DEVICE_DISK_FILE_SYSTEM: usize = 8;
    /// Measured for x86-64: `file_device_file_system`.
    pub const FILE_DEVICE_FILE_SYSTEM: usize = 9;
    /// Measured for x86-64: `fo_filename`.
    pub const FO_FILENAME: usize = 88;
    /// Measured for x86-64: `fo_flags`.
    pub const FO_FLAGS: usize = 80;
    /// Measured for x86-64: `fo_fscontext`.
    pub const FO_FSCONTEXT: usize = 24;
    /// Measured for x86-64: `fo_related`.
    pub const FO_RELATED: usize = 64;
    /// Measured for x86-64: `fo_size`.
    pub const FO_SIZE: usize = 216;
    /// Measured for x86-64: `iosl_device`.
    pub const IOSL_DEVICE: usize = 40;
    /// Measured for x86-64: `iosl_file`.
    pub const IOSL_FILE: usize = 48;
    /// Measured for x86-64: `iosl_first4_end`.
    pub const IOSL_FIRST4_END: usize = 4;
    /// Measured for x86-64: `iosl_params`.
    pub const IOSL_PARAMS: usize = 8;
    /// `Parameters.DeviceIoControl.OutputBufferLength`.
    pub const DEVICE_IO_OUTLEN: usize = 8;
    /// `Parameters.DeviceIoControl.InputBufferLength`.  Pointer-aligned on x86-64, which is why this
    /// is 16 and not 12: measured, not inferred.
    pub const DEVICE_IO_INLEN: usize = 16;
    /// `Parameters.DeviceIoControl.IoControlCode`.
    pub const DEVICE_IO_CODE: usize = 24;
    /// `Parameters.DeviceIoControl.Type3InputBuffer`.
    pub const DEVICE_IO_TYPE3: usize = 32;
    /// Measured for x86-64: `iosl_size`.
    pub const IOSL_SIZE: usize = 72;
    /// Measured for x86-64: `irp_info`.
    pub const IRP_INFO: usize = 56;
    /// Measured for x86-64: `irp_iostatus`.
    pub const IRP_IOSTATUS: usize = 48;
    /// Measured for x86-64: `irp_mj_fsctl`.
    pub const IRP_MJ_FSCTL: usize = 13;
    /// Measured for x86-64: `irp_size`.
    pub const IRP_SIZE: usize = 208;
    /// Measured for x86-64: `irp_stack`.
    pub const IRP_STACK: usize = 184;
    /// Measured for x86-64: `irp_sysbuf`.
    pub const IRP_SYSBUF: usize = 24;
    /// Measured for x86-64: `irp_usrbuf`.
    pub const IRP_USRBUF: usize = 112;
    /// Measured for x86-64: `memory_alignment`.
    pub const MEMORY_ALIGNMENT: usize = 16;
    /// Measured for x86-64: `mount_device`.
    pub const MOUNT_DEVICE: usize = 16;
    /// Measured for x86-64: `mount_vpb`.
    pub const MOUNT_VPB: usize = 8;
    /// Measured for x86-64: `paged_pool`.
    pub const PAGED_POOL: usize = 1;
    /// Measured for x86-64: `qd_class`.
    pub const QD_CLASS: usize = 24;
    /// Measured for x86-64: `qd_index`.
    pub const QD_INDEX: usize = 32;
    /// Measured for x86-64: `qd_length`.
    pub const QD_LENGTH: usize = 8;
    /// Measured for x86-64: `qd_name`.
    pub const QD_NAME: usize = 16;
    /// Measured for x86-64: `qf_class`.
    pub const QF_CLASS: usize = 16;
    /// Measured for x86-64: `qf_length`.
    pub const QF_LENGTH: usize = 8;
    /// Measured for x86-64: `qv_class`.
    pub const QV_CLASS: usize = 16;
    /// Measured for x86-64: `qv_length`.
    pub const QV_LENGTH: usize = 8;
    /// Measured for x86-64: `read_key`.
    pub const READ_KEY: usize = 16;
    /// Measured for x86-64: `read_length`.
    pub const READ_LENGTH: usize = 8;
    /// Measured for x86-64: `read_offset`.
    pub const READ_OFFSET: usize = 24;
    /// Measured for x86-64: `us_buffer`.
    pub const US_BUFFER: usize = 8;
    /// Measured for x86-64: `us_maxlength`.
    pub const US_MAXLENGTH: usize = 2;
    /// Measured for x86-64: `vpb_deviceobject`.
    pub const VPB_DEVICEOBJECT: usize = 8;
    /// Measured for x86-64: `vpb_flags`.
    pub const VPB_FLAGS: usize = 4;
    /// Measured for x86-64: `vpb_realdevice`.
    pub const VPB_REALDEVICE: usize = 16;
    /// Measured for x86-64: `vpb_serial`.
    pub const VPB_SERIAL: usize = 24;
    /// Measured for x86-64: `vpb_size`.
    pub const VPB_SIZE: usize = 96;}

/// i386, measured with `i686-w64-mingw32-gcc`.
#[cfg(target_pointer_width = "32")]
pub mod measured {
    /// Measured for i386: `create_attrs`.
    pub const CREATE_ATTRS: usize = 12;
    /// Measured for i386: `create_options`.
    pub const CREATE_OPTIONS: usize = 8;
    /// Measured for i386: `create_security`.
    pub const CREATE_SECURITY: usize = 4;
    /// Measured for i386: `create_share`.
    pub const CREATE_SHARE: usize = 14;
    /// Measured for i386: `dev_flags`.
    pub const DEV_FLAGS: usize = 28;
    /// Measured for i386: `do_buffered_io`.
    pub const DO_BUFFERED_IO: usize = 4;
    /// Measured for i386: `do_deviceextension`.
    pub const DO_DEVICEEXTENSION: usize = 40;
    /// Measured for i386: `do_direct_io`.
    pub const DO_DIRECT_IO: usize = 16;
    /// Measured for i386: `do_size`.
    pub const DO_SIZE: usize = 184;
    /// Measured for i386: `file_device_disk`.
    pub const FILE_DEVICE_DISK: usize = 7;
    /// Measured for i386: `file_device_disk_file_system`.
    pub const FILE_DEVICE_DISK_FILE_SYSTEM: usize = 8;
    /// Measured for i386: `file_device_file_system`.
    pub const FILE_DEVICE_FILE_SYSTEM: usize = 9;
    /// Measured for i386: `fo_filename`.
    pub const FO_FILENAME: usize = 48;
    /// Measured for i386: `fo_flags`.
    pub const FO_FLAGS: usize = 44;
    /// Measured for i386: `fo_fscontext`.
    pub const FO_FSCONTEXT: usize = 12;
    /// Measured for i386: `fo_related`.
    pub const FO_RELATED: usize = 32;
    /// Measured for i386: `fo_size`.
    pub const FO_SIZE: usize = 128;
    /// Measured for i386: `iosl_device`.
    pub const IOSL_DEVICE: usize = 20;
    /// Measured for i386: `iosl_file`.
    pub const IOSL_FILE: usize = 24;
    /// Measured for i386: `iosl_first4_end`.
    pub const IOSL_FIRST4_END: usize = 4;
    /// Measured for i386: `iosl_params`.
    pub const IOSL_PARAMS: usize = 4;
    /// `Parameters.DeviceIoControl.OutputBufferLength`.
    pub const DEVICE_IO_OUTLEN: usize = 4;
    /// `Parameters.DeviceIoControl.InputBufferLength` -- no pointer alignment on i386.
    pub const DEVICE_IO_INLEN: usize = 8;
    /// `Parameters.DeviceIoControl.IoControlCode`.
    pub const DEVICE_IO_CODE: usize = 12;
    /// `Parameters.DeviceIoControl.Type3InputBuffer`.
    pub const DEVICE_IO_TYPE3: usize = 16;
    /// Measured for i386: `iosl_size`.
    pub const IOSL_SIZE: usize = 36;
    /// Measured for i386: `irp_info`.
    pub const IRP_INFO: usize = 28;
    /// Measured for i386: `irp_iostatus`.
    pub const IRP_IOSTATUS: usize = 24;
    /// Measured for i386: `irp_mj_fsctl`.
    pub const IRP_MJ_FSCTL: usize = 13;
    /// Measured for i386: `irp_size`.
    pub const IRP_SIZE: usize = 112;
    /// Measured for i386: `irp_stack`.
    pub const IRP_STACK: usize = 96;
    /// Measured for i386: `irp_sysbuf`.
    pub const IRP_SYSBUF: usize = 12;
    /// Measured for i386: `irp_usrbuf`.
    pub const IRP_USRBUF: usize = 60;
    /// Measured for i386: `memory_alignment`.
    pub const MEMORY_ALIGNMENT: usize = 8;
    /// Measured for i386: `mount_device`.
    pub const MOUNT_DEVICE: usize = 8;
    /// Measured for i386: `mount_vpb`.
    pub const MOUNT_VPB: usize = 4;
    /// Measured for i386: `paged_pool`.
    pub const PAGED_POOL: usize = 1;
    /// Measured for i386: `qd_class`.
    pub const QD_CLASS: usize = 12;
    /// Measured for i386: `qd_index`.
    pub const QD_INDEX: usize = 16;
    /// Measured for i386: `qd_length`.
    pub const QD_LENGTH: usize = 4;
    /// Measured for i386: `qd_name`.
    pub const QD_NAME: usize = 8;
    /// Measured for i386: `qf_class`.
    pub const QF_CLASS: usize = 8;
    /// Measured for i386: `qf_length`.
    pub const QF_LENGTH: usize = 4;
    /// Measured for i386: `qv_class`.
    pub const QV_CLASS: usize = 8;
    /// Measured for i386: `qv_length`.
    pub const QV_LENGTH: usize = 4;
    /// Measured for i386: `read_key`.
    pub const READ_KEY: usize = 8;
    /// Measured for i386: `read_length`.
    pub const READ_LENGTH: usize = 4;
    /// Measured for i386: `read_offset`.
    pub const READ_OFFSET: usize = 12;
    /// Measured for i386: `us_buffer`.
    pub const US_BUFFER: usize = 4;
    /// Measured for i386: `us_maxlength`.
    pub const US_MAXLENGTH: usize = 2;
    /// Measured for i386: `vpb_deviceobject`.
    pub const VPB_DEVICEOBJECT: usize = 8;
    /// Measured for i386: `vpb_flags`.
    pub const VPB_FLAGS: usize = 4;
    /// Measured for i386: `vpb_realdevice`.
    pub const VPB_REALDEVICE: usize = 12;
    /// Measured for i386: `vpb_serial`.
    pub const VPB_SERIAL: usize = 16;
    /// Measured for i386: `vpb_size`.
    pub const VPB_SIZE: usize = 88;}
