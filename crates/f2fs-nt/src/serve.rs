// SPDX-License-Identifier: GPL-2.0-only
//! Serving a query: the buffer protocol and the `IO_STATUS_BLOCK`'s byte count.
//!
//! A driver's handler for `IRP_MJ_QUERY_INFORMATION` does three things: read the requested
//! class and the caller's buffer out of the IRP, produce the structure, and complete the IRP
//! with a status and a byte count.  The middle and last are ordinary arithmetic over slices and
//! are here; the first is IRP-shaped and is not, so the facts arrive as values rather than being
//! fetched.  That is the same division as [`crate::volume`]'s: what can be tested on this host
//! is separated from what cannot.
//!
//! **The protocol is not uniform, and that is the point of this module.**  For every fixed-size
//! class, a buffer too small is *all or nothing*: nothing is written, the completion status is
//! `STATUS_BUFFER_OVERFLOW`, and `Information` carries the size the caller needs, so it can
//! retry with one exactly big enough.  `FILE_NAME_INFORMATION` is the exception -- it is
//! variable-length, so a short buffer gets as much of the name as fits, truncated on a
//! character boundary, with the same warning status.  A driver that applies either rule to the
//! other case does something a caller cannot recover from: it either refuses a listing it could
//! have partly served, or hands back a name whose length says more than the bytes written.

use alloc::vec::Vec;

use crate::info::{
    AccessInformation, AlignmentInformation, BasicInformation, EndOfFileInformation,
    EaInformation, InternalInformation, ModeInformation, NetworkOpenInformation,
    PositionInformation, StandardInformation,
};
use crate::status;

/// The completion status and the byte count for the `IO_STATUS_BLOCK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Served {
    /// The `NTSTATUS` the IRP completes with.
    pub status: i32,
    /// `IO_STATUS_BLOCK::Information`.
    pub information: usize,
}

impl Served {
    /// A completed query that wrote `bytes`.
    #[must_use]
    const fn wrote(bytes: usize) -> Self {
        Self { status: status::STATUS_SUCCESS, information: bytes }
    }

    /// A query whose buffer was too small: nothing written, and the caller told how much is
    /// needed.
    #[must_use]
    const fn needs(bytes: usize) -> Self {
        Self { status: status::STATUS_BUFFER_OVERFLOW, information: bytes }
    }
}

/// Which class a query asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// `FileBasicInformation`.
    Basic,
    /// `FileStandardInformation`.
    Standard,
    /// `FileInternalInformation`.
    Internal,
    /// `FileEaInformation`.
    Ea,
    /// `FileNetworkOpenInformation`.
    NetworkOpen,
    /// `FileAttributeTagInformation`, which `DeleteFileW` queries before it deletes.
    AttributeTag,
    /// `FileAlternateNameInformation`, the derived 8.3 name.
    AlternateName,
    /// `FileAccessInformation`.
    Access,
    /// `FileModeInformation`.
    Mode,
    /// `FileAlignmentInformation`.
    Alignment,
    /// `FilePositionInformation`.
    Position,
    /// `FileEndOfFileInformation`.
    EndOfFile,
    /// `FileNameInformation`, whose buffer may hold part of the name.
    Name,
    /// `FileFsSizeInformation`, whose units are the volume's rather than bytes.
    FsSize,
    /// `FileFsFullSizeInformation`, which is where a caller reads free space from.
    FsFullSize,
    /// `FileFsVolumeInformation`.
    FsVolume,
    /// `FileFsAttributeInformation`.
    FsAttribute,
    /// `FileFsDeviceInformation`.
    FsDevice,
}

/// Everything a query about one file can need.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileFacts {
    /// `FileBasicInformation`.
    pub basic: BasicInformation,
    /// `FileStandardInformation`.
    pub standard: StandardInformation,
    /// `FileInternalInformation`, which is the inode number.
    pub index: u64,
    /// `FileEaInformation`: the encoded xattr stream's length, or zero.
    pub ea_size: u32,
    /// `FileAccessInformation`.
    pub access: u32,
    /// `FileModeInformation`.
    pub mode: u32,
    /// `FileAlignmentInformation`.
    pub alignment: u32,
    /// `FilePositionInformation`.
    pub position: i64,
    /// The file's name, for `FileNameInformation`.
    pub name: Vec<u16>,
    /// The derived 8.3 name, for `FileAlternateNameInformation`; empty when the parent could not be
    /// read or the entry carries no short name.
    pub short_name: Vec<u16>,
}

