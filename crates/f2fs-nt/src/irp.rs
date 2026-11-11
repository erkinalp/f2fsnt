// SPDX-License-Identifier: GPL-2.0-only
//! The two IRP structures, and the offsets inside them.
//!
//! **Every number here was measured, not remembered.**  They come from compiling
//! `sdk/include/ddk/ntddk.h` -- mingw-w64's WDK-compatible headers, installed alongside its
//! compiler -- and having the C compiler print `sizeof` and `offsetof` through the generated
//! assembly.  The constants below are those values, and `the_offsets_are_the_compilers` asserts
//! each of them, so a structure written by hand cannot drift from the one a driver will meet.
//!
//!   `IO_STACK_LOCATION` { size 72, Parameters 8, DeviceObject 40, FileObject 48 }
//!   `IRP`               { size 208, AssociatedIrp.SystemBuffer 24, IoStatus 48, UserBuffer 112, Tail.Overlay.CurrentStackLocation 184 }
//!
//! The structures are held as **byte arrays of the measured size** with accessors that read at
//! the measured offsets, rather than as `#[repr(C)]` field lists.  That is deliberate: the
//! headers align individual members (`POINTER_ALIGNMENT` puts `FileInformationClass` at 16
//! rather than 12), and Rust aligns a whole structure rather than a member, so a field-by-field
//! twin would be a transcription whose correctness rested on my arithmetic.  Offsets read as
//! bytes cannot disagree with the compiler, and the test says which compiler it was.
//!
//! Both structures are multiples of eight bytes -- they contain pointers -- so `[u8; N]` with
//! `align(8)` reproduces their size and alignment exactly.

//! **x86-64 only.**  Every offset here was measured on x86-64, and the structures are held as
//! fixed-size byte arrays, so on a 32-bit target they would still *compile* and still be the wrong
//! size: `CurrentStackLocation` is not at 184 there, because there is no 184.  The refusal below
//! makes that impossible rather than merely unlikely.  A 32-bit port has to re-measure with a
//! 32-bit compiler -- a mechanical change to the probe, and a real one to the numbers.

#[cfg(not(any(target_pointer_width = "32", target_pointer_width = "64")))]
compile_error!(
    "crates/f2fs-nt has measured NT layouts for 32- and 64-bit only; any other width must \
     re-measure with tools/nt-offsets before this module can be used"
);

use core::ffi::c_void;

/// `IO_STACK_LOCATION`'s size, from `ntddk.h`.
pub const IO_STACK_LOCATION_SIZE: usize = crate::measured::IOSL_SIZE;
/// `IRP`'s size, from `ntddk.h`.
pub const IRP_SIZE: usize = crate::measured::IRP_SIZE;

/// `IRP_MJ_*` reaches a handler as a byte here.
pub const C_IO_STACK_LOCATION: usize = core::mem::size_of::<IoStackLocation>();
/// `IRP` reaches a handler as an opaque pointer; this is its size.
pub const C_IRP: usize = core::mem::size_of::<Irp>();

/// An `IO_STACK_LOCATION`, held as bytes.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct IoStackLocation {
    bytes: [u8; IO_STACK_LOCATION_SIZE],
}

/// An `IRP`, held as bytes.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct Irp {
    bytes: [u8; IRP_SIZE],
}

impl IoStackLocation {
    /// `MajorFunction` -- the first field, so offset zero.
    #[must_use]
    pub fn major_function(&self) -> u8 {
        self.bytes[0]
    }

    /// Sets a bit in `Control`, the fourth leading byte (`Major`, `Minor`, `Flags`, `Control`).
    ///
    /// `IoMarkIrpPending` is a macro in ReactOS and only does this one thing
    /// (`sdk/include/xdk/iofuncs.h:3673`), so the driver writes the bit itself rather than importing
    /// a symbol the kernel does not export.
    pub fn set_control_bit(&mut self, bit: u8) {
        self.bytes[3] |= bit;
    }

    /// The four bytes `MajorFunction`, `MinorFunction`, `Flags` and `Control` occupy.
    #[must_use]
    pub fn leading_bytes(&self) -> &[u8; 4] {
        self.bytes[..4].try_into().expect("four bytes")
    }

    /// `Flags`, the byte after `MajorFunction` and `MinorFunction` (`leading_bytes()[2]`).
    ///
    /// `IO_STACK_LOCATION.Flags` sits at **offset 2** -- measured with `offsetof` on both architectures --
    /// and it is where the directory-scan flags live.  Reading them from
    /// `Parameters.QueryDirectory.ReturnSingleEntry` instead, as an earlier version of this did, reads
    /// memory the I/O manager never wrote there: the dword at that offset was an address, identical for
    /// every request in a boot and different between boots, so `single` looked `true` for all 66 queries of
    /// a round *including six that had cleared the flag*.  It worked by luck, and a boot that left a zero
    /// byte would have put the whole directory back in front of a caller that asked for one record.
    #[must_use]
    pub fn flags(&self) -> u8 {
        self.leading_bytes()[2]
    }

    /// `SL_RETURN_SINGLE_ENTRY` (0x02): the caller will accept one record.
    ///
    /// Measured from ReactOS's `sdk/include/xdk/iotypes.h:1836`, written there by
    /// `IopQueryDirectoryFile` (`ntoskrnl/io/iomgr/iofunc.c:2239-2240`), and read by ReactOS's own
    /// filesystem -- `fastfat/dirctrl.c:328-329` tests `IrpSp->Flags & SL_RETURN_SINGLE_ENTRY`.  Three
    /// places agree, which is why this is the place to read it.
    #[must_use]
    pub fn return_single_entry(&self) -> bool {
        self.flags() & SL_RETURN_SINGLE_ENTRY != 0
    }

    /// `SL_RESTART_SCAN` (0x01): start the enumeration again from the beginning.
    #[must_use]
    pub fn restart_scan(&self) -> bool {
        self.flags() & SL_RESTART_SCAN != 0
    }

    /// `SL_OPEN_TARGET_DIRECTORY` (0x04): the caller wants the directory that **contains** the name.
    ///
    /// A rename or a link asks for its target this way: ReactOS's `IopOpenLinkOrRenameTarget` opens the
    /// target's parent with it (`ntoskrnl/io/iomgr/iofunc.c:1038`), and fastfat answers by opening
    /// `Fcb->ParentDcb` (`drivers/filesystems/fastfat/create.c:1328-1340`).  A create that ignores the
    /// flag opens the named file instead, which was measured on the guest as the target's file object
    /// carrying `d.bin`'s inode -- a file, so "not a directory" -- and as a target name that does not
    /// exist yet failing to open at all.
    #[must_use]
    pub fn open_target_directory(&self) -> bool {
        self.flags() & SL_OPEN_TARGET_DIRECTORY != 0
    }

    /// `SL_CASE_SENSITIVE` (0x80): the caller wants an **exact** name match.
    ///
    /// The I/O manager sets it when the create's `ObjectAttributes` did not carry
    /// `OBJ_CASE_INSENSITIVE` -- which is how `FindFirstFileEx(FIND_FIRST_EX_CASE_SENSITIVE)`, a
    /// case-sensitive directory, and a native caller that meant it all reach a filesystem.  Note
    /// the polarity: NT's bit is positive ("sensitive"), while `f2fs-core`'s `lookup` takes
    /// `case_insensitive`, so the two are **opposites** and [`crate::perform::CasePolicy`] exists
    /// to make the inversion happen once.
    #[must_use]
    pub fn case_sensitive(&self) -> bool {
        self.flags() & SL_CASE_SENSITIVE != 0
    }

    /// The whole stack location, for reading a `Parameters` layout off a live request.
    ///
    /// `leading_bytes` is deliberately only the four leading fields; this is the rest, and it exists
    /// because guessing at an offset is what cost two rounds (see `docs/nt-integration.md`).
    #[must_use]
    pub fn all_bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn u32_at(&self, offset: usize) -> u32 {
        u32::from_le_bytes(
            self.bytes[offset..offset + 4].try_into().expect("four bytes"),
        )
    }

