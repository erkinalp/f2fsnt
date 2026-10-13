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
        Query::Position | Query::EndOfFile => 8,
        // The fixed part of the name class; the name itself is the variable part.
        Query::Name => 4,
    }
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
        Query::Access => AccessInformation { access_flags: facts.access }.encode(),
        Query::Mode => ModeInformation { mode: facts.mode }.encode(),
        Query::Alignment => AlignmentInformation { alignment_requirement: facts.alignment }.encode(),
        Query::Position => PositionInformation { current_byte_offset: facts.position }.encode(),
        Query::EndOfFile => EndOfFileInformation { end_of_file: facts.standard.end_of_file }.encode(),
        Query::Name => crate::info::NameInformation { file_name: Vec::new() }.encode(),
    };
    if buffer.len() < bytes.len() {
        // All or nothing: the caller is told the size to retry with, and its buffer is left
        // exactly as it was rather than holding a partly written structure.
        return Served::needs(bytes.len());
    }
    buffer[..bytes.len()].copy_from_slice(&bytes);
    Served::wrote(bytes.len())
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
    if buffer.len() < written {
        return Served::needs(4 + name.len() * 2);
    }
    buffer[..4].copy_from_slice(&((take * 2) as u32).to_le_bytes());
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
        }
    }

    /// A buffer that fits gets the structure and a byte count; one that does not gets nothing,
    /// a warning, and the size to retry with.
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
        assert_eq!(&small[..4], &20u32.to_le_bytes());
        assert_eq!(&small[4..6], &name[0].to_le_bytes());
        assert_eq!(&small[22..24], &name[9].to_le_bytes());

        // And an odd buffer leaves its last byte alone, because a character needs two: 31
        // bytes is room for thirteen characters, ten of which... is twenty-six, written in
        // thirty bytes, leaving the thirty-first.
        let mut odd_tail = vec![0xAAu8; 31];
        let served = serve_name(name, &mut odd_tail);
        assert_eq!(served.information, 30, "13 characters and the length word");
        assert_eq!(&odd_tail[..4], &26u32.to_le_bytes());
        assert_eq!(odd_tail[30], 0xAA, "the byte that could not hold half a character");

        // An *odd* buffer must not split a character.  Five bytes is the length word and one
        // spare byte, which cannot hold a two-byte character -- so zero characters is the
        // whole answer, and the length word says so.  (My first version of this assertion
        // expected one character in six bytes, which does not fit in five.)
        let mut odd = vec![0xAAu8; 5];
        let served = serve_name(name, &mut odd);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 4, "the length word, and nothing else");
        assert_eq!(&odd[..4], &0u32.to_le_bytes(), "the name is empty, not halved");
        assert_eq!(odd[4], 0xAA, "and the spare byte is untouched");

        // Six bytes holds exactly one character, which is where the boundary is.
        let mut six = vec![0xAAu8; 6];
        let served = serve_name(name, &mut six);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 6, "one character: four for the length, two for it");
        assert_eq!(&six[..4], &2u32.to_le_bytes());

        // And a buffer too small for even the length word writes nothing.
        let mut tiny = vec![0xAAu8; 3];
        let served = serve_name(name, &mut tiny);
        assert_eq!(served.status, status::STATUS_BUFFER_OVERFLOW);
        assert_eq!(served.information, 4 + name.len() * 2, "the size a full name needs");
        assert!(tiny.iter().all(|b| *b == 0xAA));
    }
}