/// The bytes a fixed-size class occupies, without producing them: what a caller needs to know to
/// size a retry.
#[must_use]
pub const fn size_of_query(query: Query) -> usize {
    match query {
        Query::Basic => 40,
        Query::Standard => 24,
        Query::Internal => 8,
        Query::Ea => 4,
        Query::NetworkOpen => 56,
        Query::Access | Query::Mode | Query::Alignment => 4,
        Query::Position | Query::EndOfFile | Query::AttributeTag => 8,
        // The fixed part of the name and alternate-name classes; the names are the variable part.
        Query::Name | Query::AlternateName => 4,
        // Volume classes are served by `serve_volume`, and their fixed parts are here for a
        // caller sizing a retry.  The label and the file-system name are variable.
        Query::FsSize => 24,
        Query::FsFullSize => 32,
        Query::FsDevice => 8,
        Query::FsVolume => 18,
        Query::FsAttribute => 12,
    }
}

/// Everything a query about the volume can need.
///
/// The values arrive rather than being read here, for the same reason [`FileFacts`] does: the
/// arithmetic is testable on any host and the reading of a superblock is not this module's job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VolumeFacts {
    /// `VolumeCreationTime`.
    pub creation_time: i64,
    /// `VolumeSerialNumber`, which the mount manager gives out and an FSD carries in its VPB.
    pub serial: u32,
    /// The label, from the superblock's volume name.
    pub label: Vec<u16>,
    /// The file-system name, which is `F2FS`.
    pub file_system_name: Vec<u16>,
    /// `FileSystemAttributes`.
    pub attributes: u32,
    /// `MaximumComponentNameLength`.
    pub component_name_limit: u32,
    /// The allocation unit is a 4096-byte block: `bytes_per_sector * sectors_per_unit`.
    pub total_units: u64,
    /// Units not in use, from the SIT's free segments.
    pub available_units: u64,
    /// How many allocation units one main-area segment holds.
    ///
    /// This is what turns a **live** free-segment count back into [`available_units`](Self::available_units)
    /// after a write, without re-reading the SIT: the mount reads the SIT once, and a volume's free space
    /// changes every time the allocator retires a segment.  F2FS fixes it at 512 (`log_blocks_per_seg` is 9,
    /// which `Superblock::read` enforces), but it is carried rather than assumed so the arithmetic lives next
    /// to the geometry it comes from.
    pub units_per_segment: u32,
    /// `SectorsPerAllocationUnit`.
    pub sectors_per_unit: u32,
    /// `BytesPerSector`.
    pub bytes_per_sector: u32,
    /// `DeviceType`.
    pub device_type: u32,
    /// `Characteristics`.
    pub characteristics: u32,
}

/// Serves one volume query into `buffer`.
///
/// Every volume class is treated as **all or nothing**, including the two whose label and name
/// are variable: a caller that receives half a volume label cannot tell how much of it it has,
/// and NT's own protocol for these classes is to report the size needed.  That is a decision,
/// stated here because the alternative -- truncating the label the way a file name is truncated
/// -- would be defensible and would disagree with what a caller expects.
#[must_use]
pub fn serve_volume(query: Query, facts: &VolumeFacts, buffer: &mut [u8]) -> Served {
    use crate::info::{FsAttributeInformation, FsDeviceInformation, FsSizeInformation, FsVolumeInformation};
    let bytes: Vec<u8> = match query {
        Query::FsFullSize => crate::info::FsFullSizeInformation {
            total_allocation_units: facts.total_units as i64,
            caller_available_allocation_units: facts.available_units as i64,
            actual_available_allocation_units: facts.available_units as i64,
            sectors_per_allocation_unit: facts.sectors_per_unit,
            bytes_per_sector: facts.bytes_per_sector,
        }
        .encode(),
        Query::FsSize => FsSizeInformation {
            total_allocation_units: facts.total_units as i64,
            available_allocation_units: facts.available_units as i64,
            sectors_per_allocation_unit: facts.sectors_per_unit,
            bytes_per_sector: facts.bytes_per_sector,
        }
        .encode(),
        Query::FsVolume => FsVolumeInformation {
            volume_creation_time: facts.creation_time,
            volume_serial_number: facts.serial,
            supports_objects: 0,
            volume_label: facts.label.clone(),
        }
        .encode(),
        Query::FsAttribute => FsAttributeInformation {
            file_system_attributes: facts.attributes,
            maximum_component_name_length: facts.component_name_limit,
            file_system_name: facts.file_system_name.clone(),
        }
        .encode(),
        Query::FsDevice => FsDeviceInformation {
            device_type: facts.device_type,
            characteristics: facts.characteristics,
        }
        .encode(),
        _ => return Served::needs(0),
    };
    if buffer.len() < bytes.len() {
        return Served::needs(bytes.len());
    }
    buffer[..bytes.len()].copy_from_slice(&bytes);
    Served::wrote(bytes.len())
}