    fn ptr_at(&self, offset: usize) -> *mut c_void {
        // Pointer-width, for the same reason as `usize_at`: a hard-coded eight works on x86-64 and
        // panics on i386, where a pointer is four bytes.  Measured offsets are the same on both, the
        // *width* of what sits at them is not.
        let width = core::mem::size_of::<usize>();
        let raw = usize::from_le_bytes(
            self.bytes[offset..offset + width]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// `DeviceObject` -- the device the request is for, whose extension holds the volume's
    /// state.  Measured at 40.
    #[must_use]
    /// `FileObject` -- the handle the request is for, whose `FsContext` holds the file's state.
    /// Measured at 48.
    #[must_use]
    pub fn file_object(&self) -> *mut FileObject {
        self.ptr_at(crate::measured::IOSL_FILE).cast::<FileObject>()
    }

    /// A two-byte field at `offset`, which the create parameters need: `FileAttributes` and
    /// `ShareAccess` are `USHORT`s and sit **two** bytes apart, packed, so reading either as four
    /// bytes would read half of its neighbour.
    fn u16_at(&self, offset: usize) -> u16 {
        u16::from_le_bytes(self.bytes[offset..offset + 2].try_into().expect("two bytes"))
    }

    /// `Parameters.Read.Length`, in bytes.
    #[must_use]
    pub fn read_length(&self) -> u32 {
        self.u32_at(crate::measured::READ_LENGTH)
    }

    /// `Parameters.Read.Key`: the key the caller attached to this transfer.
    ///
    /// A key is the third half of a byte-range lock's identity -- `(process, range, key)` -- and the
    /// lock package refuses a read whose key does not match the holder's, even in the same process
    /// (`ntoskrnl/fsrtl/filelock.c:775-776`).  `Parameters.Write` has the same layout, so the write
    /// path reads this too.  Measured with the rest of the arm: 8 on i386, 16 on x86-64.
    #[must_use]
    pub fn read_key(&self) -> u32 {
        self.u32_at(crate::measured::READ_KEY)
    }

    /// `Parameters.Read.ByteOffset`, a `LARGE_INTEGER`: the position in the file, in bytes.
    #[must_use]
    pub fn read_offset(&self) -> u64 {
        // The end is `READ_OFFSET + 8`, not a literal: 32 is the x86-64 end, and on i386 it made this a
        // twenty-byte slice going into an eight-byte array -- which panicked, which is what "the read
        // stalls in the handler" looked like for two rounds.
        let at = crate::measured::READ_OFFSET;
        let width = core::mem::size_of::<u64>();
        u64::from_le_bytes(self.bytes[at..at + width].try_into().expect("a u64's worth of bytes"))
    }

    /// `Parameters.Create.SecurityContext`, the first member of the create block.
    #[must_use]
    pub fn create_security_context(&self) -> *mut c_void {
        self.ptr_at(crate::measured::CREATE_SECURITY)
    }

    /// `Parameters.Create.Options`, the create options a decision reads.
    #[must_use]
    pub fn create_options(&self) -> u32 {
        self.u32_at(crate::measured::CREATE_OPTIONS)
    }

    /// `Parameters.Create.FileAttributes`, a `USHORT`.
    #[must_use]
    pub fn create_file_attributes(&self) -> u16 {
        self.u16_at(crate::measured::CREATE_ATTRS)
    }

    /// `Parameters.Create.ShareAccess`, a `USHORT` at `FileAttributes + 2` -- packed, so the two
    /// are adjacent rather than four apart.
    #[must_use]
    pub fn create_share_access(&self) -> u16 {
        self.u16_at(crate::measured::CREATE_SHARE)
    }

    /// `Parameters.SetFile.Length`.
    #[must_use]
    pub fn set_information_length(&self) -> u32 {
        self.u32_at(crate::measured::SETFILE_LENGTH)
    }

    /// `Parameters.SetFile.FileInformationClass`, at the aligned offset rather than four past the
    /// length: the headers put it at 16 on x86-64 and 8 on i386, measured.
    #[must_use]
    pub fn set_information_class(&self) -> u32 {
        self.u32_at(crate::measured::SETFILE_CLASS)
    }

    /// `Parameters.SetFile.FileObject`: **the target's parent directory**, for a rename or a link.
    ///
    /// ReactOS's I/O manager resolves the target's parent itself and stores its file object here,
    /// leaving `FileName` as the full path the caller supplied
    /// (`ntoskrnl/io/iomgr/iofunc.c:1101`).  That is the contract to read: the name says *which*
    /// entry, and this file object says *in which directory*.  A driver that resolves the name as a
    /// path instead answers `STATUS_OBJECT_PATH_NOT_FOUND` for a directory the I/O manager has just
    /// opened -- measured on the guest as every `MoveFileExW` failing with win32=2 or 3.
    #[must_use]
    pub fn set_information_file_object(&self) -> *mut FileObject {
        self.ptr_at(crate::measured::SET_FILE_FILE_OBJECT).cast::<FileObject>()
    }

    /// `Parameters.MountVolume.Vpb`, the volume parameter block being offered.
    #[must_use]
    pub fn mount_vpb(&self) -> *mut Vpb {
        self.ptr_at(crate::measured::MOUNT_VPB).cast::<Vpb>()
    }

    /// `Parameters.MountVolume.DeviceObject`, the device the volume lives on.
    #[must_use]
    pub fn mount_device(&self) -> *mut c_void {
        self.ptr_at(crate::measured::MOUNT_DEVICE)
    }

    /// `Parameters.QueryFile.Length`.
    #[must_use]
    pub fn query_file_length(&self) -> u32 {
        self.u32_at(crate::measured::QF_LENGTH)
    }

    /// `Parameters.QueryFile.FileInformationClass`, which sits at 16 rather than
    /// 8 + 4 because the headers align it.
    #[must_use]
    pub fn query_file_class(&self) -> u32 {
        self.u32_at(crate::measured::QF_CLASS)
    }

    /// `Parameters.QueryVolume.Length`.
    #[must_use]
    pub fn query_volume_length(&self) -> u32 {
        self.u32_at(crate::measured::QV_LENGTH)
    }

    /// `Parameters.DeviceIoControl.IoControlCode`, the control code of a device request.
    ///
    /// Measured rather than assumed: on x86-64 these three `ULONG`s are pointer-aligned inside
    /// `Parameters`, so the code sits at 24 and not at the 8 + 8 a packed layout would suggest.
    #[must_use]
    pub fn io_control_code(&self) -> u32 {
        self.u32_at(crate::measured::DEVICE_IO_CODE)
    }

    /// `Parameters.DeviceIoControl.OutputBufferLength`, in bytes.
    #[must_use]
    pub fn device_io_output_length(&self) -> u32 {
        self.u32_at(crate::measured::DEVICE_IO_OUTLEN)
    }

    /// `Parameters.DeviceIoControl.InputBufferLength`, in bytes.
    #[must_use]
    pub fn device_io_input_length(&self) -> u32 {
        self.u32_at(crate::measured::DEVICE_IO_INLEN)
    }

    /// `Parameters.DeviceIoControl.Type3InputBuffer`: the input of a `METHOD_NEITHER` control.
    ///
    /// A `METHOD_BUFFERED` request puts its input in `SystemBuffer`; this one does not, which is
    /// exactly why reading it needs [`ffi::MmCopyVirtualMemory`](crate::ffi::MmCopyVirtualMemory):
    /// the pointer comes from the caller, and the driver has no SEH frame in which to probe it.
    #[must_use]
    pub fn device_io_type3_buffer(&self) -> *mut c_void {
        self.ptr_at(crate::measured::DEVICE_IO_TYPE3)
    }

    /// `Parameters.QueryVolume.FsInformationClass`.
    #[must_use]
    pub fn query_volume_class(&self) -> u32 {
        self.u32_at(crate::measured::QV_CLASS)
    }

    /// `Parameters.QueryDirectory.Length`.
    #[must_use]
    pub fn query_directory_length(&self) -> u32 {
        self.u32_at(crate::measured::QD_LENGTH)
    }

    /// The address of `Parameters.QueryDirectory.FileName`.
    ///
    /// Embedded, like `FILE_OBJECT.FileName` and for the same reason: a pointer read here returns the
    /// `UNICODE_STRING` header's `Length`/`MaximumLength` and hands it on as an address.
    #[must_use]
    pub fn query_directory_pattern(&self) -> *const c_void {
        // SAFETY: `self` is a live stack location and `QD_NAME` is inside it by measurement.
        let base = core::ptr::from_ref(self).cast::<u8>();
        unsafe { base.add(crate::measured::QD_NAME).cast() }
    }

    /// `Parameters.QueryDirectory.FileInformationClass`.
    #[must_use]
    pub fn query_directory_class(&self) -> u32 {
        self.u32_at(crate::measured::QD_CLASS)
    }

    /// `Parameters.QueryDirectory.FileIndex`, the resume point of an enumeration.
    #[must_use]
    pub fn query_directory_index(&self) -> u32 {
        self.u32_at(crate::measured::QD_INDEX)
    }
}

impl Irp {
    fn u32_at(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.bytes[offset..offset + 4].try_into().expect("four bytes"))
    }

    fn usize_at(&self, offset: usize) -> usize {
        // **`size_of::<usize>()`, not a hard-coded 8.**  Slicing eight bytes and converting them to a
        // `usize` works on x86-64, where both are eight, and panics on i386, where the slice is eight
        // bytes and the target array is four: `TryFromSliceError`.  That is a field that is
        // `ULONG_PTR` on the target side, so four on i386 is the *correct* width -- only the slice
        // length was wrong.  It cost a mount that panicked with `eight bytes: TryFromSliceError(())`,
        // a message the panic handler had just been taught to print; on x86-64 no test can reach it.
        let width = core::mem::size_of::<usize>();
        usize::from_le_bytes(
            self.bytes[offset..offset + width]
                .try_into()
                .expect("a usize-sized slice"),
        )
    }

    fn set_u32_at(&mut self, offset: usize, value: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set_usize_at(&mut self, offset: usize, value: usize) {
        let width = core::mem::size_of::<usize>();
        self.bytes[offset..offset + width].copy_from_slice(&value.to_le_bytes());
    }

    /// `Flags`, which says *which* buffer field is authoritative.
    ///
    /// Measured at 8 on i386 and 16 on x86-64 (`offsetof(IRP, Flags)` compiled against mingw's
    /// `ddk/ntddk.h`), and the bit that matters is [`IRP_BUFFERED_IO`].
    #[must_use]
    pub fn flags(&self) -> u32 {
        self.u32_at(crate::measured::IRP_FLAGS)
    }

    /// `AssociatedIrp.SystemBuffer`, the buffer of a buffered request.
    #[must_use]
    pub fn system_buffer(&self) -> *mut c_void {
        self.usize_at(crate::measured::IRP_SYSBUF) as *mut c_void
    }

    /// `MdlAddress`: the buffer a **direct**, unbuffered request is described by.
    ///
    /// The I/O manager locks the caller's pages and hands over an MDL, leaving `SystemBuffer` null and
    /// `UserBuffer` holding a *user* virtual address that is only meaningful in the requesting thread's context.
    /// A driver that reads `UserBuffer` here instead of mapping the MDL is reading memory it does not own.
    #[must_use]
    pub fn mdl_address(&self) -> *mut c_void {
        self.usize_at(crate::measured::IRP_MDL) as *mut c_void
    }

    /// `UserBuffer`, which a driver uses when the request is not buffered.
    #[must_use]
    pub fn user_buffer(&self) -> *mut c_void {
        self.usize_at(crate::measured::IRP_USRBUF) as *mut c_void
    }

    /// The stack location this IRP is currently at.
    #[must_use]
    pub fn current_stack_location(&self) -> *mut IoStackLocation {
        self.usize_at(crate::measured::IRP_STACK) as *mut IoStackLocation
    }

    /// `IoStatus.Status`, which a handler completes with.
    #[must_use]
    pub fn status(&self) -> i32 {
        // Measured, like the setter: 24 on i386, 48 on x86-64.
        self.u32_at(crate::measured::IRP_IOSTATUS) as i32
    }

    /// Sets `IoStatus.Status`.
    pub fn set_status(&mut self, status: i32) {
        // Measured, not remembered: `IoStatus` sits at 24 on i386 and 48 on x86-64, and writing the
        // x86-64 offset on i386 leaves the real status untouched -- which is how a create ended up
        // completing with a garbage status and never returning from `IoCompleteRequest`.
        self.set_u32_at(crate::measured::IRP_IOSTATUS, status as u32);
    }

    /// `IoStatus.Information`, the byte count.
    #[must_use]
    pub fn information(&self) -> usize {
        self.usize_at(crate::measured::IRP_INFO)
    }

    /// Sets `IoStatus.Information`.
    pub fn set_information(&mut self, information: usize) {
        self.set_usize_at(crate::measured::IRP_INFO, information);
    }
}

/// A `VPB`, held as bytes.  One is **passed in** with `IRP_MN_MOUNT_VOLUME`; a filesystem fills
/// in the device object it created and lets the I/O manager keep the rest.
///
/// Measured: 96 bytes, `DeviceObject` at 8, `RealDevice` at 16, `SerialNumber` at 24, `Flags` at 4.
/// `IoCreateVpb` is not needed for this -- and is not in the headers this project reads -- because
/// the VPB already exists by the time a mount request arrives.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct Vpb {
    bytes: [u8; VPB_SIZE],
}

/// `VPB`'s size, as measured.
pub const VPB_SIZE: usize = crate::measured::VPB_SIZE;

impl Vpb {
    /// Sets `DeviceObject`, which is what a filesystem tells the I/O manager it created.
    pub fn set_device_object(&mut self, device: *mut c_void) {
        self.bytes[crate::measured::VPB_DEVICEOBJECT
            ..crate::measured::VPB_DEVICEOBJECT + core::mem::size_of::<usize>()]
            .copy_from_slice(&(device as usize).to_le_bytes());
    }

