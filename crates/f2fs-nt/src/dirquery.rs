// SPDX-License-Identifier: GPL-2.0-only
//! Building the `FILE_BOTH_DIR_INFORMATION` chain that `IRP_MN_QUERY_DIRECTORY` returns.
//!
//! This is the most bug-prone part of a filesystem driver and the least forgiving: the caller
//! hands a buffer of a size it chose, expects a linked list of records inside it, and walks it
//! until a record says there are no more.  A driver that gets the chain wrong does not return
//! an error -- it hands the caller a loop, or a record whose name runs past the end.
//!
//! Four rules, all of them from the structure rather than from taste:
//!
//! * every record carries its own length in `NextEntryOffset`, **in bytes**, and the last one a
//!   caller sees carries **zero** -- that zero is the only terminator there is;
//! * each record begins **eight-byte aligned**, because it contains `LARGE_INTEGER`s, so a
//!   record is padded up to that boundary and the padding is part of it;
//! * the padding is *written*, not left stale.  The caller may hand back a buffer it has used
//!   before, and a record's padding is inside the record;
//! * `FileNameLength` is in **bytes**, not characters, which is the same trap that
//!   `VolumeLabelLength` and `FileSystemNameLength` set in [`crate::info`].
//!
//! What a driver does when the buffer fills is a convention rather than a layout rule, and it
//! is the one here: write as many whole records as fit, make the last of them terminate the
//! chain, and report how many.  Returning *nothing* because the buffer was too small for
//! everything would make the caller read the same directory forever.

use alloc::string::String;
use alloc::vec::Vec;

use crate::info::BothDirInformation;
use crate::status;

/// The alignment every record begins at, which is the alignment of the `LARGE_INTEGER`s inside.
pub const RECORD_ALIGNMENT: usize = 8;

/// Rounds `n` up to [`RECORD_ALIGNMENT`].
#[must_use]
pub const fn align_record(n: usize) -> usize {
    n.div_ceil(RECORD_ALIGNMENT) * RECORD_ALIGNMENT
}

/// The bytes one record occupies, its padding included.
#[must_use]
pub fn record_len(info: &BothDirInformation) -> usize {
    align_record(BothDirInformation::FILE_NAME_OFFSET + info.file_name.len() * 2)
}

/// What a query did with the buffer it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// Bytes written into the buffer: the records and their padding.
    pub written: usize,
    /// How many records were written.
    pub records: usize,
    /// What a buffer holding the whole listing would need.  NT's protocol does not carry this
    /// -- a caller discovers it by retrying -- so it is for the driver's own use.
    pub needed: usize,
}

/// The status a query returns: `STATUS_BUFFER_OVERFLOW` when not even one record fit, which is
/// a *warning*, and success otherwise.
#[must_use]
pub fn status_of(placed: &Placed) -> i32 {
    if placed.records == 0 {
        status::STATUS_BUFFER_OVERFLOW
    } else {
        status::STATUS_SUCCESS
    }
}

/// Writes as many records as fit, chained, into `buffer`.
///
/// Nothing is written when the first record does not fit, which is what makes
/// [`status_of`]'s `STATUS_BUFFER_OVERFLOW` honest rather than a report about a half-written
/// record.
#[must_use]
pub fn place(entries: &[BothDirInformation], buffer: &mut [u8]) -> Placed {
    let needed: usize = entries.iter().map(record_len).sum();
    let mut at = 0usize;
    let mut records = 0usize;
    let mut last_at = 0usize;
    for entry in entries {
        let len = record_len(entry);
        if at + len > buffer.len() {
            break;
        }
        let mut record = entry.clone();
        // Every record points forward; the last one written is zeroed afterwards, because
        // until the loop ends there is no way to know which that is.
        record.next_entry_offset = len as u32;
        let bytes = record.encode();
        buffer[at..at + bytes.len()].copy_from_slice(&bytes);
        // The padding is inside the record, so it is written rather than inherited from
        // whatever the caller's buffer held before.
        buffer[at + bytes.len()..at + len].fill(0);
        last_at = at;
        at += len;
        records += 1;
    }
    if records > 0 {
        // Zero *only* `NextEntryOffset`, which is the first four bytes: the terminator is a
        // field, not a padding byte, and rewriting more would be a place for a bug to hide.
        buffer[last_at..last_at + 4].copy_from_slice(&0u32.to_le_bytes());
    }
    Placed { written: at, records, needed }
}