/// Serves one fixed-size query into `buffer`.
///
/// `Query::Name` is handled by [`serve_name`], which truncates; passing it here serves the
/// length word alone, which is what a caller asking for an empty name would get.
#[must_use]
pub fn serve(query: Query, facts: &FileFacts, buffer: &mut [u8]) -> Served {
    let bytes: Vec<u8> = match query {
        Query::Basic => facts.basic.encode(),
        Query::Standard => facts.standard.encode(),
        Query::Internal => InternalInformation { index_number: facts.index as i64 }.encode(),
        Query::Ea => EaInformation { ea_size: facts.ea_size }.encode(),
        Query::NetworkOpen => NetworkOpenInformation {
            creation_time: facts.basic.creation_time,
            last_access_time: facts.basic.last_access_time,
            last_write_time: facts.basic.last_write_time,
            change_time: facts.basic.change_time,
            allocation_size: facts.standard.allocation_size,
            end_of_file: facts.standard.end_of_file,
            file_attributes: facts.basic.file_attributes,
        }
        .encode(),
        Query::AttributeTag => crate::info::AttributeTagInformation {
            file_attributes: facts.basic.file_attributes,
            reparse_tag: 0,
        }
        .encode(),
        Query::Access => AccessInformation { access_flags: facts.access }.encode(),
        Query::Mode => ModeInformation { mode: facts.mode }.encode(),
        Query::Alignment => AlignmentInformation { alignment_requirement: facts.alignment }.encode(),
        Query::Position => PositionInformation { current_byte_offset: facts.position }.encode(),
        Query::EndOfFile => EndOfFileInformation { end_of_file: facts.standard.end_of_file }.encode(),
        // **The name is variable-length and it is the *whole path*.**  This arm used to encode an
        // empty `NameInformation` -- four zero bytes and `STATUS_SUCCESS` -- so the I/O manager's name
        // query read a zero-length name, found no leading separator, and answered
        // `STATUS_OBJECT_PATH_INVALID`; `SeInitializeProcessAuditName` (`se/audit.c:153`) treats that
        // status as a kernel bug and asserts, which is where the boot died when `smss.exe` was
        // created from this volume.  Measured with a probe: the driver served `len=26 first=0x5c`
        // with `status=0x0 info=4`, i.e. the length word only.
        Query::Name => return serve_name(&facts.name, buffer),
        // The alternate name is the derived 8.3 name; when the directory could not be read there is
        // none, and answering the long name is what NT does for a file whose name already is 8.3.
        Query::AlternateName => {
            let answer = if facts.short_name.is_empty() { &facts.name } else { &facts.short_name };
            return serve_name(answer, buffer);
        }
        // A volume class belongs to `serve_volume`.  This function refuses it rather than
        // answering something of the wrong shape, and the two functions are exact inverses.
        Query::FsSize | Query::FsFullSize | Query::FsVolume | Query::FsAttribute | Query::FsDevice => {
            // Volume queries are answered by `serve_volume`; reaching here means a caller asked one
            // through the wrong path, and a zero-size answer is the honest one.
            return Served::needs(0);
        }
    };
    if buffer.len() < bytes.len() {
        // All or nothing: the caller is told the size to retry with, and its buffer is left
        // exactly as it was rather than holding a partly written structure.
        return Served::needs(bytes.len());
    }
    buffer[..bytes.len()].copy_from_slice(&bytes);
    Served::wrote(bytes.len())
}

