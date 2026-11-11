// SPDX-License-Identifier: GPL-2.0-only
//! The `FILE_*_INFORMATION` classes a filesystem driver is asked for.
//!
//! These are the buffers behind `IRP_MJ_QUERY_INFORMATION`, `IRP_MJ_SET_INFORMATION`,
//! `IRP_MJ_QUERY_VOLUME_INFORMATION` and `IRP_MJ_DIRECTORY_CONTROL`.  Their layouts come from
//! `winternl.h`, and two things about them bite:
//!
//! * **the sizes are not the sum of their fields.**  `FILE_STANDARD_INFORMATION` is 8 + 8 + 4
//!   + 1 + 1 = 22 bytes of fields and **24** bytes on the wire, because the last field forces
//!   the structure's alignment; `FILE_NETWORK_OPEN_INFORMATION` is 52 and 56 for the same
//!   reason.  A driver that reports its `Information` as 22 hands the caller a buffer whose
//!   tail it did not write, and one that writes 24 into a 22-byte buffer overruns it;
//! * **the variable-length members do not start where a reader might expect.**
//!   `FILE_FS_VOLUME_INFORMATION`'s `VolumeLabel` begins at offset **18**, not 17, because a
//!   `WCHAR` is two-byte aligned, and `FILE_BOTH_DIR_INFORMATION`'s `FileName` begins at
//!   **94**.
//!
//! Each type below therefore exists twice: as a `#[repr(C)]` struct, so the compiler computes
//! the size and the alignment from the fields, and as an explicit encoder, so the bytes are
//! produced without `unsafe` and can be tested on any host.  The tests assert that the two
//! agree, which is what makes either of them trustworthy -- if a field is ever reordered, one
//! of the two disagrees and the test says so.

use alloc::vec::Vec;

/// `LARGE_INTEGER` in a structure's declaration: a quadword, `i64` here.
pub type LargeInteger = i64;

/// `BOOLEAN`: one byte, not a Rust `bool`'s guarantee of 1.
pub type Boolean = u8;

/// Seconds between 1601-01-01 (the NT epoch) and 1970-01-01, as 100-nanosecond ticks.
pub const NT_EPOCH_OFFSET_100NS: i64 = 116_444_736_000_000_000;

/// Converts a Unix timestamp in seconds to an NT `LARGE_INTEGER`.
#[must_use]
pub fn nt_time(unix_seconds: i64) -> LargeInteger {
    NT_EPOCH_OFFSET_100NS + unix_seconds * 10_000_000
}

/// Converts an NT timestamp back to Unix seconds **and nanoseconds**, or `None` for the zero NT uses to
/// mean "leave this alone".
///
/// `SetFileTime` may name any subset of the three times and leaves the others zero, so a zero is not
/// "the epoch" here -- treating it as one would rewrite a file's timestamps to 1601 whenever a caller
/// set only the access time.
///
/// The nanoseconds matter because F2FS has a field for them (`i_*_nsec`): dropping them was this driver's
/// choice, not the format's, and a caller that sets 100 ns precision then read back only the second.
#[must_use]
pub fn unix_from_nt_time(ticks: i64) -> Option<(u64, u32)> {
    if ticks == 0 {
        return None;
    }
    let offset = ticks.checked_sub(NT_EPOCH_OFFSET_100NS)?;
    let seconds = offset / 10_000_000;
    // 100-ns ticks to nanoseconds: the remainder is always below a second.
    let nanos = u32::try_from((offset % 10_000_000) * 100).unwrap_or(0);
    // A time before 1970 is representable on disk (the field is unsigned) only by clamping; refusing to
    // write a timestamp the format cannot hold is better than writing a wrong one.
    Some((u64::try_from(seconds).ok()?, nanos))
}

/// The NT form of a Unix time **with** its nanoseconds, which is what a query reports when the inode
/// carries both fields.
#[must_use]
pub fn nt_time_with_nanos(unix_seconds: i64, nanos: u32) -> LargeInteger {
    NT_EPOCH_OFFSET_100NS + unix_seconds * 10_000_000 + i64::from(nanos / 100)
}

