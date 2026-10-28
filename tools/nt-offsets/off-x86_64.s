	.file	"off.c"
	.text
	.globl	off_iosl_size
	.section .rdata,"dr"
	.align 8
off_iosl_size:
	.quad	72
	.globl	off_iosl_first4_end
	.align 8
off_iosl_first4_end:
	.quad	4
	.globl	off_iosl_params
	.align 8
off_iosl_params:
	.quad	8
	.globl	off_iosl_device
	.align 8
off_iosl_device:
	.quad	40
	.globl	off_iosl_file
	.align 8
off_iosl_file:
	.quad	48
	.globl	off_qf_length
	.align 8
off_qf_length:
	.quad	8
	.globl	off_qf_class
	.align 8
off_qf_class:
	.quad	16
	.globl	off_qv_length
	.align 8
off_qv_length:
	.quad	8
	.globl	off_qv_class
	.align 8
off_qv_class:
	.quad	16
	.globl	off_qd_length
	.align 8
off_qd_length:
	.quad	8
	.globl	off_qd_name
	.align 8
off_qd_name:
	.quad	16
	.globl	off_qd_class
	.align 8
off_qd_class:
	.quad	24
	.globl	off_qd_index
	.align 8
off_qd_index:
	.quad	32
	.globl	off_dio_outlen
	.align 8
off_dio_outlen:
	.quad	8
	.globl	off_dio_inlen
	.align 8
off_dio_inlen:
	.quad	16
	.globl	off_dio_code
	.align 8
off_dio_code:
	.quad	24
	.globl	off_dio_type3
	.align 8
off_dio_type3:
	.quad	32
	.globl	off_irp_size
	.align 8
off_irp_size:
	.quad	208
	.globl	off_irp_flags
	.align 8
off_irp_flags:
	.quad	16
	.globl	off_irp_mdl
	.align 8
off_irp_mdl:
	.quad	8
	.globl	off_mdl_flags
	.align 8
off_mdl_flags:
	.quad	10
	.globl	off_mdl_mapped_va
	.align 8
off_mdl_mapped_va:
	.quad	24
	.globl	off_mdl_mapped_to_system_va
	.align 8
off_mdl_mapped_to_system_va:
	.quad	1
	.globl	off_mdl_source_is_nonpaged_pool
	.align 8
off_mdl_source_is_nonpaged_pool:
	.quad	4
	.globl	off_irp_usrbuf
	.align 8
off_irp_usrbuf:
	.quad	112
	.globl	off_irp_sysbuf
	.align 8
off_irp_sysbuf:
	.quad	24
	.globl	off_irp_iostatus
	.align 8
off_irp_iostatus:
	.quad	48
	.globl	off_irp_info
	.align 8
off_irp_info:
	.quad	56
	.globl	off_irp_stack
	.align 8
off_irp_stack:
	.quad	184
	.globl	off_fo_fscontext
	.align 8
off_fo_fscontext:
	.quad	24
	.globl	off_fo_filename
	.align 8
off_fo_filename:
	.quad	88
	.globl	off_fo_size
	.align 8
off_fo_size:
	.quad	216
	.globl	off_do_deviceextension
	.align 8
off_do_deviceextension:
	.quad	64
	.globl	off_do_size
	.align 8
off_do_size:
	.quad	328
	.globl	off_create_security
	.align 8
off_create_security:
	.quad	8
	.globl	off_create_options
	.align 8
off_create_options:
	.quad	16
	.globl	off_create_share
	.align 8
off_create_share:
	.quad	26
	.globl	off_create_attrs
	.align 8
off_create_attrs:
	.quad	24
	.globl	off_us_length
	.align 8
off_us_length:
	.space 8
	.globl	off_us_maxlength
	.align 8
off_us_maxlength:
	.quad	2
	.globl	off_us_buffer
	.align 8
off_us_buffer:
	.quad	8
	.globl	off_us_size
	.align 8
off_us_size:
	.quad	16
	.globl	off_mount_vpb
	.align 8
off_mount_vpb:
	.quad	8
	.globl	off_mount_device
	.align 8
off_mount_device:
	.quad	16
	.globl	off_fo_related
	.align 8
off_fo_related:
	.quad	64
	.globl	off_fo_flags
	.align 8
off_fo_flags:
	.quad	80
	.globl	off_fo_cbo
	.align 8
off_fo_cbo:
	.quad	104
	.globl	off_fo_sync_io
	.align 8
off_fo_sync_io:
	.quad	2
	.globl	off_irp_paging_io
	.align 8