/// A volume-relative path as a `FileNameInformation` name: **leading backslash, `\` separators,
/// UTF-16**.
///
/// The I/O manager appends a filesystem's `FileNameInformation` answer to the *device* name, and it
/// rejects an answer whose first character is not a path separator
/// (`IopQueryNameInternal`, `ntoskrnl/io/iomgr/file.c`: `LocalFileInfo->FileName[0] !=
/// OBJ_NAME_PATH_SEPARATOR` returns `STATUS_OBJECT_PATH_INVALID`).  Serving just the inode's own name
/// -- `smss.exe` -- is therefore wrong even though the inode does carry that much.
///
/// Measured: the first caller that asks is the audit name query for a process image
/// (`SeInitializeProcessAuditName`, `ntoskrnl/se/audit.c:153`), which treats the refusal as a kernel
/// bug and hits `ASSERT(FALSE)` -- the boot stopped when `smss.exe`, the first process image on this
/// volume, was created.
#[must_use]
pub fn path_name(relative: &[u8]) -> alloc::vec::Vec<u16> {
    let mut joined = alloc::vec::Vec::with_capacity(relative.len() + 1);
    if relative.first() != Some(&b'/') {
        joined.push(b'\\');
    }
    for &byte in relative {
        joined.push(if byte == b'/' { b'\\' } else { byte });
    }
    crate::dirquery::name_utf16(&joined)
}