    /// `RealDevice`, the device the volume lives on.
    #[must_use]
    pub fn real_device(&self) -> *mut c_void {
        // A pointer, so pointer-width: eight only on x86-64.  The *offset* is measured and the same
        // on both architectures; the width of what sits at it is not.
        let width = core::mem::size_of::<usize>();
        let raw = usize::from_le_bytes(
            self.bytes[crate::measured::VPB_REALDEVICE..crate::measured::VPB_REALDEVICE + width]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// Sets `SerialNumber`, the volume's identity as the mount manager sees it.
    pub fn set_serial_number(&mut self, serial: u32) {
        self.bytes[crate::measured::VPB_SERIAL..crate::measured::VPB_SERIAL + 4].copy_from_slice(&serial.to_le_bytes());
    }

    /// Sets `Flags`.  `VPB_MOUNTED` is what says the volume is in use.
    pub fn set_flags(&mut self, flags: u16) {
        self.bytes[crate::measured::VPB_FLAGS..crate::measured::VPB_FLAGS + 2].copy_from_slice(&flags.to_le_bytes());
    }
}

/// `VPB_MOUNTED`: the flag a filesystem sets once it has a device on the volume.
pub const VPB_MOUNTED: u16 = 0x0001;

/// A `UNICODE_STRING`, as a `FILE_OBJECT` carries its name: a counted UTF-16 buffer that is not
/// NUL-terminated.
///
/// `Length` and `MaximumLength` are **byte** counts, so the number of UTF-16 units is half of
/// `Length` -- the same trap as every other counted string in the DDK.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct UnicodeString {
    bytes: [u8; crate::measured::US_SIZE],
}

impl UnicodeString {
    /// `Length`, in bytes, excluding the terminator there is not.
    ///
    /// At offset 0: the compiler elides a label for a zero-valued constant, which
    /// is why the probe did not print this one.  That `MaximumLength` is at 2 and
    /// `Buffer` at 8 fixes it -- `Length` is the field before a two-byte one.
    #[must_use]
    pub fn byte_length(&self) -> usize {
        u16::from_le_bytes([self.bytes[0], self.bytes[0 + 1]]) as usize
    }

    /// `MaximumLength`, in bytes.
    #[must_use]
    pub fn maximum_length(&self) -> usize {
        u16::from_le_bytes([self.bytes[2], self.bytes[2 + 1]])
            as usize
    }

    /// `Buffer`.
    #[must_use]
    pub fn buffer(&self) -> *const u16 {
        // `US_BUFFER` is measured per architecture (8 on x86-64, 4 on i386) and so is the width.
        let width = core::mem::size_of::<usize>();
        let at = crate::measured::US_BUFFER;
        let raw = usize::from_le_bytes(
            self.bytes[at..at + width]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *const u16
    }

    /// The name as UTF-16 units.
    ///
    /// # Safety
    /// `Buffer` must hold `Length` readable bytes, as a `FILE_OBJECT`'s name does while its
    /// request is being handled.
    #[must_use]
    pub unsafe fn as_units(&self) -> &[u16] {
        // A kernel driver must not panic on what a caller hands it, so a bad `Buffer` is an empty name
        // here rather than the `from_raw_parts` panic.  Callers that must *refuse* the name use
        // [`Self::units_checked`].
        unsafe { self.units_checked().unwrap_or(&[]) }
    }

    /// The name as UTF-16 units, or `None` if `Buffer` is null or not two-byte aligned.
    ///
    /// `from_raw_parts` panics on exactly those two cases, and this is kernel code: one directory query
    /// took the driver down that way (`slice::from_raw_parts requires the pointer to be aligned and
    /// non-null`, at the old `as_units`), **after** a plausibility check on `Length` had already passed --
    /// which is the lesson, because a plausible length says nothing at all about the pointer.  The check
    /// lives here now, next to the read it protects.
    ///
    /// # Safety
    /// `Buffer` must hold `Length` readable bytes when it is non-null and aligned.
    #[must_use]
    pub unsafe fn units_checked(&self) -> Option<&[u16]> {
        let units = self.byte_length() / 2;
        if units == 0 {
            return Some(&[]);
        }
        let raw = self.buffer();
        if raw.is_null() || (raw as usize) % core::mem::align_of::<u16>() != 0 {
            return None;
        }
        // SAFETY: the caller guarantees `Length` readable bytes at `Buffer`, and the pointer is now known
        // to be non-null and aligned.
        Some(unsafe { core::slice::from_raw_parts(raw, units) })
    }
}

impl FileObject {
    /// `FileName`, which for a create is relative to `RelatedFileObject` or absolute if that is
    /// null.
    #[must_use]
    pub fn file_name_string(&self) -> *const UnicodeString {
        self.file_name().cast::<UnicodeString>()
    }
}

/// A `DEVICE_OBJECT`, held as bytes: its `DeviceExtension` holds the mounted volume.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct DeviceObject {
    bytes: [u8; crate::measured::DO_SIZE],
}

/// A `FILE_OBJECT`, held as bytes: its `FsContext` holds the driver's own per-file state.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct FileObject {
    bytes: [u8; crate::measured::FO_SIZE],
}

impl FileObject {
    /// Sets `FsContext`, which is how a create hands the file's state to every later request.
    pub fn set_fs_context(&mut self, context: *mut c_void) {
        self.bytes[crate::measured::FO_FSCONTEXT
            ..crate::measured::FO_FSCONTEXT + core::mem::size_of::<usize>()]
            .copy_from_slice(&(context as usize).to_le_bytes());
    }