/// `FILE_BASIC_INFORMATION`: 4 quadwords of time and the attributes.  **40 bytes**, not 36.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BasicInformation {
    /// `CreationTime`.
    pub creation_time: LargeInteger,
    /// `LastAccessTime`.
    pub last_access_time: LargeInteger,
    /// `LastWriteTime`.
    pub last_write_time: LargeInteger,
    /// `ChangeTime`.
    pub change_time: LargeInteger,
    /// `FileAttributes`.
    pub file_attributes: u32,
}

/// `FILE_STANDARD_INFORMATION`.  **24 bytes**, not 22.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StandardInformation {
    /// `AllocationSize`.
    pub allocation_size: LargeInteger,
    /// `EndOfFile`.
    pub end_of_file: LargeInteger,
    /// `NumberOfLinks`.
    pub number_of_links: u32,
    /// `DeletePending`.
    pub delete_pending: Boolean,
    /// `Directory`.
    pub directory: Boolean,
}

/// `FILE_INTERNAL_INFORMATION`: the file id, which is the inode number.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InternalInformation {
    /// `IndexNumber`.
    pub index_number: LargeInteger,
}

/// `FILE_EA_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EaInformation {
    /// `EaSize`.
    pub ea_size: u32,
}

/// `FILE_ACCESS_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccessInformation {
    /// `AccessFlags`.
    pub access_flags: u32,
}

/// `FILE_ATTRIBUTE_TAG_INFORMATION`.
///
/// Eight bytes, and the class `DeleteFileW` asks for **before** it sets any disposition: it opens the
/// file, queries this class, and tolerates only `STATUS_NOT_IMPLEMENTED` / `STATUS_BUFFER_OVERFLOW`
/// (`0xC0000002` / `0xC000000D`) from it.  Refusing the class is what made every `DeleteFile` fail with
/// `ERROR_INVALID_PARAMETER`, long before a disposition was ever sent -- measured in the guest by
/// disassembling its own `kernel32.dll`, and by the fact that no `IRP_MJ_SET_INFORMATION` reached the
/// driver for a `DeleteFile` at all.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttributeTagInformation {
    /// `FileAttributes` -- the same value `FileBasicInformation` and the volume facts use.
    pub file_attributes: u32,
    /// `ReparseTag`: zero, because this filesystem creates no reparse points.
    pub reparse_tag: u32,
}

/// `FILE_FS_FULL_SIZE_INFORMATION`.
///
/// Thirty-two bytes: three counts and two sizes.  **This is the class that reports free space** --
/// `GetDiskFreeSpaceEx` and `dir` both ask it -- and this driver used to refuse it, which is why the free
/// figure on ReactOS was an absurd ~1.4e19: nothing was written into the caller's buffer and it printed
/// whatever was there.  The same shape of defect as `DeleteFile`'s refused query, found by the same method.
///
/// `CallerAvailableAllocationUnits` and `ActualAvailableAllocationUnits` are the same number here: this
/// driver has no per-user quota, so there is nothing for the two to disagree about.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsFullSizeInformation {
    /// `TotalAllocationUnits`.
    pub total_allocation_units: i64,
    /// `CallerAvailableAllocationUnits`: what this caller may still write.
    pub caller_available_allocation_units: i64,
    /// `ActualAvailableAllocationUnits`: what the volume has free.
    pub actual_available_allocation_units: i64,
    /// `SectorsPerAllocationUnit`.
    pub sectors_per_allocation_unit: u32,
    /// `BytesPerSector`.
    pub bytes_per_sector: u32,
}

impl FsFullSizeInformation {
    /// Encodes the structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        for v in [
            self.total_allocation_units,
            self.caller_available_allocation_units,
            self.actual_available_allocation_units,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.sectors_per_allocation_unit.to_le_bytes());
        out.extend_from_slice(&self.bytes_per_sector.to_le_bytes());
        out
    }
}

impl AttributeTagInformation {
    /// Encodes the structure: eight bytes, attributes then tag.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.file_attributes.to_le_bytes());
        out.extend_from_slice(&self.reparse_tag.to_le_bytes());
        out
    }
}

/// `FILE_MODE_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModeInformation {
    /// `Mode`.
    pub mode: u32,
}