/// Serves `FileNameInformation`, which truncates rather than refusing.
///
/// A shorter buffer gets as much of the name as fits **on a character boundary**, so
/// `FileNameLength` never describes half a UTF-16 unit, and the completion is
/// `STATUS_BUFFER_OVERFLOW` with `Information` set to the bytes actually written.  This is the
/// one class where a caller is expected to accept a partial answer.
#[must_use]
pub fn serve_name(name: &[u16], buffer: &mut [u8]) -> Served {
    // The length word first, then as much of the name as fits, rounded down to a whole
    // character.
    let room = buffer.len().saturating_sub(4) / 2;
    let take = name.len().min(room);
    let written = 4 + take * 2;
    if buffer.len() < 4 {
        // Not even the length fits: nothing can be described.
        return Served::needs(4 + name.len() * 2);
    }
    // **The length word describes the whole name even when the copy is truncated.**  The I/O
    // manager sizes its retry from this field (`IopQueryNameInternal`: `*ReturnLength +=
    // LocalFileInfo->FileNameLength`), so a truncated length makes it retry with a buffer that is
    // still too small; measured as two 8-byte queries in a row (`status=0x80000005 info=8`) and then
    // the audit assertion.
    buffer[..4].copy_from_slice(&((name.len() * 2) as u32).to_le_bytes());
    for (i, unit) in name.iter().take(take).enumerate() {
        buffer[4 + i * 2..4 + i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    if take == name.len() {
        Served::wrote(written)
    } else {
        Served { status: status::STATUS_BUFFER_OVERFLOW, information: written }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> FileFacts {
        FileFacts {
            basic: BasicInformation {
                creation_time: 1,
                last_access_time: 2,
                last_write_time: 3,
                change_time: 4,
                file_attributes: 0x20,
            },
            standard: StandardInformation {
                allocation_size: 8192,
                end_of_file: 11,
                number_of_links: 1,
                delete_pending: 0,
                directory: 0,
            },
            index: 42,
            ea_size: 0,
            access: 0x0012_0089,
            mode: 0,
            alignment: 0,
            position: 0,
            name: (0..300).map(|i| b'a' as u16 + (i % 26) as u16).collect(),
            short_name: Vec::new(),
        }
    }

    /// The alternate-name class answers the derived 8.3 name, and falls back to the long name when
    /// no short name was assigned (a plain 8.3 name, or a directory that could not be read).
    #[test]
    fn the_alternate_name_class_serves_the_derived_name() {
        let mut entry = facts();
        entry.short_name = "LONGFI~1.TXT".encode_utf16().collect();
        let mut buffer = [0u8; 1024];
        let served = serve(Query::AlternateName, &entry, &mut buffer);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
        assert_eq!(length, (entry.short_name.len() * 2) as u32);
        let text = String::from_utf16_lossy(
            &(0..entry.short_name.len())
                .map(|i| u16::from_le_bytes([buffer[4 + i * 2], buffer[5 + i * 2]]))
                .collect::<Vec<_>>(),
        );
        assert_eq!(text, "LONGFI~1.TXT");

        entry.short_name.clear();
        let served = serve(Query::AlternateName, &entry, &mut buffer);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
        assert_eq!(length as usize, entry.name.len() * 2, "no short name means the long name");
    }

    /// A buffer that fits gets the structure and a byte count; one that does not gets nothing,
    /// a warning, and the size to retry with.
    #[test]
    fn the_name_class_serves_the_whole_path_not_an_empty_structure() {
        // Measured: the driver answered `status=0x0 info=4` for a 26-unit name, because this class
        // was encoded as an empty fixed structure.  The kernel's name query then saw a zero-length
        // name and answered STATUS_OBJECT_PATH_INVALID, which the audit path asserts on.
        let mut facts = facts();
        facts.name = path_name(b"/ReactOS/System32/smss.exe");
        let mut buffer = [0u8; 128];
        let served = serve(Query::Name, &facts, &mut buffer);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        assert_eq!(served.information as usize, 4 + facts.name.len() * 2);
        assert_eq!(buffer[0..4], ((facts.name.len() * 2) as u32).to_le_bytes());
        assert_eq!(buffer[4], u16::from(b'\\') as u8);
        assert_eq!(buffer[5], 0);
        // A buffer with room for a prefix gets a truncated name and the overflow status, which is
        // this class's contract.
        let mut small = [0u8; 10];
        let truncated = serve(Query::Name, &facts, &mut small);
        assert_eq!(truncated.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(truncated.information as usize, 10);
        assert_eq!(small[4], u16::from(b'\\') as u8);
        // The length word still describes the WHOLE name: the I/O manager sizes its retry from it.
        assert_eq!(small[0..4], ((facts.name.len() * 2) as u32).to_le_bytes());
    }

    #[test]
    fn a_file_name_answer_starts_with_a_separator_and_is_volume_relative() {
        // The I/O manager rejects an answer whose first character is not a separator, so the name
        // this driver serves must always begin with one.
        assert_eq!(path_name(b"/ReactOS/System32/smss.exe"), crate::dirquery::name_utf16(b"\\ReactOS\\System32\\smss.exe"));
        // A path already carrying the leading separator does not get a second one.
        assert_eq!(path_name(b"ReactOS/smss.exe"), crate::dirquery::name_utf16(b"\\ReactOS\\smss.exe"));
        // The volume root is a single separator.
        assert_eq!(path_name(b"/"), crate::dirquery::name_utf16(b"\\"));
        assert_eq!(path_name(b""), crate::dirquery::name_utf16(b"\\"));
    }

    #[test]
    fn a_fixed_class_is_all_or_nothing() {
        let facts = facts();
        for (query, size) in [
            (Query::Basic, 40usize),
            (Query::Standard, 24),
            (Query::Internal, 8),
            (Query::Ea, 4),
            (Query::NetworkOpen, 56),
            (Query::Access, 4),
            (Query::Mode, 4),
            (Query::Alignment, 4),
            (Query::Position, 8),
            (Query::EndOfFile, 8),
        ] {
            assert_eq!(size_of_query(query), size, "{query:?}");
            let mut buffer = vec![0xAAu8; size];
            let served = serve(query, &facts, &mut buffer);
            assert_eq!(served.status, status::STATUS_SUCCESS, "{query:?}");
            assert_eq!(served.information, size, "{query:?}");
            assert!(buffer.iter().any(|b| *b != 0xAA), "{query:?} should have written something");

            // One byte short: nothing written, and the caller is told what it needs.
            let mut short = vec![0xAAu8; size - 1];
            let served = serve(query, &facts, &mut short);
            assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW, "{query:?}");
            assert_eq!(served.information, size, "{query:?} should report the size it needs");
            assert!(
                short.iter().all(|b| *b == 0xAA),
                "{query:?} wrote into a buffer it refused"
            );
            // An empty buffer is short too, and must not panic.
            let served = serve(query, &facts, &mut []);
            assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW, "{query:?}");
        }
    }

    /// The values that reach the buffer are the facts', and the two classes that repeat
    /// `EndOfFile` agree with each other.
    #[test]
    fn the_structures_carry_the_facts() {
        let facts = facts();
        let mut buffer = vec![0u8; 40];
        assert_eq!(serve(Query::Basic, &facts, &mut buffer).information, 40);
        assert_eq!(&buffer[..8], &1i64.to_le_bytes(), "CreationTime");
        assert_eq!(&buffer[32..36], &0x20u32.to_le_bytes(), "FileAttributes");

        let mut standard = vec![0u8; 24];
        serve(Query::Standard, &facts, &mut standard);
        assert_eq!(&standard[..8], &8192i64.to_le_bytes(), "AllocationSize");
        assert_eq!(&standard[8..16], &11i64.to_le_bytes(), "EndOfFile");

        let mut network = vec![0u8; 56];
        serve(Query::NetworkOpen, &facts, &mut network);
        assert_eq!(&network[32..40], &8192i64.to_le_bytes(), "AllocationSize, repeated");
        assert_eq!(&network[40..48], &11i64.to_le_bytes(), "EndOfFile, repeated");

        let mut internal = vec![0u8; 8];
        serve(Query::Internal, &facts, &mut internal);
        assert_eq!(&internal[..], &42i64.to_le_bytes(), "the inode number as the file id");
    }

    /// `FileNameInformation` truncates on a character boundary, warns, and reports what it
    /// wrote -- rather than refusing the way a fixed class does.
    #[test]
    fn a_name_is_truncated_on_a_character_boundary() {
        let facts = facts();
        let name = &facts.name;
        // Room for everything: success, and the length is the whole name in bytes.
        let mut roomy = vec![0u8; 4 + name.len() * 2];
        let served = serve_name(name, &mut roomy);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        assert_eq!(served.information, 4 + name.len() * 2);
        assert_eq!(&roomy[..4], &((name.len() * 2) as u32).to_le_bytes());
        assert_eq!(&roomy[4..6], &name[0].to_le_bytes());

        // Room for ten characters: ten are written, the length says twenty bytes, and the
        // completion warns instead of failing.
        // Twenty-four bytes is four for the length word plus ten characters (room =
        // (24 - 4) / 2 = 10), so ten are written and the length word says twenty bytes.
        // Getting this arithmetic right in the *test* took three attempts: the first indexed a
        // byte past a buffer sized exactly to the answer, and the second kept a ten-character
        // expectation after the buffer was enlarged to thirty, which holds thirteen.
        let mut small = vec![0xAAu8; 24];
        let served = serve_name(name, &mut small);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 24, "the bytes written, not the bytes wanted");
        // **The length word is the whole name, not what was copied.**  The I/O manager sizes its
        // retry from it, so a truncated value makes the retry too small -- measured as two 8-byte
        // name queries in a row followed by the audit assertion.  `information` is what says how
        // much of the name is in this buffer.
        assert_eq!(&small[..4], &((name.len() * 2) as u32).to_le_bytes());
        assert_eq!(&small[4..6], &name[0].to_le_bytes());
        assert_eq!(&small[22..24], &name[9].to_le_bytes());

        // And an odd buffer leaves its last byte alone, because a character needs two: 31
        // bytes is room for thirteen characters, ten of which... is twenty-six, written in
        // thirty bytes, leaving the thirty-first.
        let mut odd_tail = vec![0xAAu8; 31];
        let served = serve_name(name, &mut odd_tail);
        assert_eq!(served.information, 30, "13 characters and the length word");
        assert_eq!(&odd_tail[..4], &((name.len() * 2) as u32).to_le_bytes());
        assert_eq!(odd_tail[30], 0xAA, "the byte that could not hold half a character");

        // An *odd* buffer must not split a character.  Five bytes is the length word and one
        // spare byte, which cannot hold a two-byte character -- so zero characters is the
        // whole answer, and the length word says so.  (My first version of this assertion
        // expected one character in six bytes, which does not fit in five.)
        let mut odd = vec![0xAAu8; 5];
        let served = serve_name(name, &mut odd);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 4, "the length word, and nothing else");
        // No character was copied, but the length word still describes the whole name: the caller
        // sizes its retry from it, which is the whole point of reporting it here.
        assert_eq!(
            &odd[..4],
            &((name.len() * 2) as u32).to_le_bytes(),
            "the length word describes the whole name even when nothing was copied"
        );
        assert_eq!(odd[4], 0xAA, "and the spare byte is untouched");

        // Six bytes holds exactly one character, which is where the boundary is.
        let mut six = vec![0xAAu8; 6];
        let served = serve_name(name, &mut six);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 6, "one character: four for the length, two for it");
        assert_eq!(&six[..4], &((name.len() * 2) as u32).to_le_bytes());

        // And a buffer too small for even the length word writes nothing.
        let mut tiny = vec![0xAAu8; 3];
        let served = serve_name(name, &mut tiny);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 4 + name.len() * 2, "the size a full name needs");
        assert!(tiny.iter().all(|b| *b == 0xAA));
    }
    /// The volume classes, including the two whose label and name are variable.
    #[test]
    fn the_volume_classes_are_all_or_nothing() {
        let facts = VolumeFacts {
            creation_time: 7,
            serial: 0x1234_5678,
            label: "f2fsnt".encode_utf16().collect(),
            file_system_name: "F2FS".encode_utf16().collect(),
            // FILE_CASE_SENSITIVE_SEARCH | FILE_CASE_PRESERVED_NAMES | FILE_SUPPORTS_HARD_LINKS |
            // FILE_SUPPORTS_EXTENDED_ATTRIBUTES.  Hard links are claimed because they are served
            // (`FileLinkInformation`) and because the core writes the shape the Linux driver expects.
            attributes: 0x00c0_0003,
            component_name_limit: 255,
            total_units: 65536,
            available_units: 40000,
            units_per_segment: 512,
            sectors_per_unit: 8,
            bytes_per_sector: 512,
            // A disk device type, chosen by the caller rather than read from a header.
            device_type: 7,
            characteristics: 0,
        };
        // The size class: 24 bytes, and the units are the volume's.
        assert_eq!(size_of_query(Query::FsSize), 24);
        let mut buffer = vec![0u8; 24];
        let served = serve_volume(Query::FsSize, &facts, &mut buffer);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        assert_eq!(served.information, 24);
        assert_eq!(&buffer[..8], &65536i64.to_le_bytes(), "TotalAllocationUnits");
        assert_eq!(&buffer[8..16], &40000i64.to_le_bytes(), "AvailableAllocationUnits");
        assert_eq!(&buffer[16..20], &8u32.to_le_bytes(), "SectorsPerAllocationUnit");
        assert_eq!(&buffer[20..24], &512u32.to_le_bytes(), "BytesPerSector");

        // The full-size class: 32 bytes, and **this** is where free space comes from.  Refusing it is
        // what made `dir` print an absurd figure on ReactOS -- nothing was written and the caller
        // printed whatever its buffer held, exactly the way `DeleteFile` failed on a refused query.
        assert_eq!(size_of_query(Query::FsFullSize), 32);
        let mut full = vec![0u8; 32];
        let served = serve_volume(Query::FsFullSize, &facts, &mut full);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        assert_eq!(served.information, 32);
        assert_eq!(&full[..8], &65536i64.to_le_bytes(), "TotalAllocationUnits");
        assert_eq!(
            &full[8..16],
            &40000i64.to_le_bytes(),
            "CallerAvailableAllocationUnits: no quotas, so this is the volume's free figure"
        );
        assert_eq!(&full[16..24], &40000i64.to_le_bytes(), "ActualAvailableAllocationUnits");
        assert_eq!(&full[24..28], &8u32.to_le_bytes(), "SectorsPerAllocationUnit");
        assert_eq!(&full[28..32], &512u32.to_le_bytes(), "BytesPerSector");
        // The number a caller prints: free units times bytes per unit.  40000 * 8 * 512 = 160 MiB,
        // which is a plausible free figure for a 256 MiB volume -- and nothing like 1.4e19.
        let free_bytes = 40000u64 * 8 * 512;
        assert_eq!(free_bytes, 163_840_000);

        // The label class: 18 bytes plus the label, and nothing partial.
        let want = 18 + 12;
        assert_eq!(facts.label.len(), 6, "f2fsnt is six characters");
        let mut roomy = vec![0u8; want];
        let served = serve_volume(Query::FsVolume, &facts, &mut roomy);
        assert_eq!(served.status, status::STATUS_SUCCESS);
        assert_eq!(served.information, want);
        assert_eq!(&roomy[12..16], &12u32.to_le_bytes(), "VolumeLabelLength is in bytes");
        assert_eq!(&roomy[18..20], &(b'f' as u16).to_le_bytes(), "the label at 18");
        // One byte short: the caller is told the size and gets nothing.
        let mut short = vec![0xAAu8; want - 1];
        let served = serve_volume(Query::FsVolume, &facts, &mut short);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, want);
        assert!(short.iter().all(|b| *b == 0xAA), "and nothing is written");

        // The attribute class: 12 bytes plus the name.
        let mut attributes = vec![0u8; 12 + 8];
        let served = serve_volume(Query::FsAttribute, &facts, &mut attributes);
        assert_eq!(served.information, 20);
        assert_eq!(&attributes[..4], &0x00c0_0003u32.to_le_bytes(), "FileSystemAttributes");
        assert_eq!(&attributes[8..12], &8u32.to_le_bytes(), "FileSystemNameLength in bytes");
        assert_eq!(&attributes[12..14], &(b'F' as u16).to_le_bytes(), "F2FS at 12");

        // The device class: eight bytes, no variable part.
        assert_eq!(size_of_query(Query::FsDevice), 8);
        let mut device = vec![0u8; 8];
        serve_volume(Query::FsDevice, &facts, &mut device);
        // `DEVICE_TYPE` is the *driver's* to supply -- `FILE_DEVICE_DISK` is not in the headers
        // available here, so this test checks that the field round-trips rather than asserting
        // a value it cannot ground.  The driver sets it from its own knowledge of the device.
        assert_eq!(&device[..4], &facts.device_type.to_le_bytes());
        // And a file query is not a volume query: it is refused rather than mis-served.
        assert_eq!(serve_volume(Query::Basic, &facts, &mut device).information, 0);
    }


    /// `FileAttributeTagInformation`: eight bytes, and the class `DeleteFileW` asks first.
    ///
    /// Measured in the guest: `DeleteFileW` opens the file, calls
    /// `NtQueryInformationFile(handle, iosb, buf, 8, 0x23)` -- class 35 -- and tolerates only
    /// `STATUS_NOT_IMPLEMENTED`/`STATUS_BUFFER_OVERFLOW` from it.  Refusing the class is why every
    /// `DeleteFile` failed with `ERROR_INVALID_PARAMETER` before any disposition was sent; the
    /// disposition path itself was always fine (class 13 deletes, and the file leaves the medium).
    #[test]
    fn the_attribute_tag_class_answers_eight_bytes() {
        let facts = facts();
        assert_eq!(
            crate::classes::query_for(crate::classes::FILE_ATTRIBUTE_TAG_INFORMATION),
            Some(Query::AttributeTag),
            "the class DeleteFileW asks must be served, not refused"
        );
        let mut buffer = [0u8; 8];
        let served = serve(Query::AttributeTag, &facts, &mut buffer);
        assert_eq!(served.information, 8, "the structure is two ULONGs");
        assert_eq!(&buffer[..4], &facts.basic.file_attributes.to_le_bytes(), "FileAttributes");
        assert_eq!(&buffer[4..], &0u32.to_le_bytes(), "ReparseTag: this filesystem makes none");
        assert_eq!(size_of_query(Query::AttributeTag), 8, "and a sizing caller is told 8");
    }
}
