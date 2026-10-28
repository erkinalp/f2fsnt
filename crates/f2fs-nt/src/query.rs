// SPDX-License-Identifier: GPL-2.0-only
//! Filling the `FILE_*_INFORMATION` classes from a mounted inode.
//!
//! This is the substance of `IRP_MJ_QUERY_INFORMATION`, and unlike the IRP plumbing beneath it
//! it is arithmetic over `f2fs-core`'s own structures -- so it compiles, and is tested, on any
//! host.  The dispatch table in [`crate::majors`] reports these handlers as `Scaffold` still,
//! because a handler also has to read the caller's buffer and set an `IO_STATUS_BLOCK`; what
//! is here is the part that must not be wrong, which is what the numbers mean.
//!
//! Three mappings are decisions rather than translations, and each is written down because the
//! alternative is a plausible mistake:
//!
//! * **`AllocationSize` is `i_blocks` in bytes.**  F2FS counts `i_blocks` in *blocks* of the
//!   volume's size, not in 512-byte units as some filesystems do, so the multiplication is by
//!   4096.  Reporting the count itself, or multiplying by 512, gives a number that is wrong by
//!   a factor a caller will believe;
//! * **a symlink is `FILE_ATTRIBUTE_REPARSE_POINT`**, not a directory and not a plain file,
//!   which is what makes NT's own symlink handling reach the F2FS link at all;
//! * **a file with no write bit at all is `FILE_ATTRIBUTE_READONLY`.**  POSIX expresses that
//!   in the mode, NT in the attribute, and a volume mounted from Linux carries the former.
//!
//! Not translated, and deliberately: NT has no owner-of-file attribute, and F2FS's uid and gid
//! are reported through security rather than here.

use f2fs_core::fs::Inode;
use f2fs_core::layout::F2FS_NAME_LEN;

use crate::info::{
    attribute, nt_time, nt_time_with_nanos, BasicInformation, EaInformation, InternalInformation,
    NetworkOpenInformation, StandardInformation, NT_EPOCH_OFFSET_100NS,
};

/// The size of a block, which is the unit `i_blocks` is counted in.
const BLOCK_SIZE: u64 = 4096;

/// `S_IFMT`, and the two file-type bits this module needs.
///
/// `u16`, because that is what `i_mode` is on disk: F2FS stores the mode in two bytes, and a
/// `u32` here does not compile rather than silently comparing the wrong width.
const S_IFMT: u16 = 0o170000;
/// `S_IFLNK`.
const S_IFLNK: u16 = 0o120000;
/// The three write bits of a POSIX mode.
const S_IWUSR_GROUP_OTHER: u16 = 0o222;

/// The `FILE_ATTRIBUTE_*` value an inode maps to.
///
/// A plain file gets `ARCHIVE`, which is what every writable file on a Windows volume carries;
/// a directory gets `DIRECTORY`; a symlink gets `REPARSE_POINT` so the I/O manager performs
/// the path resolution instead of returning the link's own bytes.
#[must_use]
pub fn attributes_of(inode: &Inode) -> u32 {
    let mut attributes = match inode.i.i_mode & S_IFMT {
        S_IFLNK => attribute::REPARSE_POINT,
        _ if inode.is_dir() => attribute::DIRECTORY,
        _ => attribute::ARCHIVE,
    };
    if inode.i.i_mode & S_IWUSR_GROUP_OTHER == 0 {
        attributes |= attribute::READONLY;
    }
    attributes
}

/// The attributes a caller sees: what the inode derives, plus the presentation bits a volume may carry.
///
/// `DIRECTORY` and `REPARSE_POINT` come from the inode and are never overridden; `READONLY` is a permission and
/// is kept in the mode; the rest -- HIDDEN, SYSTEM, ARCHIVE, TEMPORARY -- are presentation data kept in the
/// `user.dos_attributes` xattr, because F2FS has no DOS attribute field and inventing one from mode bits would
/// change what Linux enforces.  **HIDDEN does not hide anything here**: NT's HIDDEN is presentation data, and a
/// filesystem that made a file invisible to other accounts would break backup, indexing and every program that
/// sets HIDDEN and then opens the file by name.
#[must_use]
pub fn with_stored(derived: u32, stored: Option<u32>) -> u32 {
    let Some(word) = stored else {
        return derived;
    };
    const PRESENTATION: u32 = attribute::HIDDEN | attribute::SYSTEM | attribute::ARCHIVE | attribute::NORMAL;
    const FROM_INODE: u32 = attribute::DIRECTORY | attribute::REPARSE_POINT | attribute::READONLY;
    (derived & FROM_INODE) | (word & PRESENTATION) | (derived & !(FROM_INODE | PRESENTATION))
}