/// `FILE_ALIGNMENT_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AlignmentInformation {
    /// `AlignmentRequirement`.
    pub alignment_requirement: u32,
}

/// `FILE_POSITION_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PositionInformation {
    /// `CurrentByteOffset`.
    pub current_byte_offset: LargeInteger,
}

/// `FILE_END_OF_FILE_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndOfFileInformation {
    /// `EndOfFile`.
    pub end_of_file: LargeInteger,
}

/// `FILE_FS_SIZE_INFORMATION`: 24 bytes, and the units are the volume's, not bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsSizeInformation {
    /// `TotalAllocationUnits`.
    pub total_allocation_units: LargeInteger,
    /// `AvailableAllocationUnits`.
    pub available_allocation_units: LargeInteger,
    /// `SectorsPerAllocationUnit`.
    pub sectors_per_allocation_unit: u32,
    /// `BytesPerSector`.
    pub bytes_per_sector: u32,
}

/// `FILE_FS_DEVICE_INFORMATION`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsDeviceInformation {
    /// `DeviceType`.
    pub device_type: u32,
    /// `Characteristics`.
    pub characteristics: u32,
}

/// `FILE_DISPOSITION_INFORMATION`: the delete-on-close flag, one byte.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DispositionInformation {
    /// `DoDeleteFile`.
    pub do_delete_file: Boolean,
}

/// `FILE_FS_VOLUME_INFORMATION`, whose label begins at offset **18**.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FsVolumeInformation {
    /// `VolumeCreationTime`.
    pub volume_creation_time: LargeInteger,
    /// `VolumeSerialNumber`.
    pub volume_serial_number: u32,
    /// `SupportsObjects`.  No F2FS volume does, so this is always false.
    pub supports_objects: Boolean,
    /// `VolumeLabel`.
    pub volume_label: Vec<u16>,
}

/// `FILE_FS_ATTRIBUTE_INFORMATION`, whose name begins at offset **12**.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FsAttributeInformation {
    /// `FileSystemAttributes`.
    pub file_system_attributes: u32,
    /// `MaximumComponentNameLength`.
    pub maximum_component_name_length: u32,
    /// `FileSystemName`.
    pub file_system_name: Vec<u16>,
}

/// `FILE_NAME_INFORMATION`, whose name begins at offset **4**: the length is a `ULONG`, which
/// is already two-byte aligned, so there is no padding to lose a byte to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NameInformation {
    /// `FileName`, without a terminator.
    pub file_name: Vec<u16>,
}

/// `FILE_BOTH_DIR_INFORMATION`: one directory entry, whose name begins at offset **94**.
///
/// `ShortName` is fixed at twelve `WCHAR`s, not a pointer, and `NextEntryOffset` is how a
/// query's buffer becomes a linked list of records; zero ends it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BothDirInformation {
    /// `NextEntryOffset`: bytes to the next record, or zero for the last.
    pub next_entry_offset: u32,
    /// `FileIndex`.
    pub file_index: u32,
    /// `CreationTime`.
    pub creation_time: LargeInteger,
    /// `LastAccessTime`.
    pub last_access_time: LargeInteger,
    /// `LastWriteTime`.
    pub last_write_time: LargeInteger,
    /// `ChangeTime`.
    pub change_time: LargeInteger,
    /// `EndOfFile`.
    pub end_of_file: LargeInteger,
    /// `AllocationSize`.
    pub allocation_size: LargeInteger,
    /// `FileAttributes`.
    pub file_attributes: u32,
    /// `EaSize`.
    pub ea_size: u32,
    /// `ShortNameLength`, in bytes.
    pub short_name_length: u8,
    /// `ShortName`.
    pub short_name: [u16; 12],
    /// `FileName`.
    pub file_name: Vec<u16>,
}

/// `FILE_NETWORK_OPEN_INFORMATION`: the six quadwords and the attributes.  **56 bytes**, not
/// 52, for the same alignment reason as [`BasicInformation`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetworkOpenInformation {
    /// `CreationTime`.
    pub creation_time: LargeInteger,
    /// `LastAccessTime`.
    pub last_access_time: LargeInteger,
    /// `LastWriteTime`.
    pub last_write_time: LargeInteger,
    /// `ChangeTime`.
    pub change_time: LargeInteger,
    /// `AllocationSize`.
    pub allocation_size: LargeInteger,
    /// `EndOfFile`.
    pub end_of_file: LargeInteger,
    /// `FileAttributes`.
    pub file_attributes: u32,
}