off_irp_paging_io:
	.quad	2
	.globl	off_vpb_size
	.align 8
off_vpb_size:
	.quad	96
	.globl	off_vpb_realdevice
	.align 8
off_vpb_realdevice:
	.quad	16
	.globl	off_vpb_deviceobject
	.align 8
off_vpb_deviceobject:
	.quad	8
	.globl	off_vpb_serial
	.align 8
off_vpb_serial:
	.quad	24
	.globl	off_vpb_flags
	.align 8
off_vpb_flags:
	.quad	4
	.globl	off_file_device_disk
	.align 8
off_file_device_disk:
	.quad	7
	.globl	off_irp_mj_fsctl
	.align 8
off_irp_mj_fsctl:
	.quad	13
	.globl	off_irp_mj_create_
	.align 8
off_irp_mj_create_:
	.space 8
	.globl	off_non_paged_pool
	.align 8
off_non_paged_pool:
	.space 8
	.globl	off_paged_pool
	.align 8
off_paged_pool:
	.quad	1
	.globl	off_memory_alignment
	.align 8
off_memory_alignment:
	.quad	16
	.globl	off_file_device_file_system
	.align 8
off_file_device_file_system:
	.quad	9
	.globl	off_file_device_disk_file_system
	.align 8
off_file_device_disk_file_system:
	.quad	8
	.globl	off_read_length
	.align 8
off_read_length:
	.quad	8
	.globl	off_read_key
	.align 8
off_read_key:
	.quad	16
	.globl	off_read_offset
	.align 8
off_read_offset:
	.quad	24
	.globl	off_dev_flags
	.align 8
off_dev_flags:
	.quad	48
	.globl	off_do_buffered_io
	.align 8
off_do_buffered_io:
	.quad	4
	.globl	off_do_direct_io
	.align 8
off_do_direct_io:
	.quad	16
	.globl	off_kevent_size
	.align 8
off_kevent_size:
	.quad	24
	.globl	off_notification_event
	.align 8
off_notification_event:
	.space 8
	.globl	off_synchronization_event
	.align 8
off_synchronization_event:
	.quad	1
	.globl	off_write_length
	.align 8
off_write_length:
	.quad	8
	.globl	off_write_key
	.align 8
off_write_key:
	.quad	16
	.globl	off_write_offset
	.align 8
off_write_offset:
	.quad	24
	.globl	off_iosl_flags
	.align 8
off_iosl_flags:
	.quad	2
	.globl	off_setfile_length
	.align 8
off_setfile_length:
	.quad	8
	.globl	off_setfile_class
	.align 8
off_setfile_class:
	.quad	16
	.globl	off_setfile_fileobject
	.align 8
off_setfile_fileobject:
	.quad	24
	.globl	off_lockcontrol_length
	.align 8
off_lockcontrol_length:
	.quad	8
	.globl	off_lockcontrol_key
	.align 8
off_lockcontrol_key:
	.quad	16
	.globl	off_lockcontrol_byteoffset
	.align 8
off_lockcontrol_byteoffset:
	.quad	24
	.globl	off_rename_replace
	.align 8
off_rename_replace:
	.space 8
	.globl	off_rename_root
	.align 8
off_rename_root:
	.quad	8
	.globl	off_rename_length
	.align 8
off_rename_length:
	.quad	16
	.globl	off_rename_name
	.align 8
off_rename_name:
	.quad	20
	.globl	off_eof_size
	.align 8
off_eof_size:
	.quad	8
	.globl	off_basic_size
	.align 8
off_basic_size:
	.quad	40
	.globl	off_basic_creation
	.align 8
off_basic_creation:
	.space 8
	.globl	off_basic_access
	.align 8
off_basic_access:
	.quad	8
	.globl	off_basic_write
	.align 8
off_basic_write:
	.quad	16
	.globl	off_basic_change
	.align 8
off_basic_change:
	.quad	24
	.globl	off_basic_attributes
	.align 8
off_basic_attributes:
	.quad	32
	.globl	off_eof_offset
	.align 8
off_eof_offset:
	.space 8
	.globl	off_disp_size
	.align 8
off_disp_size:
	.quad	1
	.globl	off_disp_offset
	.align 8
off_disp_offset:
	.space 8
	.globl	off_pos_size
	.align 8
off_pos_size:
	.quad	8
	.globl	off_pos_offset
	.align 8
off_pos_offset:
	.space 8
	.ident	"GCC: (GNU) 13-win32"