/// An F2FS directory entry's name as UTF-16, which is what an NT record carries.
///
/// F2FS stores a name as bytes and nothing requires them to be valid UTF-8, while NT's names
/// are UTF-16.  A name that is not UTF-8 is therefore **replaced** rather than refused: a
/// volume can hold such a name, and a driver that refuses to list the directory it is in is
/// worse than one that lists it with a substitution character.
#[must_use]
pub fn name_utf16(name: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(name).encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::info::attribute;

    /// A record with a name of `n` characters.
    fn entry(index: u32, name_len: usize) -> BothDirInformation {
        BothDirInformation {
            next_entry_offset: 0,
            file_index: index,
            creation_time: 1,
            last_access_time: 2,
            last_write_time: 3,
            change_time: 4,
            end_of_file: 4096,
            allocation_size: 8192,
            file_attributes: attribute::ARCHIVE,
            ea_size: 0,
            short_name_length: 0,
            short_name: [0u16; 12],
            file_name: (0..name_len).map(|i| b'a' as u16 + i as u16).collect(),
        }
    }

    /// The length is the fixed part, the name in bytes, and the padding to the alignment.
    #[test]
    fn a_record_is_padded_to_eight_bytes() {
        assert_eq!(record_len(&entry(1, 1)), 96, "94 + 2 rounds up to 96");
        assert_eq!(record_len(&entry(1, 2)), 104, "94 + 4 rounds up to 104");
        assert_eq!(record_len(&entry(1, 3)), 104, "94 + 6 rounds up to 104");
        assert_eq!(record_len(&entry(1, 4)), 104, "94 + 8 is already aligned");
        assert_eq!(RECORD_ALIGNMENT, 8);
        for n in 1..20 {
            assert_eq!(record_len(&entry(1, n)) % 8, 0, "name of {n}");
        }
    }

    /// The chain: each record's offset is its own length in bytes, and the last is zero.
    #[test]
    fn the_records_form_a_chain_that_ends_in_zero() {
        let entries = [entry(1, 1), entry(2, 2), entry(3, 4)];
        let mut buffer = vec![0u8; 4096];
        let placed = place(&entries, &mut buffer);
        assert_eq!(placed.records, 3);
        assert_eq!(placed.written, 96 + 104 + 104);
        assert_eq!(placed.needed, placed.written, "everything fitted");

        let offset = |at: usize| u32::from_le_bytes([buffer[at], buffer[at + 1], buffer[at + 2], buffer[at + 3]]);
        assert_eq!(offset(0), 96, "the first points past itself");
        assert_eq!(offset(96), 104, "the second likewise");
        assert_eq!(offset(200), 0, "and the last terminates the walk");

        // The records are where the chain says they are, and they are the entries asked for.
        for (at, want) in [(0usize, 1u32), (96, 2), (200, 3)] {
            assert_eq!(u32::from_le_bytes([buffer[at + 4], buffer[at + 5], buffer[at + 6], buffer[at + 7]]), want);
        }
        // `FileNameLength` is bytes, at its offset, in the first record.
        let name_len = u32::from_le_bytes([buffer[60], buffer[61], buffer[62], buffer[63]]);
        assert_eq!(name_len, 2, "one character is two bytes");
    }

    /// A buffer that fits two of three writes two, terminates the chain, and reports the size a
    /// full listing would need.
    #[test]
    fn a_buffer_that_fits_some_writes_those_and_terminates() {
        let entries = [entry(1, 1), entry(2, 2), entry(3, 4)];
        let mut buffer = vec![0u8; 96 + 104];
        let placed = place(&entries, &mut buffer);
        assert_eq!(placed.records, 2);
        assert_eq!(placed.written, 200);
        assert_eq!(placed.needed, 304, "the third record would need 104 more");
        assert_eq!(status_of(&placed), status::STATUS_SUCCESS);
        let offset = |at: usize| u32::from_le_bytes([buffer[at], buffer[at + 1], buffer[at + 2], buffer[at + 3]]);
        assert_eq!(offset(0), 96);
        assert_eq!(offset(96), 0, "the last one *written* terminates, even though more remain");
    }

    /// A buffer too small for even one record writes nothing at all, and says so with a
    /// warning status rather than an error.
    #[test]
    fn a_buffer_too_small_for_one_record_writes_nothing() {
        let entries = [entry(1, 4)];
        let mut buffer = [0xAAu8; 103]; // one byte short of the 104 the record needs
        let placed = place(&entries, &mut buffer);
        assert_eq!(placed.records, 0);
        assert_eq!(placed.written, 0);
        assert_eq!(placed.needed, 104);
        assert_eq!(status_of(&placed), status::STATUS_BUFFER_OVERFLOW);
        assert!(buffer.iter().all(|b| *b == 0xAA), "the caller's buffer is untouched");
    }

    /// A record's padding is written, not inherited: the caller may hand back a buffer it has
    /// used before, and the padding is inside the record.
    #[test]
    fn the_padding_is_zeroed_rather_than_left_stale() {
        let entries = [entry(1, 3), entry(2, 3)];
        let mut buffer = vec![0xAAu8; 4096];
        let placed = place(&entries, &mut buffer);
        assert_eq!(placed.records, 2);
        // 94 + 6 = 100, padded to 104: bytes 100..104 of each record must be zero.
        for at in [0usize, 104] {
            assert!(
                buffer[at + 100..at + 104].iter().all(|b| *b == 0),
                "the padding of the record at {at}"
            );
            assert_eq!(buffer[at + 94], b'a', "and its name is still there");
        }
    }

    /// A name that is not UTF-8 is replaced rather than refused, and nothing panics.
    #[test]
    fn a_name_that_is_not_utf8_is_replaced() {
        assert_eq!(name_utf16(b"ab"), vec![0x61, 0x62]);
        let lossy = name_utf16(&[0x61, 0xFF, 0x62]);
        assert_eq!(lossy.len(), 3, "one replacement character for the bad byte");
        assert_eq!(lossy[0], 0x61);
        assert_eq!(lossy[1], 0xFFFD);
        assert_eq!(lossy[2], 0x62);
        assert!(name_utf16(&[]).is_empty());
    }
}