impl NetworkOpenInformation {
    /// Encodes the structure, including its four trailing padding bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(56);
        for t in [
            self.creation_time,
            self.last_access_time,
            self.last_write_time,
            self.change_time,
            self.allocation_size,
            self.end_of_file,
        ] {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out.extend_from_slice(&self.file_attributes.to_le_bytes());
        out.resize(56, 0);
        out
    }
}

/// `FILE_ATTRIBUTE_*` values, from `winnt.h`.
pub mod attribute {
    /// `FILE_ATTRIBUTE_READONLY`.
    pub const READONLY: u32 = 0x0000_0001;
    /// `FILE_ATTRIBUTE_HIDDEN`.
    pub const HIDDEN: u32 = 0x0000_0002;
    /// `FILE_ATTRIBUTE_SYSTEM`.
    pub const SYSTEM: u32 = 0x0000_0004;
    /// `FILE_ATTRIBUTE_DIRECTORY`.
    pub const DIRECTORY: u32 = 0x0000_0010;
    /// `FILE_ATTRIBUTE_ARCHIVE`.
    pub const ARCHIVE: u32 = 0x0000_0020;
    /// `FILE_ATTRIBUTE_NORMAL`.
    pub const NORMAL: u32 = 0x0000_0080;
    /// `FILE_ATTRIBUTE_REPARSE_POINT`.
    pub const REPARSE_POINT: u32 = 0x0000_0400;
}

/// Encodes a UTF-16 sequence in little-endian bytes.
#[must_use]
pub fn utf16_bytes(units: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(units.len() * 2);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

impl BasicInformation {
    /// Encodes the structure, including the padding its alignment requires.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        for t in [
            self.creation_time,
            self.last_access_time,
            self.last_write_time,
            self.change_time,
        ] {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out.extend_from_slice(&self.file_attributes.to_le_bytes());
        out.resize(40, 0); // `FileAttributes` is four bytes and the structure aligns to eight.
        out
    }
}

impl StandardInformation {
    /// Encodes the structure, including its two trailing padding bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.allocation_size.to_le_bytes());
        out.extend_from_slice(&self.end_of_file.to_le_bytes());
        out.extend_from_slice(&self.number_of_links.to_le_bytes());
        out.push(self.delete_pending);
        out.push(self.directory);
        out.resize(24, 0);
        out
    }
}

impl InternalInformation {
    /// Encodes the structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        self.index_number.to_le_bytes().to_vec()
    }
}

/// Encode a four-byte structure: several of these classes are a single `ULONG`.
macro_rules! encode_u32 {
    ($t:ty, $f:ident) => {
        impl $t {
            /// Encodes the structure.
            #[must_use]
            pub fn encode(&self) -> Vec<u8> {
                self.$f.to_le_bytes().to_vec()
            }
        }
    };
}

encode_u32!(EaInformation, ea_size);
encode_u32!(AccessInformation, access_flags);
encode_u32!(ModeInformation, mode);
encode_u32!(AlignmentInformation, alignment_requirement);


impl FsDeviceInformation {
    /// Encodes the structure: `DeviceType`, then `Characteristics`.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.device_type.to_le_bytes());
        out.extend_from_slice(&self.characteristics.to_le_bytes());
        out
    }
}

impl PositionInformation {
    /// Encodes the structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        self.current_byte_offset.to_le_bytes().to_vec()
    }
}

impl EndOfFileInformation {
    /// Encodes the structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        self.end_of_file.to_le_bytes().to_vec()
    }
}

impl FsSizeInformation {
    /// Encodes the structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.total_allocation_units.to_le_bytes());
        out.extend_from_slice(&self.available_allocation_units.to_le_bytes());
        out.extend_from_slice(&self.sectors_per_allocation_unit.to_le_bytes());
        out.extend_from_slice(&self.bytes_per_sector.to_le_bytes());
        out
    }
}