/// The allocated size in bytes: `i_blocks`, counted in blocks rather than sectors.
#[must_use]
pub fn allocation_size(inode: &Inode) -> u64 {
    inode.i.i_blocks.saturating_mul(BLOCK_SIZE)
}

/// `FILE_BASIC_INFORMATION` for an inode.
#[must_use]
pub fn basic(inode: &Inode, stored_dos: Option<u32>) -> BasicInformation {
    // **Both fields.**  The inode carries seconds *and* nanoseconds; reading only the seconds was this
    // driver's choice, and it made a caller's 100 ns precision disappear between `SetFileTime` and the
    // query that reads it back.
    BasicInformation {
        creation_time: nt_time_with_nanos(inode.i.i_ctime as i64, inode.i.i_ctime_nsec),
        last_access_time: nt_time_with_nanos(inode.i.i_atime as i64, inode.i.i_atime_nsec),
        last_write_time: nt_time_with_nanos(inode.i.i_mtime as i64, inode.i.i_mtime_nsec),
        // F2FS has one timestamp for attribute changes and creation alike; NT wants both, and
        // repeating the change time is the honest answer rather than inventing a fourth.
        change_time: nt_time_with_nanos(inode.i.i_ctime as i64, inode.i.i_ctime_nsec),
        file_attributes: with_stored(attributes_of(inode), stored_dos),
    }
}

/// `FILE_STANDARD_INFORMATION` for an inode.
#[must_use]
pub fn standard(inode: &Inode) -> StandardInformation {
    StandardInformation {
        allocation_size: allocation_size(inode) as i64,
        end_of_file: inode.i.i_size as i64,
        number_of_links: inode.i.i_links,
        delete_pending: 0,
        directory: u8::from(inode.is_dir()),
    }
}

/// `FILE_INTERNAL_INFORMATION` for an inode: its identity, which is the inode number.
#[must_use]
pub fn internal(inode: &Inode) -> InternalInformation {
    InternalInformation { index_number: i64::from(inode.ino) }
}

/// `FILE_NETWORK_OPEN_INFORMATION` for an inode.
#[must_use]
pub fn network_open(inode: &Inode, stored_dos: Option<u32>) -> NetworkOpenInformation {
    let basic = basic(inode, stored_dos);
    NetworkOpenInformation {
        creation_time: basic.creation_time,
        last_access_time: basic.last_access_time,
        last_write_time: basic.last_write_time,
        change_time: basic.change_time,
        allocation_size: allocation_size(inode) as i64,
        end_of_file: inode.i.i_size as i64,
        file_attributes: basic.file_attributes,
    }
}

/// `FILE_EA_INFORMATION`: the bytes this file's extended attributes occupy.
///
/// Reported as the *encoded stream's* length, not the number of attributes, because that is
/// what a caller asking for `FileEaInformation` is sizing a buffer for.  `None` means the
/// inode has no xattrs, which is zero bytes rather than an error.
#[must_use]
pub fn ea(encoded_stream_len: Option<usize>) -> EaInformation {
    EaInformation { ea_size: encoded_stream_len.unwrap_or(0) as u32 }
}

/// The largest name an F2FS directory entry can hold, as a count of `WCHAR`s.
pub const MAXIMUM_COMPONENT_NAME_LENGTH: u32 = F2FS_NAME_LEN as u32;

/// The NT epoch offset, re-exported so a caller can convert without naming [`crate::info`].
pub const NT_EPOCH: i64 = NT_EPOCH_OFFSET_100NS;

#[cfg(test)]
mod tests {
    use super::*;

    /// The two pure conversions this module owns, and the name limit.
    ///
    /// The *mappings* are not tested here on purpose: `attributes_of` and `allocation_size`
    /// take an `Inode`, and a synthetic one would be a struct this crate cannot even name the
    /// layout type of.  They are asserted instead -- on real inodes, against what `dump.f2fs`
    /// decodes -- by `the_information_classes_agree_with_dump_f2fs` in the oracle suite, which
    /// is a stronger test than anything a hand-built inode could give.
    #[test]
    fn the_pure_conversions_are_right() {
        assert_eq!(ea(None).ea_size, 0);
        assert_eq!(ea(Some(40)).ea_size, 40);
        assert_eq!(MAXIMUM_COMPONENT_NAME_LENGTH, F2FS_NAME_LEN as u32);
        assert_eq!(NT_EPOCH, 116_444_736_000_000_000);
        // `nt_time` is the epoch plus ten million ticks per second.
        assert_eq!(nt_time(0), NT_EPOCH);
        assert_eq!(nt_time(2), NT_EPOCH + 20_000_000);
    }
}