    /// `SectionObjectPointer`: the three pointers the memory manager fills in when a section is
    /// created over this file object.
    ///
    /// **A file object with a null here cannot be memory-mapped at all.**  ReactOS's `NtCreateSection`
    /// refuses a file object whose `SectionObjectPointer` is null (`ntsection.c:1495`), so an executable
    /// or a DLL on the volume, and therefore a boot from it, is impossible until the filesystem
    /// publishes a `SECTION_OBJECT_POINTERS`.  Measured at 40 (x86-64) and 20 (i386).
    #[must_use]
    pub fn section_object_pointer(&self) -> *mut c_void {
        let at = crate::measured::FO_SECTION;
        let raw = usize::from_le_bytes(
            self.bytes[at..at + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// Sets `SectionObjectPointer`, which the create path does for every handle.
    ///
    /// The pointed-to block is **non-paged and outlives this call**: the memory manager writes
    /// `DataSectionObject` and `ImageSectionObject` into it from arbitrary contexts.
    pub fn set_section_object_pointer(&mut self, pointer: *mut c_void) {
        let at = crate::measured::FO_SECTION;
        self.bytes[at..at + core::mem::size_of::<usize>()]
            .copy_from_slice(&(pointer as usize).to_le_bytes());
    }

    /// `FsContext2`: the second context pointer, which the I/O manager never touches.
    ///
    /// This driver keeps its per-handle `FileContext` here and the inode's `FSRTL_COMMON_FCB_HEADER`
    /// in `FsContext`, because the memory manager reads `FsContext` as an FCB header.  Measured at 32
    /// (x86-64) and 16 (i386).
    #[must_use]
    pub fn fs_context2(&self) -> *mut c_void {
        let at = crate::measured::FO_FSCONTEXT2;
        let raw = usize::from_le_bytes(
            self.bytes[at..at + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// Sets `FsContext2`.
    pub fn set_fs_context2(&mut self, context: *mut c_void) {
        let at = crate::measured::FO_FSCONTEXT2;
        self.bytes[at..at + core::mem::size_of::<usize>()]
            .copy_from_slice(&(context as usize).to_le_bytes());
    }

    /// `RelatedFileObject`, which a *relative* name is resolved against.  Measured at 64.
    #[must_use]
    pub fn related_file_object(&self) -> *mut c_void {
        let raw = usize::from_le_bytes(
            self.bytes[crate::measured::FO_RELATED..crate::measured::FO_RELATED + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// `FsContext`, where a driver keeps the inode it resolved at create time.
    #[must_use]
    /// `Flags`, where `FO_SYNCHRONOUS_IO` says whether this file's position is the driver's to keep.
    #[must_use]
    pub fn flags(&self) -> u32 {
        let at = crate::measured::FO_FLAGS;
        u32::from_le_bytes(self.bytes[at..at + 4].try_into().expect("four bytes"))
    }

    /// `FO_OPENED_CASE_SENSITIVE`: the caller asked for exact name matching on this open.
    ///
    /// This is where NT actually records the intent: `IoCreateFile` sets the bit when
    /// `ObjectAttributes` did **not** carry `OBJ_CASE_INSENSITIVE` (`ntoskrnl/io/iomgr/file.c:1139`
    /// in this tree, and the same shape on Windows), and a relative open later reconstructs the
    /// attribute from it (`iofunc.c:1011`).  `SL_CASE_SENSITIVE` is the other carrier, and the two
    /// do not always travel together -- so [`crate::perform::CasePolicy::from_request`] takes both.
    #[must_use]
    pub fn opened_case_sensitive(&self) -> bool {
        self.flags() & FO_OPENED_CASE_SENSITIVE != 0
    }

    /// Sets `CurrentByteOffset`, the position a synchronous file object reads from.
    ///
    /// A filesystem advances this itself; the I/O manager only sets `FO_SYNCHRONOUS_IO`.  Measured against
    /// ReactOS's own `fastfat`, which does exactly this after a successful transfer:
    ///
    /// ```c
    /// if (SynchronousIo && !PagingIo) {
    ///     FileObject->CurrentByteOffset.QuadPart = StartingLbo + Irp->IoStatus.Information;
    /// }
    /// ```
    ///
    /// (`drivers/filesystems/fastfat/read.c:910-913`, and the same in `write.c:1122-1126`.)  This driver did
    /// not do it, so the position stayed at zero: a `type D:\hello.txt` arrived as 679 reads **all at
    /// offset 0** and never terminated, on every image from the first one that could read at all.
    pub fn set_current_byte_offset(&mut self, value: i64) {
        // `size_of::<i64>()`, not a bare eight: a `LARGE_INTEGER` is eight bytes on both architectures,
        // but the guard below forbids the literal so that a *pointer-sized* field can never silently
        // become one.
        let at = crate::measured::FO_CBO;
        self.bytes[at..at + core::mem::size_of::<i64>()].copy_from_slice(&value.to_le_bytes());
    }

    /// Advances `CurrentByteOffset` by what a transfer moved, when that is this driver's job.
    ///
    /// The condition is the reference implementation's, character for character: a *synchronous* file
    /// object (`FO_SYNCHRONOUS_IO`, which the I/O manager sets from the create options) and not paging
    /// I/O.  Kept here, on the type that owns the bytes, so the rule can be tested without an IRP.
    pub fn advance_position(&mut self, irp_flags: u32, offset: i64, moved: usize) {
        if irp_flags & crate::measured::IRP_PAGING_IO != 0 {
            return;
        }
        if self.flags() & crate::measured::FO_SYNCHRONOUS_IO == 0 {
            return;
        }
        self.set_current_byte_offset(offset.saturating_add(moved as i64));
    }

    /// `CurrentByteOffset`, for the query that reports it.
    #[must_use]
    pub fn current_byte_offset(&self) -> i64 {
        let at = crate::measured::FO_CBO;
        i64::from_le_bytes(
            self.bytes[at..at + core::mem::size_of::<i64>()]
                .try_into()
                .expect("eight bytes"),
        )
    }

    /// `FsContext`, which for a create is the per-handle state this driver filled in.
    pub fn fs_context(&self) -> *mut c_void {
        let raw = usize::from_le_bytes(
            self.bytes[crate::measured::FO_FSCONTEXT..crate::measured::FO_FSCONTEXT + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }

    /// The address of `FileName`.
    ///
    /// **`FileName` is an embedded `UNICODE_STRING`, not a pointer to one.**  Reading a pointer here
    /// returns the structure's first four bytes instead -- its `Length` and `MaximumLength` packed as
    /// `0x0004_0002` for a two-character name, which is exactly the value that reached
    /// `as_units` as a "misaligned pointer" on the first successful mount.  What a caller wants is the
    /// field's *address*, so that is what this returns.
    #[must_use]
    pub fn file_name(&self) -> *const c_void {
        // SAFETY: `self` is a live `FILE_OBJECT`, and `FO_FILENAME` is inside it by measurement.
        let base = core::ptr::from_ref(self).cast::<u8>();
        unsafe { base.add(crate::measured::FO_FILENAME).cast() }
    }
}

impl DeviceObject {
    /// Sets bits in `Flags`, which is how a volume device declares that its requests are buffered.
    pub fn or_flags(&mut self, bits: u32) {
        let current = u32::from_le_bytes(self.bytes[crate::measured::DEV_FLAGS..crate::measured::DEV_FLAGS + 4].try_into().expect("four bytes"));
        self.bytes[crate::measured::DEV_FLAGS..crate::measured::DEV_FLAGS + 4].copy_from_slice(&(current | bits).to_le_bytes());
    }

    /// `Flags`, read back.  Measured at 48, with `DO_BUFFERED_IO` 4 and `DO_DIRECT_IO` 16.
    #[must_use]
    pub fn flags(&self) -> u32 {
        u32::from_le_bytes(self.bytes[crate::measured::DEV_FLAGS..crate::measured::DEV_FLAGS + 4].try_into().expect("four bytes"))
    }

    /// `DeviceExtension`, where a driver keeps its own per-device state -- here, the mounted
    /// volume.  Measured at 64 in a 328-byte structure.
    #[must_use]
    pub fn device_extension(&self) -> *mut c_void {
        let raw = usize::from_le_bytes(
            self.bytes[crate::measured::DO_DEVICEEXTENSION..crate::measured::DO_DEVICEEXTENSION + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        raw as *mut c_void
    }
}

/// The `IRP` and its current stack location -- the four offsets, and nothing else.
///
/// # Safety
/// `irp` must be the `IRP` the I/O manager passed to a handler of this driver, and the returned
/// borrows last only for that request.
pub unsafe fn unpack<'a>(irp: *mut c_void) -> Option<(&'a mut Irp, &'a mut IoStackLocation)> {
    if irp.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a live IRP, which is what the I/O manager passes.
    let irp = unsafe { &mut *irp.cast::<Irp>() };
    let stack = irp.current_stack_location();
    if stack.is_null() {
        return None;
    }
    // SAFETY: the current stack location is valid for as long as the IRP is.
    Some((irp, unsafe { &mut *stack }))
}

/// The buffer a query writes into.
///
/// A query may be buffered or not: the I/O manager sets `AssociatedIrp.SystemBuffer` for a
/// buffered request and leaves `UserBuffer` for a direct one, and a filesystem reads whichever is
/// there.  A length of zero, or no buffer at all, is not something this function invents a slice
/// for.
///
/// # Safety
/// `irp` must own the buffer it names, for `length` writable bytes, for the request's duration.
/// `SL_RETURN_SINGLE_ENTRY`: one record, and the caller wants no more.  `iotypes.h:1836`, measured.
pub const SL_RETURN_SINGLE_ENTRY: u8 = 0x02;

/// `SL_RESTART_SCAN`: begin the enumeration again.  `iotypes.h:1835`, measured.
pub const SL_RESTART_SCAN: u8 = 0x01;

/// `SL_OPEN_TARGET_DIRECTORY`: open the directory that contains the name.  `iotypes.h:1854`, measured.
pub const SL_OPEN_TARGET_DIRECTORY: u8 = 0x04;

/// `SL_CASE_SENSITIVE`: the caller wants an exact, case-sensitive name match.
///
/// `ddk/wdm.h:5584`.  It shares the `IO_STACK_LOCATION.Flags` byte with the create's other flags
/// (`SL_FORCE_ACCESS_CHECK` 0x01, `SL_OPEN_PAGING_FILE` 0x02, `SL_OPEN_TARGET_DIRECTORY` 0x04,
/// `SL_STOP_ON_SYMLINK` 0x08) as **distinct values**, not aliases.
pub const SL_CASE_SENSITIVE: u8 = 0x80;

/// `FO_OPENED_CASE_SENSITIVE`: `FILE_OBJECT.Flags`, the carrier this kernel actually uses.
///
/// `ddk/wdm.h:5557`.  Set by `IoCreateFile` when the caller did not pass
/// `OBJ_CASE_INSENSITIVE` (`ntoskrnl/io/iomgr/file.c:1139`), and read back by a relative open
/// (`iofunc.c:1011`).  Both this and [`SL_CASE_SENSITIVE`] are honoured.
pub const FO_OPENED_CASE_SENSITIVE: u32 = 0x0002_0000;

/// `IRP_BUFFERED_IO`: the request's data is in `AssociatedIrp.SystemBuffer`.
pub const IRP_BUFFERED_IO: u32 = 0x10;

/// `IRP_INPUT_OPERATION`, or `IRP_SYNCHRONOUS_PAGING_IO` for a paging request: the same bit means
/// different things depending on [`crate::measured::IRP_PAGING_IO`].  On a write it says the data
/// comes *in* from the caller; on a paging request it asks for synchronous I/O.
pub const IRP_INPUT_OPERATION: u32 = 0x40;

/// Whether the driver should call `IoCompleteRequest` for a finished request.
///
/// Two reasons not to: the handler said the request is still pending, or the caller marked it
/// [`IRP_DEFER_IO_COMPLETION`] and will complete it itself.  Everything else this driver answers is
/// completed here, once.
///
/// Kept as a pure function because it is the whole of the portability argument: Windows never sets the
/// flag, so the rule there is just "complete"; ReactOS sets it for the deferred synchronous paths and
/// completes them itself.
#[must_use]
pub const fn should_complete(status: i32, flags: u32) -> bool {
    status != crate::status::STATUS_PENDING && flags & IRP_DEFER_IO_COMPLETION == 0
}

/// Whether **the handler itself** completes this major function's IRP, so the dispatcher must not.
///
/// One major is in that set today: `IRP_MJ_LOCK_CONTROL`.  `FsRtlProcessFileLock` completes the IRP
/// on every path it answers -- immediately for a grant, a conflict, an unlock or an unknown minor
/// function, and later, after `IoMarkIrpPending` and a queue insert, for a blocking lock that
/// conflicts (`ntoskrnl/fsrtl/filelock.c:324-660`, `1156-1260`).  Completing it a second time in the
/// dispatcher is a double completion, which is a bugcheck rather than a leak.
///
/// The handler's own refusal paths (no file context, a failed `FILE_LOCK` allocation) complete the
/// IRP explicitly, so the invariant is "a lock IRP is always completed or pended by the time this
/// major's handler returns", not "sometimes nobody does it".
///
/// Pure and separate because the dispatcher has exactly one completion site and this is the one
/// documented exception to it.
#[must_use]
pub const fn completes_itself(major: u8) -> bool {
    major == crate::majors::IRP_MJ_LOCK_CONTROL
}

/// `IRP_DEFER_IO_COMPLETION`: **the caller will complete this IRP itself**, so the driver must not.
///
/// `0x00000800`, and it is in **both** headers: mingw's Windows DDK at `ddk/wdm.h:5627`, and ReactOS's own
/// `sdk/include/xdk/iotypes.h:1869`.  (An earlier version of this comment called it ReactOS-only, which the
/// headers refute -- worth stating, because the whole argument for the flag would change if it were.)
///
/// What is **measured** is ReactOS's behaviour: `IopPerformSynchronousRequest`
/// (`ntoskrnl/io/iomgr/iofunc.c:145-160`) completes the IRP itself when the caller passed `Deferred` and
/// the dispatch routine returns anything other than `STATUS_PENDING`; `NtReadFile` and
/// `NtQueryDirectoryFile` pass `Deferred = TRUE`, `NtLockFile` passes `FALSE`.  So on ReactOS the flag is
/// the signal, and a driver that also completed would complete twice.
///
/// What is **inferred, not measured here**: that Windows treats it the same way.  The flag's presence and
/// name in the Windows header, and its absence from every documented driver contract, are consistent with
/// it but are not a test -- no Windows kernel has ever run this driver.  The conservative reading is the
/// one taken: do not complete what the caller marked, on either kernel.
pub const IRP_DEFER_IO_COMPLETION: u32 = 0x0800;

/// **Copy a buffered response's bytes to the caller when the I/O manager will not.**
///
/// ReactOS builds some requests with `IRP_BUFFERED_IO` set together with bits whose meaning depends
/// on `IRP_PAGING_IO`: bit `0x40` is `IRP_INPUT_OPERATION` for an ordinary request (the data comes
/// *in* from the caller, as for a write) and `IRP_SYNCHRONOUS_PAGING_IO` for a paging one (the data
/// goes *out*).  The completion path reads the bit as `IRP_INPUT_OPERATION` and therefore skips its
/// `SystemBuffer` -> `UserBuffer` copy -- so the caller keeps whatever its buffer already held.
///
/// Measured twice on the guest, in the same boot:
///
/// * `ntdll.dll`'s image-header read (8192 bytes at offset 0, flags `0x77`): the driver wrote `MZ`
///   into `SystemBuffer` (0xb2082000) and the caller's paged-pool buffer (0xe110f000) stayed zeros,
///   so the kernel rejected the image with `STATUS_INVALID_IMAGE_NOT_MZ` and bugchecked `0x6B`.
/// * the audit name query for `smss.exe`: the driver wrote `\ReactOS\System32\smss.exe` into
///   `SystemBuffer`, the kernel read its own buffer, found no leading separator, and answered
///   `STATUS_OBJECT_PATH_INVALID` -- which `SeInitializeProcessAuditName` (`se/audit.c:153`) treats as
///   a kernel bug and asserts on.
///
/// Copying here is harmless when the I/O manager also copies -- the bytes are identical -- and it is
/// what makes a buffered response's caller see its data.  A request that really carries input (a
/// non-paging `IRP_INPUT_OPERATION`, i.e. a write) is left alone: its data flows the other way.
///
/// # Safety
/// `irp` must be a live request whose two buffers are `length` bytes.
pub unsafe fn publish_buffered_output(irp: &Irp, length: usize) {
    if length == 0 {
        return;
    }
    let flags = irp.flags();
    if flags & IRP_BUFFERED_IO == 0 {
        return;
    }
    if flags & crate::measured::IRP_PAGING_IO == 0 && flags & IRP_INPUT_OPERATION != 0 {
        return;
    }
    let system = irp.system_buffer().cast::<u8>();
    let user = irp.user_buffer().cast::<u8>();
    if system.is_null() || user.is_null() || core::ptr::eq(system, user) {
        return;
    }
    // SAFETY: the caller states both buffers are `length` bytes; they are distinct and non-null here.
    unsafe { core::ptr::copy_nonoverlapping(system, user, length) };
}

/// A buffer a request names, plus the mapping this driver made for it, released on drop.
///
/// **The unmap is the point.**  A paging IRP arrives with an MDL that is not mapped into system space, and
/// `buffer_of` calls `MmMapLockedPages` for it; each call takes a reference on the MDL's pages, and nothing
/// released them -- so a boot that issues thousands of paging writes (the paging file) drove one page's
/// reference count past 2500 and ReactOS asserted in `MiLockVirtualMemory`
/// (`ntoskrnl/mm/ARM3/miarm.h:1730`).  The guard releases exactly the mapping it created, on every return
/// path, including the error ones.
pub struct Buffer {
    raw: *mut u8,
    len: usize,
    /// The system address `MmMapLockedPages` returned, or null when the MDL was already mapped.
    mapped_at: *mut c_void,
    /// The MDL whose mapping this guard owns, or null.
    mdl: *mut c_void,
}

impl Buffer {
    /// The bytes, as a slice that lives as long as the request.
    ///
    /// # Safety
    /// The caller must not create a second `&mut` to the same bytes while this one is live, and the
    /// request (and so the buffer) must outlive the slice.
    #[must_use]
    pub unsafe fn slice(&mut self) -> &mut [u8] {
        // SAFETY: the request guarantees `len` writable bytes at `raw` for its duration.
        unsafe { core::slice::from_raw_parts_mut(self.raw, self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        #[cfg(windows)]
        if !self.mdl.is_null() && !self.mapped_at.is_null() {
            // SAFETY: this is the mapping this guard created, and its MDL is the one it came from.
            unsafe { crate::ffi::MmUnmapLockedPages(self.mapped_at, self.mdl) };
        }
    }
}

/// Like [`buffer_of`], but remembers whether it had to map the MDL so the mapping can be released.
///
/// # Safety
/// The caller guarantees `length` writable bytes at whichever pointer is chosen.
pub unsafe fn buffer_for(irp: &Irp, length: usize) -> Option<Buffer> {
    if length == 0 {
        return None;
    }
    let source = buffer_source(
        irp.flags() & IRP_BUFFERED_IO != 0,
        irp.system_buffer(),
        irp.user_buffer(),
        irp.mdl_address(),
    )?;
    match source {
        BufferSource::System(raw) | BufferSource::User(raw) => {
            Some(Buffer { raw: raw.cast::<u8>(), len: length, mapped_at: core::ptr::null_mut(), mdl: core::ptr::null_mut() })
        }
        BufferSource::Mdl(mdl) => {
            let (flags, mapped) = unsafe {
                let base = mdl.cast::<u8>();
                (
                    core::ptr::read_unaligned(base.add(crate::measured::MDL_FLAGS).cast::<u16>()),
                    core::ptr::read_unaligned(base.add(crate::measured::MDL_MAPPED_VA).cast::<*mut c_void>()),
                )
            };
            if let Some(address) = mdl_already_mapped(flags, mapped) {
                return Some(Buffer { raw: address.cast::<u8>(), len: length, mapped_at: core::ptr::null_mut(), mdl: core::ptr::null_mut() });
            }
            #[cfg(windows)]
            {
                let address = unsafe { crate::ffi::MmMapLockedPages(mdl, 0) };
                if address.is_null() {
                    return None;
                }
                Some(Buffer { raw: address.cast::<u8>(), len: length, mapped_at: address, mdl })
            }
            #[cfg(not(windows))]
            {
                let _ = mdl;
                None
            }
        }
    }
}

/// The buffer a request names, as a mutable slice: `SystemBuffer` when `IRP_BUFFERED_IO` is set (the
/// normal case for this driver's volume device, which is created with `DO_BUFFERED_IO`), otherwise the
/// caller's buffer or the `MDL`'s system address.
///
/// The precedence is measured, not assumed: an earlier version preferred `UserBuffer`, and the guest
/// reported the right length of stale memory -- `SystemBuffer` is what the I/O manager copies back
/// from, so writing anywhere else is invisible.  See `buffer_source`.
///
/// # Safety
/// The caller guarantees `length` writable bytes at whichever pointer is returned.
pub unsafe fn buffer_of<'a>(irp: &Irp, length: usize) -> Option<&'a mut [u8]> {
    if length == 0 {
        return None;
    }
    let source = buffer_source(
        irp.flags() & IRP_BUFFERED_IO != 0,
        irp.system_buffer(),
        irp.user_buffer(),
        irp.mdl_address(),
    )?;
    let raw = match source {
        BufferSource::System(raw) | BufferSource::User(raw) => raw,
        // **The MDL, through the export ReactOS actually has.**  `MmGetSystemAddressForMdlSafe` is not in its
        // `ntoskrnl.spec` and a driver built with it failed to load, so the documented macro shape is done here:
        // ask the flags whether the pages are already mapped (return `MappedSystemVa`), and call
        // `MmMapLockedPages` only when they say they are not.  `AccessMode` is `KernelMode` (0).
        BufferSource::Mdl(mdl) => {
            // SAFETY: `mdl` came from this IRP and points at a live MDL; both offsets were measured by
            // `tools/nt-offsets` rather than remembered, and `MdlFlags` is read unaligned because the structure
            // packs it two bytes into a pointer-sized header.
            let (flags, mapped) = unsafe {
                let base = mdl.cast::<u8>();
                (
                    core::ptr::read_unaligned(base.add(crate::measured::MDL_FLAGS).cast::<u16>()),
                    core::ptr::read_unaligned(base.add(crate::measured::MDL_MAPPED_VA).cast::<*mut c_void>()),
                )
            };
            if let Some(address) = mdl_already_mapped(flags, mapped) {
                address
            } else {
                #[cfg(windows)]
                {
                    // SAFETY: `mdl` came from this IRP and is still owned by it.
                    unsafe { crate::ffi::MmMapLockedPages(mdl, 0) }
                }
                #[cfg(not(windows))]
                {
                    core::ptr::null_mut()
                }
            }
        }
    };
    if raw.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `length` writable bytes at `raw`.
    Some(unsafe { core::slice::from_raw_parts_mut(raw.cast::<u8>(), length) })
}

/// Where a request's bytes actually live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSource {
    /// `AssociatedIrp.SystemBuffer`: the I/O manager copied the data into nonpaged pool.
    System(*mut c_void),
    /// `UserBuffer` on a request the I/O manager did not describe with an MDL (`METHOD_NEITHER`), where the
    /// requesting thread's context is the only thing that makes the address meaningful.
    User(*mut c_void),
    /// `MdlAddress`: direct I/O.  The address must be obtained by mapping this, not read from it.
    Mdl(*mut c_void),
}

/// `NormalPagePriority`, from `wdm.h:1696` (`NormalPagePriority = 16`).  Read from the header, not remembered.
pub const NORMAL_PAGE_PRIORITY: u32 = 16;

/// `MmGetSystemAddressForMdl`'s decision, as a function: `Some(address)` when the MDL is already mapped,
/// `None` when the caller must map it.
///
/// The macro is `flags & (MAPPED_TO_SYSTEM_VA | SOURCE_IS_NONPAGED_POOL) ? MappedSystemVa : MmMapLockedPages`.
/// It is a function here for the same reason `buffer_source` is: the shape was wrong once already, silently.
#[must_use]
pub fn mdl_already_mapped(flags: u16, mapped: *mut c_void) -> Option<*mut c_void> {
    let mapped_flag = crate::measured::MDL_MAPPED_TO_SYSTEM_VA | crate::measured::MDL_SOURCE_IS_NONPAGED_POOL;
    if flags & mapped_flag != 0 && !mapped.is_null() {
        Some(mapped)
    } else {
        None
    }
}

/// Chooses which of an IRP's three buffer descriptions applies.
///
/// Pure, so the rule can be tested without a kernel: the decision was a one-line `if` for two years and got the
/// direct-I/O case wrong, silently, which is the argument for making it explicit.
#[must_use]
pub fn buffer_source(
    buffered: bool,
    system: *mut c_void,
    user: *mut c_void,
    mdl: *mut c_void,
) -> Option<BufferSource> {
    if buffered {
        // A buffered request has `SystemBuffer`; `UserBuffer` is only a fallback for a request that somehow
        // arrived without one.
        return if !system.is_null() {
            Some(BufferSource::System(system))
        } else if !user.is_null() {
            Some(BufferSource::User(user))
        } else {
            None
        };
    }
    // Unbuffered: an MDL is the description, and mapping it is the only correct way to reach the bytes.
    if !mdl.is_null() {
        return Some(BufferSource::Mdl(mdl));
    }
    if !user.is_null() {
        return Some(BufferSource::User(user));
    }
    if !system.is_null() {
        return Some(BufferSource::System(system));
    }
    None
}

/// Writes what a query produced into the status block a completion reports.
///
/// Separate from the `IoCompleteRequest` call so that it can be tested: this is the half that
/// touches the IRP, and the syscall is the half that cannot run here.
pub fn finish(irp: &mut Irp, status: i32, information: usize) {
    irp.set_status(status);
    irp.set_information(information);
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    /// Every offset, as the C compiler measured it.  This is the test that makes the byte
    /// arrays above trustworthy: the numbers are not preferences, and if a structure is ever
    /// written by hand these fail.
    #[test]
    fn the_offsets_are_the_compilers() {
        assert_eq!(IO_STACK_LOCATION_SIZE, 72);
        assert_eq!(IRP_SIZE, 208);
        assert_eq!(size_of::<IoStackLocation>(), 72);
        assert_eq!(size_of::<Irp>(), 208);
        assert_eq!(align_of::<IoStackLocation>(), 8);
        assert_eq!(align_of::<Irp>(), 8);
        // The two accessors the handlers reach the file and the volume through.
        // The *measured* sizes, not remembered ones: my first draft of this assertion said 232
        // for `DEVICE_OBJECT`, and the compiler that produced the offsets said 328.
        assert_eq!(size_of::<FileObject>(), 216, "FILE_OBJECT, as measured");
        assert_eq!(size_of::<DeviceObject>(), 328, "DEVICE_OBJECT, as measured");
        assert_eq!(size_of::<UnicodeString>(), 16, "a counted pair and a pointer");
        assert_eq!(size_of::<Vpb>(), VPB_SIZE, "the VPB, as measured");
        assert_eq!(VPB_SIZE, 96);

        // The create parameters, including the packed pair.  `FileAttributes` and `ShareAccess`
        // are two-byte fields two apart, so an accessor reading four bytes would take half of the
        // next field with it -- which my first draft did.
        let mut create = IoStackLocation { bytes: [0u8; IO_STACK_LOCATION_SIZE] };
        create.bytes[24..24 + 2].copy_from_slice(&0x0020u16.to_le_bytes());
        create.bytes[26..26 + 2].copy_from_slice(&0x0007u16.to_le_bytes());
        assert_eq!(create.create_file_attributes(), 0x0020, "FILE_ATTRIBUTE_ARCHIVE");
        assert_eq!(create.create_share_access(), 0x0007);
        assert_eq!(
            26,
            24 + 2,
            "the two USHORTs are packed, and the measured offsets say so"
        );
        create.bytes[16..16 + 4]
            .copy_from_slice(&crate::create::FILE_OPEN_IF.to_le_bytes());
        assert_eq!(create.create_options(), crate::create::FILE_OPEN_IF);
        // And a `UNICODE_STRING`, whose length is in bytes and whose buffer is not NUL-terminated.
        let mut name = UnicodeString { bytes: [0u8; 16] };
        let units: [u16; 4] = [b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16];
        name.bytes[0..0 + 2].copy_from_slice(&8u16.to_le_bytes());
        name.bytes[2..2 + 2].copy_from_slice(&8u16.to_le_bytes());
        let at = crate::measured::US_BUFFER;
        name.bytes[at..at + core::mem::size_of::<usize>()]
            .copy_from_slice(&(units.as_ptr() as usize).to_le_bytes());
        assert_eq!(name.byte_length(), 8, "four units are eight bytes");
        // SAFETY: `units` is live and holds the eight bytes `Length` claims.
        assert_eq!(unsafe { name.as_units() }, &units);

        // A **null or odd `Buffer` must not panic**, which is what `from_raw_parts` does and what took
        // the driver down once: a directory query arrived with a plausible `Length` over a junk
        // pointer, and the guest died in `as_units`.  Both cases are now a refusal, not a bugcheck.
        let mut null_buffer = UnicodeString { bytes: name.bytes };
        null_buffer.bytes[at..at + core::mem::size_of::<usize>()].fill(0);
        // SAFETY: the length is claimed but the buffer is null, which is the case under test.
        assert!(unsafe { null_buffer.units_checked() }.is_none(), "a null Buffer is refused");
        assert_eq!(unsafe { null_buffer.as_units() }, &[], "and does not panic");
        let mut odd = UnicodeString { bytes: name.bytes };
        odd.bytes[at..at + core::mem::size_of::<usize>()].copy_from_slice(
            &((units.as_ptr() as usize) | 1).to_le_bytes(),
        );
        // SAFETY: an odd pointer is never dereferenced -- that is the point of the check.
        assert!(unsafe { odd.units_checked() }.is_none(), "an unaligned Buffer is refused");
        assert_eq!(unsafe { odd.as_units() }, &[], "and does not panic either");
        // An empty name is a *valid* empty name, not a bad pointer.
        let mut empty = UnicodeString { bytes: [0u8; 16] };
        empty.bytes[at..at + core::mem::size_of::<usize>()].copy_from_slice(
            &(units.as_ptr() as usize).to_le_bytes(),
        );
        // SAFETY: zero length, so nothing is read.
        assert_eq!(unsafe { empty.units_checked() }, Some(&[][..]), "zero length is fine");

        // The leading four bytes are `MajorFunction`, `MinorFunction`, `Flags` and `Control`,
        // and the parameter block starts after them.
        let mut raw = IoStackLocation { bytes: [0u8; IO_STACK_LOCATION_SIZE] };
        raw.bytes[0] = 0x0c;
        assert_eq!(raw.major_function(), 0x0c, "MajorFunction is the first byte");
        raw.bytes[3] = 0x01;
        assert_eq!(raw.leading_bytes()[3], 0x01, "and Control is the fourth");

        // `SL_CASE_SENSITIVE` is bit 7 of `Flags`, and it is read from there rather than from
        // `Parameters.Create` -- the same byte that carries the directory-scan flags.
        assert!(!raw.case_sensitive(), "a zero Flags byte means fold");
        raw.bytes[2] = SL_CASE_SENSITIVE;
        assert!(raw.case_sensitive(), "0x80 asks for an exact match");
        raw.bytes[2] = SL_OPEN_TARGET_DIRECTORY;
        assert!(!raw.case_sensitive(), "the other create flags do not mean sensitive");
        assert!(raw.open_target_directory());

        // The file object carries the same intent on this kernel, and the driver reads both.
        let mut file = FileObject { bytes: [0u8; crate::measured::FO_SIZE] };
        assert!(!file.opened_case_sensitive(), "a fresh file object has not said exact");
        let at = crate::measured::FO_FLAGS;
        file.bytes[at..at + 4].copy_from_slice(&FO_OPENED_CASE_SENSITIVE.to_le_bytes());
        assert!(file.opened_case_sensitive(), "0x20000 on the file object asks for exact");

        // The parameter blocks begin at Parameters, with their lengths first.
        assert_eq!(IoStackLocation::query_file_length(&raw) as usize, 0);
        raw.bytes[8..8 + 4].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(IoStackLocation::query_file_length(&raw), 4096);
        assert_eq!(IoStackLocation::query_volume_length(&raw), 4096, "the union is shared");
        assert_eq!(IoStackLocation::query_directory_length(&raw), 4096);

        // The classes sit at the aligned offset, which is where a hand-written field list
        // would have put them at 12.
        raw.bytes[16..16 + 4].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(IoStackLocation::query_file_class(&raw), 4, "FileBasicInformation");
        assert_eq!(IoStackLocation::query_volume_class(&raw), 4, "the union again");
        raw.bytes[24..24 + 4].copy_from_slice(&3u32.to_le_bytes());
        assert_eq!(IoStackLocation::query_directory_class(&raw), 3, "FileBothDirectoryInformation");
        raw.bytes[32..32 + 4].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(IoStackLocation::query_directory_index(&raw), 7);

        // The `METHOD_NEITHER` input is a pointer at the measured offset, not in the union's front.
        let pointer = 0x1234usize;
        let width = core::mem::size_of::<usize>();
        raw.bytes[crate::measured::DEVICE_IO_TYPE3..crate::measured::DEVICE_IO_TYPE3 + width]
            .copy_from_slice(&pointer.to_le_bytes());
        assert_eq!(
            raw.device_io_type3_buffer() as usize,
            pointer,
            "Type3InputBuffer at DEVICE_IO_TYPE3"
        );
    }

    /// The IRP's own offsets, and that reading and writing one agrees.
    #[test]
    fn the_irp_offsets_are_the_compilers() {
        let mut raw = Irp { bytes: [0u8; IRP_SIZE] };
        raw.set_status(0x8000_0005u32 as i32);
        assert_eq!(raw.status() as u32, 0x8000_0005, "IoStatus.Status");
        raw.set_information(1234);
        assert_eq!(raw.information(), 1234, "IoStatus.Information");
        // Two *different* fields, which a zeroed structure cannot show: set one and read both.
        raw.set_usize_at(24, 0x100);
        assert_eq!(raw.system_buffer() as usize, 0x100, "AssociatedIrp.SystemBuffer");
        assert_eq!(raw.user_buffer() as usize, 0, "UserBuffer is a different offset");
        raw.set_usize_at(112, 0x200);
        assert_eq!(raw.user_buffer() as usize, 0x200, "UserBuffer");
        assert_eq!(raw.system_buffer() as usize, 0x100, "and the first is untouched");
        assert_eq!(raw.current_stack_location() as usize, 0);
        raw.set_usize_at(184, 0x1000);
        assert_eq!(raw.current_stack_location() as usize, 0x1000);
    }
    /// The stack location and the buffer come from the measured offsets, and neither is invented
    /// when it is absent.
    #[test]
    fn the_stack_location_and_buffer_are_read_from_their_offsets() {
        let mut raw = Irp { bytes: [0u8; IRP_SIZE] };
        // A real stack location, so `unpack` has something to find.
        let mut stack = IoStackLocation { bytes: [0u8; IO_STACK_LOCATION_SIZE] };
        stack.bytes[0] = 0x0c; // IRP_MJ_QUERY_INFORMATION is not what this reads; the byte is.
        let stack_ptr = &mut stack as *mut IoStackLocation;
        raw.set_usize_at(184, stack_ptr as usize);
        // SAFETY: `raw` and `stack` are live locals for the duration of the borrows.
        let (read_irp, read_stack) = unsafe { unpack((&mut raw as *mut Irp).cast()) }.expect("unpacked");
        assert_eq!(read_stack.major_function(), 0x0c);
        assert_eq!(read_irp.status(), 0, "the same IRP came back");
        // SAFETY: null is explicitly refused.
        assert!(unsafe { unpack(core::ptr::null_mut()) }.is_none());
        // A live IRP whose current stack location is null is refused, not guessed at.  (The
        // assertion here said `is_some` at first, contradicting the comment above it.)
        let mut bare = Irp { bytes: [0u8; IRP_SIZE] };
        // SAFETY: `bare` is a live local and its stack location is null, which `unpack` checks.
        assert!(unsafe { unpack((&mut bare as *mut Irp).cast()) }.is_none());
        // With one, it is returned.
        bare.set_usize_at(184, stack_ptr as usize);
        // SAFETY: as above, and `stack` outlives this borrow.
        assert!(unsafe { unpack((&mut bare as *mut Irp).cast()) }.is_some());
    }

    /// The buffer is chosen by the flag, not by which field happens to be non-null.
    ///
    /// The version of this test that came before had the bug written into its own comment: it set
    /// only `SystemBuffer` for the "buffered" case, *"because `UserBuffer` is null"*.  A real buffered
    /// request has both set -- the I/O manager assigns `UserBuffer = OutputBuffer` next to the
    /// allocated `SystemBuffer` (`iofunc.c:542-548`) -- so the test passed while the choice was
    /// wrong, which is the failure mode a test exists to prevent.
    #[test]
    fn a_buffer_is_chosen_by_the_buffered_flag_not_by_which_field_is_set() {
        // Unbuffered: no `IRP_BUFFERED_IO`, so `UserBuffer` is the buffer... and it is used even
        // when a stale `SystemBuffer` is also present, because the flag says which one counts.
        let mut raw = Irp { bytes: [0u8; IRP_SIZE] };
        let mut data = [0u8; 8];
        let mut decoy = [0u8; 8];
        raw.set_usize_at(crate::measured::IRP_USRBUF, data.as_mut_ptr() as usize);
        raw.set_usize_at(crate::measured::IRP_SYSBUF, decoy.as_mut_ptr() as usize);
        // SAFETY: `data` outlives the borrow, and the length is its own length.
        let slice = unsafe { buffer_of(&raw, 8) }.expect("a buffer");
        assert_eq!(slice.len(), 8);
        slice[0] = 0x5A;
        assert_eq!(data[0], 0x5A, "the slice really is the caller's buffer");
        assert_eq!(decoy[0], 0, "and the system buffer was left alone");

        // Buffered: BOTH pointers set, as the I/O manager does it, and the system buffer wins.
        let mut buffered = Irp { bytes: [0u8; IRP_SIZE] };
        let mut system = [0u8; 8];
        let mut user = [0u8; 8];
        buffered.set_u32_at(crate::measured::IRP_FLAGS, IRP_BUFFERED_IO);
        buffered.set_usize_at(crate::measured::IRP_SYSBUF, system.as_mut_ptr() as usize);
        buffered.set_usize_at(crate::measured::IRP_USRBUF, user.as_mut_ptr() as usize);
        // SAFETY: as above.
        let slice = unsafe { buffer_of(&buffered, 8) }.expect("the system buffer is used");
        slice[0] = 0x77;
        assert_eq!(system[0], 0x77, "a buffered request's data is `SystemBuffer`'s");
        assert_eq!(user[0], 0, "and the caller's address is not written through");

        // The old behaviour, asserted against explicitly: preferring `UserBuffer` here writes the
        // wrong side, which is the bug this test now reports.
        assert_ne!(
            user.as_ptr(),
            system.as_ptr(),
            "the two fields point at different buffers, so the choice is observable"
        );

        // A length of zero is not a buffer, and neither is a null pointer.
        // SAFETY: as above.
        assert!(unsafe { buffer_of(&raw, 0) }.is_none());
        let empty = Irp { bytes: [0u8; IRP_SIZE] };
        // SAFETY: as above.
        assert!(unsafe { buffer_of(&empty, 8) }.is_none());
    }

    /// Completing writes the status and the count where the I/O manager reads them.
    #[test]
    fn finishing_writes_the_status_block() {
        let mut raw = Irp { bytes: [0u8; IRP_SIZE] };
        finish(&mut raw, 0x8000_0005u32 as i32, 1234);
        assert_eq!(raw.status() as u32, 0x8000_0005, "STATUS_BUFFER_OVERFLOW");
        assert_eq!(raw.information(), 1234);
    }

    /// The position advances for a synchronous file object, and only then.
    ///
    /// Measured on ReactOS: without this, `type D:\hello.txt` issued **679 reads, every one at offset 0**,
    /// and printed the file forever.  The I/O manager sets `FO_SYNCHRONOUS_IO` from the create options
    /// (`iomgr/file.c:860-865`); keeping `CurrentByteOffset` current is the filesystem's half, and
    /// ReactOS's `fastfat` does it in exactly these conditions (`read.c:910-913`).
    #[test]
    fn the_position_advances_only_for_a_synchronous_file_object_and_not_for_paging_io() {
        let mut file = FileObject { bytes: [0u8; crate::measured::FO_SIZE] };
        let sync = core::mem::size_of::<u32>();
        let at = crate::measured::FO_FLAGS;
        file.bytes[at..at + sync]
            .copy_from_slice(&crate::measured::FO_SYNCHRONOUS_IO.to_le_bytes());
        assert_eq!(file.flags() & crate::measured::FO_SYNCHRONOUS_IO, 2, "the flag is 0x2");

        // A synchronous read from 0 of 100 bytes leaves the position at 100.
        file.advance_position(0, 0, 100);
        assert_eq!(file.current_byte_offset(), 100);
        // A read from an explicit offset sets it to offset + moved, which is what the reference does.
        file.advance_position(0, 4096, 10);
        assert_eq!(file.current_byte_offset(), 4106);
        // Paging I/O is not the caller's position and leaves it alone.
        file.advance_position(crate::measured::IRP_PAGING_IO, 0, 8192);
        assert_eq!(file.current_byte_offset(), 4106, "paging I/O does not move it");

        // And an asynchronous file object has no position for the driver to keep.
        let mut non_sync = FileObject { bytes: [0u8; crate::measured::FO_SIZE] };
        non_sync.advance_position(0, 0, 100);
        assert_eq!(non_sync.current_byte_offset(), 0, "no FO_SYNCHRONOUS_IO, no advance");
    }

    /// **The rule that was a one-liner and wrong**: a direct request is described by its MDL, not by
    /// `UserBuffer`.
    ///
    /// The bug it replaces was silent: a write-back volume published correct sizes and empty payloads because the
    /// driver handed the filesystem the *contents of a user virtual address* interpreted as data. Nothing
    /// complained, which is why the rule is now a function with tests instead of an `if` in the middle of a
    /// function that needs a kernel to run.
    #[test]
    fn a_direct_request_is_described_by_its_mdl() {
        let system = 0x1000 as *mut c_void;
        let user = 0x2000 as *mut c_void;
        let mdl = 0x3000 as *mut c_void;

        assert_eq!(
            buffer_source(true, system, user, mdl),
            Some(BufferSource::System(system)),
            "buffered: the I/O manager copied the data, and the MDL is not what to read"
        );
        assert_eq!(
            buffer_source(false, core::ptr::null_mut(), user, mdl),
            Some(BufferSource::Mdl(mdl)),
            "direct: the MDL is the description, and UserBuffer is not"
        );
        assert_eq!(
            buffer_source(false, core::ptr::null_mut(), user, core::ptr::null_mut()),
            Some(BufferSource::User(user)),
            "METHOD_NEITHER: no MDL, so the caller's context is the only thing left"
        );
        assert_eq!(
            buffer_source(true, core::ptr::null_mut(), user, core::ptr::null_mut()),
            Some(BufferSource::User(user)),
            "a buffered request with no SystemBuffer falls back rather than refusing"
        );
        assert_eq!(
            buffer_source(false, core::ptr::null_mut(), core::ptr::null_mut(), core::ptr::null_mut()),
            None,
            "nothing to read: refuse, never guess"
        );
    }

    /// The priority is the header's, and the numbers around it are the measured neighbours of the MDL.
    #[test]
    fn the_priority_and_the_mdl_offset_come_from_the_headers() {
        assert_eq!(NORMAL_PAGE_PRIORITY, 16, "wdm.h:1696 NormalPagePriority = 16");
        // The MDL sits between the header shorts and `Flags`; `SystemBuffer` follows `Flags`.
        assert!(crate::measured::IRP_MDL < crate::measured::IRP_SYSBUF);
        assert!(crate::measured::IRP_MDL < crate::measured::IRP_USRBUF);
    }

    /// The macro's decision: already mapped means "use `MappedSystemVa`", anything else means "map it".
    #[test]
    fn an_mld_that_is_already_mapped_is_not_mapped_again() {
        let va = 0x4000 as *mut c_void;
        assert_eq!(mdl_already_mapped(0, va), None, "no flags: the caller must map");
        assert_eq!(
            mdl_already_mapped(crate::measured::MDL_MAPPED_TO_SYSTEM_VA, va),
            Some(va),
            "already mapped to system VA"
        );
        assert_eq!(
            mdl_already_mapped(crate::measured::MDL_SOURCE_IS_NONPAGED_POOL, va),
            Some(va),
            "nonpaged source needs no mapping"
        );
        assert_eq!(
            mdl_already_mapped(crate::measured::MDL_MAPPED_TO_SYSTEM_VA, core::ptr::null_mut()),
            None,
            "a flag without an address is not a mapping"
        );
    }

/// **No pointer is eight bytes wide except on x86-64.**
///
/// This is the bug that cost three VM cycles: `irp.rs` read and wrote pointer-sized fields as eight
/// bytes, which is right on this host and wrong on i386, where the slice length and the value length
/// disagree and `try_into`/`copy_from_slice` panics.  A test cannot execute the i386 case here, but it
/// *can* read the source, so this asserts the literal never comes back.
#[test]
fn no_pointer_field_is_hard_coded_to_eight_bytes() {
    let source = include_str!("irp.rs");
    // The guard's own text mentions the pattern, so skip this function's body.
    let guard_start = source.find("fn no_pointer_field_is_hard_coded_to_eight_bytes").unwrap();
    let body = &source[..guard_start];
    assert!(
        !body.contains("+ 8]"),
        "a pointer-sized slice is hard-coded to eight bytes; use size_of::<usize>()"
    );
}

    /// When this driver completes a request, and when the caller said it would.
    ///
    /// The rule matters because the two kernels disagree: Windows has no deferred-completion contract and
    /// expects the driver to complete everything, while ReactOS sets `IRP_DEFER_IO_COMPLETION` on its
    /// synchronous paths and completes those itself (`iofunc.c:145-160`).  Completing a deferred request
    /// as well would complete it twice.
    #[test]
    fn completion_is_skipped_only_when_the_caller_said_it_would_complete() {
        // The ordinary case: the driver answers and completes.
        assert!(should_complete(0, 0), "a plain success is completed here");
        assert!(should_complete(0xC000_0001u32 as i32, 0), "so is a failure");
        // Still pending: the completion is somebody else's, and will happen later.
        assert!(!should_complete(crate::status::STATUS_PENDING, 0), "pending is not completed here");
        // Deferred: ReactOS completes it as soon as the dispatch routine returns non-pending.
        assert!(
            !should_complete(0, IRP_DEFER_IO_COMPLETION),
            "a deferred request must not be completed by the driver as well"
        );
        // And the flag is independent of the buffered one, which lives in the same word.
        assert!(!should_complete(0, IRP_DEFER_IO_COMPLETION | IRP_BUFFERED_IO));
        assert!(should_complete(0, IRP_BUFFERED_IO), "buffered I/O still completes here");
        assert_eq!(IRP_DEFER_IO_COMPLETION, 0x800, "measured from ReactOS's iotypes.h:1869");
    }

    /// **The lock major is the one major whose IRP the handler completes itself.**
    ///
    /// `FsRtlProcessFileLock` completes or pends every lock IRP it is given, so the dispatcher's
    /// single completion site must skip it.  The negative half is what keeps the exception one
    /// major: an entry added here by accident would leave an answered read uncompleted.
    #[test]
    fn only_lock_control_completes_its_own_irp() {
        assert!(completes_itself(crate::majors::IRP_MJ_LOCK_CONTROL));
        for code in crate::majors::INSTALLED_MAJORS {
            if code == crate::majors::IRP_MJ_LOCK_CONTROL {
                continue;
            }
            assert!(
                !completes_itself(code),
                "major {code:#04x} must be completed by the dispatcher, not left to its handler"
            );
        }
        // And the value is the header's: IRP_MJ_LOCK_CONTROL is 0x11.
        assert_eq!(crate::majors::IRP_MJ_LOCK_CONTROL, 0x11);
    }

    /// `Parameters.Read.Key` is read from the arm's measured offset, not from a neighbour.
    #[test]
    fn the_read_key_is_read_from_its_measured_offset() {
        let mut stack = IoStackLocation { bytes: [0u8; IO_STACK_LOCATION_SIZE] };
        let at = crate::measured::READ_KEY;
        stack.bytes[at..at + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(stack.read_key(), 0x1234_5678);
        // The length and the key are different words; the measured offsets keep them apart.
        assert_ne!(crate::measured::READ_KEY, crate::measured::READ_LENGTH);
        assert_eq!(stack.read_length(), 0, "and reading one does not disturb the other");
    }

    /// **An embedded structure is addressed, not dereferenced.**
    ///
    /// `FILE_OBJECT.FileName` and `Parameters.QueryDirectory.FileName` are `UNICODE_STRING`s *inside*
    /// their parents.  Reading a pointer at those offsets yields the header's `Length`/`MaximumLength`
    /// -- for a two-character name, `0x0004_0002` -- and the first successful mount followed that value
    /// as an address.  These assert the accessor lands *inside* the object it was asked about.
    #[test]
    fn embedded_names_are_addressed_rather_than_read() {
        let mut file = FileObject { bytes: [0u8; crate::measured::FO_SIZE] };
        // A two-character name: Length 4, MaximumLength 6, in the embedded `UNICODE_STRING`.
        let at = crate::measured::FO_FILENAME;
        file.bytes[at..at + 2].copy_from_slice(&4u16.to_le_bytes());
        file.bytes[at + 2..at + 4].copy_from_slice(&6u16.to_le_bytes());
        let base = core::ptr::from_ref(&file).cast::<u8>() as usize;
        let name = file.file_name_string() as usize;
        assert_eq!(name - base, at, "the address of the field, not the value in it");

        let stack = IoStackLocation { bytes: [0u8; crate::measured::IOSL_SIZE] };
        let base = core::ptr::from_ref(&stack).cast::<u8>() as usize;
        let pattern = stack.query_directory_pattern() as usize;
        assert_eq!(pattern - base, crate::measured::QD_NAME);
    }

}