impl DispositionInformation {
    /// Encodes the structure: one byte, and no padding, because it is the whole structure.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        alloc::vec![self.do_delete_file]
    }
}

impl FsVolumeInformation {
    /// Encodes the structure, with the label at its aligned offset of 18.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let label = utf16_bytes(&self.volume_label);
        let mut out = Vec::with_capacity(18 + label.len());
        out.extend_from_slice(&self.volume_creation_time.to_le_bytes());
        out.extend_from_slice(&self.volume_serial_number.to_le_bytes());
        out.extend_from_slice(&(label.len() as u32).to_le_bytes());
        out.push(self.supports_objects);
        out.push(0); // the `WCHAR`'s two-byte alignment
        out.extend_from_slice(&label);
        out
    }
}

impl FsAttributeInformation {
    /// Encodes the structure, with the name at its aligned offset of 12.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let name = utf16_bytes(&self.file_system_name);
        let mut out = Vec::with_capacity(12 + name.len());
        out.extend_from_slice(&self.file_system_attributes.to_le_bytes());
        out.extend_from_slice(&self.maximum_component_name_length.to_le_bytes());
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(&name);
        out
    }
}

impl NameInformation {
    /// Encodes the structure, with the name at offset 4.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let name = utf16_bytes(&self.file_name);
        let mut out = Vec::with_capacity(4 + name.len());
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(&name);
        out
    }
}

impl BothDirInformation {
    /// One record for a directory entry, from the inode it names.
    ///
    /// The times are F2FS's, converted to NT's 100-nanosecond epoch, and the index is the entry's
    /// inode number: the volume has no separate directory index to hand out, and the inode number
    /// is a stable identity for the record, which is what the field is for.
    ///
    /// This is the one place a directory record is built -- the oracle suite's 603-record check
    /// against the reference listing goes through it too, so the layout and the conversion are
    /// exercised by the test that compares them with `dump.f2fs`.
    #[must_use]
    pub fn from_inode(inode: &f2fs_core::fs::Inode, file_index: u32, name: &[u8]) -> Self {
        Self {
            next_entry_offset: 0,
            file_index,
            creation_time: nt_time(inode.i.i_ctime as i64),
            last_access_time: nt_time(inode.i.i_atime as i64),
            last_write_time: nt_time(inode.i.i_mtime as i64),
            change_time: nt_time(inode.i.i_ctime as i64),
            end_of_file: inode.i.i_size as i64,
            allocation_size: crate::query::allocation_size(inode) as i64,
            file_attributes: crate::query::attributes_of(inode),
            ea_size: 0,
            short_name_length: 0,
            short_name: [0u16; 12],
            file_name: crate::dirquery::name_utf16(name),
        }
    }

    /// Fills `ShortName`/`ShortNameLength` from a derived 8.3 name.
    ///
    /// The field is fixed at twelve UTF-16 units; a name that is not exactly that long leaves the
    /// rest zero, and `ShortNameLength` counts bytes, not units.
    #[must_use]
    pub fn with_short_name(mut self, short: Option<&[u16]>) -> Self {
        if let Some(units) = short {
            let length = units.len().min(crate::shortname::SHORT_NAME_UNITS);
            self.short_name[..length].copy_from_slice(&units[..length]);
            self.short_name_length = u8::try_from(length * 2).unwrap_or(u8::MAX);
        }
        self
    }

    /// The offset `FileName` begins at, which every record's name is measured from.
    pub const FILE_NAME_OFFSET: usize = 94;

    /// Encodes the structure, with the name at offset 94.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::FILE_NAME_OFFSET);
        out.extend_from_slice(&self.next_entry_offset.to_le_bytes());
        out.extend_from_slice(&self.file_index.to_le_bytes());
        for t in [
            self.creation_time,
            self.last_access_time,
            self.last_write_time,
            self.change_time,
            self.end_of_file,
            self.allocation_size,
        ] {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out.extend_from_slice(&self.file_attributes.to_le_bytes());
        out.extend_from_slice(&(utf16_bytes(&self.file_name).len() as u32).to_le_bytes());
        out.extend_from_slice(&self.ea_size.to_le_bytes());
        out.push(self.short_name_length);
        out.push(0); // the `ShortName` array's two-byte alignment
        for u in self.short_name {
            out.extend_from_slice(&u.to_le_bytes());
        }
        debug_assert_eq!(out.len(), Self::FILE_NAME_OFFSET);
        out.extend_from_slice(&utf16_bytes(&self.file_name));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::size_of;

    /// Every fixed-size class encodes to exactly the size the compiler computes for its
    /// `#[repr(C)]` twin, and to the size `winternl.h` gives it.
    ///
    /// This is the test that matters most in this module: the sizes are **not** the sum of the
    /// fields.  `StandardInformation` is 22 bytes of fields and 24 on the wire, and
    /// `BasicInformation` is 36 and 40, so a hand-written encoder that counts fields instead of
    /// asking the compiler is wrong by the padding in both cases.
    #[test]
    fn every_fixed_class_encodes_to_the_size_the_compiler_computes() {
        macro_rules! same {
            ($t:ty, $want:expr) => {{
                let encoded = <$t>::default().encode().len();
                assert_eq!(
                    encoded,
                    size_of::<$t>(),
                    "{} encodes to {encoded} but is {} bytes",
                    stringify!($t),
                    size_of::<$t>()
                );
                assert_eq!(size_of::<$t>(), $want, "{}", stringify!($t));
            }};
        }
        same!(NetworkOpenInformation, 56);
        same!(BasicInformation, 40);
        same!(StandardInformation, 24);
        same!(InternalInformation, 8);
        same!(EaInformation, 4);
        same!(AccessInformation, 4);
        same!(ModeInformation, 4);
        same!(AlignmentInformation, 4);
        same!(FsDeviceInformation, 8);
        same!(PositionInformation, 8);
        same!(EndOfFileInformation, 8);
        same!(FsSizeInformation, 24);
        same!(DispositionInformation, 1);
    }

    /// The variable-length members begin at the offsets `winternl.h` puts them at, which are
    /// not the end of the preceding field in two of the three cases.
    #[test]
    fn a_variable_member_starts_at_the_offsets_alignment_puts_it_at() {
        let volume = FsVolumeInformation {
            volume_creation_time: 1234,
            volume_serial_number: 0xABCD_EF01,
            supports_objects: 0,
            volume_label: vec![b'F' as u16, b'2' as u16],
        };
        let bytes = volume.encode();
        assert_eq!(bytes.len(), 18 + 4, "the label begins at 18 and is four bytes");
        assert_eq!(&bytes[..8], &1234i64.to_le_bytes());
        assert_eq!(&bytes[8..12], &0xABCD_EF01u32.to_le_bytes());
        assert_eq!(&bytes[12..16], &4u32.to_le_bytes(), "VolumeLabelLength is in bytes");
        assert_eq!(bytes[16], 0, "SupportsObjects");
        assert_eq!(bytes[17], 0, "the pad a two-byte WCHAR needs");
        assert_eq!(&bytes[18..20], &(b'F' as u16).to_le_bytes(), "the label starts at 18");

        let attributes = FsAttributeInformation {
            file_system_attributes: 0x0000_0004,
            maximum_component_name_length: 255,
            file_system_name: vec![b'F' as u16, b'2' as u16, b'F' as u16, b'S' as u16],
        };
        let bytes = attributes.encode();
        assert_eq!(bytes.len(), 12 + 8, "the name begins at 12");
        assert_eq!(&bytes[8..12], &8u32.to_le_bytes(), "FileSystemNameLength is in bytes");
        assert_eq!(&bytes[12..14], &(b'F' as u16).to_le_bytes());

        // `ULONG` is already two-byte aligned, so this one has no padding to lose.
        let name = NameInformation { file_name: vec![b'x' as u16] };
        let bytes = name.encode();
        assert_eq!(bytes.len(), 6);
        assert_eq!(&bytes[..4], &2u32.to_le_bytes());
        assert_eq!(&bytes[4..6], &(b'x' as u16).to_le_bytes(), "the name starts at 4");
    }

    /// `FILE_BOTH_DIR_INFORMATION` is the intricate one: six quadwords, three `ULONG`s, a byte
    /// and a fixed twelve-`WCHAR` short name before the variable one at 94.
    #[test]
    fn a_directory_record_puts_its_name_at_ninety_four() {
        let mut short = [0u16; 12];
        short[0] = b'S' as u16;
        short[1] = b'H' as u16;
        let entry = BothDirInformation {
            next_entry_offset: 0,
            file_index: 42,
            creation_time: 1,
            last_access_time: 2,
            last_write_time: 3,
            change_time: 4,
            end_of_file: 4096,
            allocation_size: 8192,
            file_attributes: 0x20,
            ea_size: 0,
            short_name_length: 4,
            short_name: short,
            file_name: vec![b'a' as u16, b'b' as u16, b'c' as u16],
        };
        let bytes = entry.encode();
        assert_eq!(BothDirInformation::FILE_NAME_OFFSET, 94);
        assert_eq!(bytes.len(), 94 + 6, "the name follows the fixed part");
        assert_eq!(&bytes[..4], &0u32.to_le_bytes(), "NextEntryOffset ends the list");
        assert_eq!(&bytes[4..8], &42u32.to_le_bytes(), "FileIndex");
        // Six quadwords from offset 8: the four times, then EndOfFile and AllocationSize.
        assert_eq!(&bytes[8..16], &1i64.to_le_bytes(), "CreationTime");
        assert_eq!(&bytes[16..24], &2i64.to_le_bytes(), "LastAccessTime");
        assert_eq!(&bytes[24..32], &3i64.to_le_bytes(), "LastWriteTime");
        assert_eq!(&bytes[32..40], &4i64.to_le_bytes(), "ChangeTime");
        assert_eq!(&bytes[40..48], &4096i64.to_le_bytes(), "EndOfFile");
        assert_eq!(&bytes[48..56], &8192i64.to_le_bytes(), "AllocationSize");
        assert_eq!(&bytes[56..60], &0x20u32.to_le_bytes(), "FileAttributes");
        assert_eq!(&bytes[60..64], &6u32.to_le_bytes(), "FileNameLength is in bytes");
        assert_eq!(&bytes[64..68], &0u32.to_le_bytes(), "EaSize");
        assert_eq!(bytes[68], 4, "ShortNameLength");
        assert_eq!(bytes[69], 0, "the pad before a two-byte WCHAR array");
        assert_eq!(&bytes[70..72], &(b'S' as u16).to_le_bytes(), "ShortName");
        assert_eq!(&bytes[72..74], &(b'H' as u16).to_le_bytes(), "its second character");
        assert_eq!(&bytes[94..96], &(b'a' as u16).to_le_bytes(), "FileName at 94");
    }

    /// The NT epoch is 1601, and a Unix second is ten million ticks of 100 nanoseconds.
    #[test]
    fn a_unix_second_becomes_nt_ticks() {
        assert_eq!(nt_time(0), 116_444_736_000_000_000);
        assert_eq!(nt_time(1), 116_444_736_010_000_000);
        // 2020-01-01T00:00:00Z, which is a plausible creation time.
        assert_eq!(nt_time(1_577_836_800), 132_223_104_000_000_000);
    }

    /// The fixed `ShortName` field is filled from the derived 8.3 name, in bytes, by
    /// [`BothDirInformation::with_short_name`].
    #[test]
    fn with_short_name_fills_the_fixed_field() {
        let entry = BothDirInformation {
            next_entry_offset: 0,
            file_index: 1,
            creation_time: 0,
            last_access_time: 0,
            last_write_time: 0,
            change_time: 0,
            end_of_file: 0,
            allocation_size: 0,
            file_attributes: 0x20,
            ea_size: 0,
            short_name_length: 0,
            short_name: [0u16; 12],
            file_name: vec![],
        };
        let units = [b'L' as u16, b'O' as u16, b'N' as u16, b'G' as u16, b'~' as u16, b'1' as u16];
        let entry = entry.with_short_name(Some(&units));
        assert_eq!(entry.short_name_length, 12, "six units, in bytes");
        assert_eq!(&entry.short_name[..6], &units);
        let bytes = entry.encode();
        assert_eq!(bytes[68], 12, "ShortNameLength at 68");
        assert_eq!(&bytes[70..82], &units.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<_>>()[..]);
    }
}
