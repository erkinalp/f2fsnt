// SPDX-License-Identifier: GPL-2.0-only
//! The information-class numbers, and which of them this driver answers.
//!
//! These constants were **generated from ReactOS's headers**, not transcribed:
//! `sdk/include/xdk/iotypes.h` declares `FILE_INFORMATION_CLASS` at line 1256 and `FSINFOCLASS` at
//! line 1380, and the values below are that enumeration's implicit numbering.  The extraction
//! stops at the first `#if` in the enumeration, because everything after it depends on
//! `NTDDI_VERSION`.
//!
//! **Three classes were measured rather than generated, and say so.**  `FileAttributeTagInformation`,
//! `FileDispositionInformationEx` and the legacy `FileDispositionInformation` are the classes that a
//! caller turned out to need and that the pre-`#if` region does not supply (the Ex form is
//! version-guarded there).  They were measured the way everything else in this crate is: a C probe
//! compiled against mingw's DDK, which on both i386 and x86-64 gives `0x23`, `0x40` and `0x0d` -- the
//! numbers the guest's own traces showed.  The paragraph above used to claim that *every* class this
//! driver serves came from before the `#if`, which stopped being true when those three landed.
//!
//! The mapping is the decision layer of `IRP_MJ_QUERY_INFORMATION`, `IRP_MJ_QUERY_VOLUME_INFORMATION`
//! and `IRP_MN_QUERY_DIRECTORY`: given a class number, which of [`crate::serve`]'s queries answers
//! it, or no answer at all.  A driver that guesses here hands a caller a structure of the wrong
//! shape, which is worse than refusing -- so an unmapped class is refused with
//! `STATUS_INVALID_INFO_CLASS`, whose value is also the header's.

use crate::serve::Query;
use crate::status;

/// `FileDirectoryInformation`.
pub const FILE_DIRECTORY_INFORMATION: u32 = 1;
/// `FileFullDirectoryInformation`.
pub const FILE_FULL_DIRECTORY_INFORMATION: u32 = 2;
/// `FileBothDirectoryInformation`.
pub const FILE_BOTH_DIRECTORY_INFORMATION: u32 = 3;
/// `FileBasicInformation`.
pub const FILE_BASIC_INFORMATION: u32 = 4;
/// `FileStandardInformation`.
pub const FILE_STANDARD_INFORMATION: u32 = 5;
/// `FileInternalInformation`.
pub const FILE_INTERNAL_INFORMATION: u32 = 6;
/// `FileEaInformation`.
pub const FILE_EA_INFORMATION: u32 = 7;
/// `FileAccessInformation`.
pub const FILE_ACCESS_INFORMATION: u32 = 8;
/// `FileNameInformation`.
pub const FILE_NAME_INFORMATION: u32 = 9;
/// `FileRenameInformation` -- measured `0x0a` from the DDK, and the class a rename sends.
pub const FILE_RENAME_INFORMATION: u32 = 10;
/// `FileLinkInformation` -- measured `0x0b`, and the class a hard link sends.  Its structure is
/// `FILE_LINK_INFORMATION`, which has the same shape as `FILE_RENAME_INFORMATION` (measured on both
/// architectures rather than assumed: `0/4/8/12` on i386 and `0/8/16/20` on x86-64, sizes 16 and 24).
pub const FILE_LINK_INFORMATION: u32 = 11;
/// `FileDispositionInformation`.
pub const FILE_DISPOSITION_INFORMATION: u32 = 13;
/// `FileDispositionInformationEx` -- the class a modern caller sends.
///
/// Measured against the DDK headers with the same probe the rest of this module uses (the value is
/// `0x40`, and the legacy `FileDispositionInformation` above is `0x0d`), and the dword it carries is a
/// flag word rather than a byte.
///
/// **It is not why `DeleteFile` failed on ReactOS**, though an earlier version of this comment said so:
/// ReactOS's `DeleteFileW` never reached a disposition at all.  It opens the file, queries
/// [`FILE_ATTRIBUTE_TAG_INFORMATION`] and tolerates only two statuses from that query, so refusing the
/// *query* is what produced `ERROR_INVALID_PARAMETER` -- measured by disassembling the guest's own
/// `kernel32.dll` and by the absence of any `IRP_MJ_SET_INFORMATION` for a `DeleteFile`.
pub const FILE_DISPOSITION_INFORMATION_EX: u32 = 64;
/// `FileNameInformation`'s sibling for positions; kept next to it for the same reason.
///
/// `FilePositionInformation`.
pub const FILE_POSITION_INFORMATION: u32 = 14;
/// `FileAttributeTagInformation` -- what `DeleteFileW` asks before it deletes anything.
pub const FILE_ATTRIBUTE_TAG_INFORMATION: u32 = 35;
/// `FileFullEaInformation`.
pub const FILE_FULL_EA_INFORMATION: u32 = 15;
/// `FileAlternateNameInformation` -- the derived 8.3 name, which is never stored on F2FS.
pub const FILE_ALTERNATE_NAME_INFORMATION: u32 = 21;
/// `FileModeInformation`.
pub const FILE_MODE_INFORMATION: u32 = 16;
/// `FileAlignmentInformation`.
pub const FILE_ALIGNMENT_INFORMATION: u32 = 17;
/// `FileEndOfFileInformation`.
pub const FILE_END_OF_FILE_INFORMATION: u32 = 20;

/// `FileAllocationInformation`, the class **`SetEndOfFile` sends after the end-of-file one**.
///
/// `ndk/iotypes.h:469-470` numbers this 19 and the end-of-file class 20, and
/// `dll/win32/kernel32/client/file/fileinfo.c:943-1005` sends both -- the position query, then the end of file,
/// then this.  Refusing it was what made every `SetEndOfFile` fail on the guest.
pub const FILE_ALLOCATION_INFORMATION: u32 = 19;
/// `FileNetworkOpenInformation`.
pub const FILE_NETWORK_OPEN_INFORMATION: u32 = 34;
/// `FileIdBothDirectoryInformation`.
pub const FILE_ID_BOTH_DIRECTORY_INFORMATION: u32 = 37;

/// `FileFsVolumeInformation`.
pub const FILE_FS_VOLUME_INFORMATION: u32 = 1;
/// `FileFsLabelInformation`.
pub const FILE_FS_LABEL_INFORMATION: u32 = 2;
/// `FileFsSizeInformation`.
pub const FILE_FS_SIZE_INFORMATION: u32 = 3;
/// `FileFsDeviceInformation`.
pub const FILE_FS_DEVICE_INFORMATION: u32 = 4;
/// `FileFsAttributeInformation`.
pub const FILE_FS_ATTRIBUTE_INFORMATION: u32 = 5;
/// `FileFsControlInformation`.
pub const FILE_FS_CONTROL_INFORMATION: u32 = 6;
/// `FileFsFullSizeInformation`.
pub const FILE_FS_FULL_SIZE_INFORMATION: u32 = 7;
/// `FileFsObjectIdInformation`.
pub const FILE_FS_OBJECT_ID_INFORMATION: u32 = 8;

/// The query that answers a `FILE_INFORMATION_CLASS`, if this driver answers it.
///
/// `FileBothDirectoryInformation` is deliberately **not** here: a directory enumeration is not a
/// fixed query, and [`crate::dirquery`] answers it.
#[must_use]
pub const fn query_for(class: u32) -> Option<Query> {
    match class {
        FILE_BASIC_INFORMATION => Some(Query::Basic),
        FILE_STANDARD_INFORMATION => Some(Query::Standard),
        FILE_INTERNAL_INFORMATION => Some(Query::Internal),
        FILE_EA_INFORMATION => Some(Query::Ea),
        FILE_ACCESS_INFORMATION => Some(Query::Access),
        FILE_MODE_INFORMATION => Some(Query::Mode),
        FILE_ALIGNMENT_INFORMATION => Some(Query::Alignment),
        FILE_POSITION_INFORMATION => Some(Query::Position),
        FILE_END_OF_FILE_INFORMATION => Some(Query::EndOfFile),
        FILE_NAME_INFORMATION => Some(Query::Name),
        FILE_NETWORK_OPEN_INFORMATION => Some(Query::NetworkOpen),
        FILE_ATTRIBUTE_TAG_INFORMATION => Some(Query::AttributeTag),
        FILE_ALTERNATE_NAME_INFORMATION => Some(Query::AlternateName),
        _ => None,
    }
}

/// The query that answers an `FS_INFORMATION_CLASS`, if this driver answers it.
#[must_use]
pub const fn volume_query_for(class: u32) -> Option<Query> {
    match class {
        FILE_FS_SIZE_INFORMATION => Some(Query::FsSize),
        // The class that reports free space.  Refusing it is what made `dir` print an absurd figure.
        FILE_FS_FULL_SIZE_INFORMATION => Some(Query::FsFullSize),
        FILE_FS_VOLUME_INFORMATION => Some(Query::FsVolume),
        FILE_FS_ATTRIBUTE_INFORMATION => Some(Query::FsAttribute),
        FILE_FS_DEVICE_INFORMATION => Some(Query::FsDevice),
        _ => None,
    }
}

/// Whether a `FILE_INFORMATION_CLASS` asks for a directory enumeration.
///
/// Only the *both*-directory shape is answered.  `FileDirectoryInformation` and
/// `FileFullDirectoryInformation` are records of different layouts, and returning one where a
/// caller asked for another is a buffer overrun in the caller rather than an error here.
#[must_use]
pub const fn serves_directory(class: u32) -> bool {
    class == FILE_BOTH_DIRECTORY_INFORMATION
}

/// The flags of `FILE_DISPOSITION_INFORMATION_EX` (`winbase.h:3227-3233`, measured).
pub const FILE_DISPOSITION_FLAG_DELETE: u32 = 0x0000_0001;
/// Mark the delete but act when the handle closes.
pub const FILE_DISPOSITION_FLAG_ON_CLOSE: u32 = 0x0000_0008;
/// Delete immediately, whatever other handles are open -- which is what this driver already does.
pub const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: u32 = 0x0000_0002;

/// Decodes `FileDispositionInformationEx`'s flag word into "delete this name now", or a refusal.
///
/// Kept as a pure function because it is the whole semantic content of the class and an IRP is not
/// needed to test it.
///
/// * `FILE_DISPOSITION_FLAG_DELETE` is the answer: set means delete, clear means "do not delete", and
///   clearing it on a name that was not marked is a no-op rather than an error.
/// * **`ON_CLOSE` is refused**, not honoured.  This driver deletes immediately -- the open handle holds
///   the inode, not the dentry -- so "delete when the handle closes" would become "delete now, while the
///   caller is still using it".  A named refusal is better than a deletion that happens too early, and
///   `IRP_MJ_CLEANUP` is where it would be honoured if it ever is.
/// * `POSIX_SEMANTICS` needs no work: immediate deletion is what it asks for.
/// * `FORCE_IMAGE_SECTION_CHECK` and `IGNORE_READONLY_ATTRIBUTE` change nothing here: this driver has no
///   image sections, and `remove` does not consult the read-only attribute.  They are accepted rather
///   than refused for that reason, stated so the next reader does not read the silence as an oversight.
///
/// # Errors
/// `STATUS_NOT_SUPPORTED` for `ON_CLOSE`.
pub fn disposition_ex(flags: u32) -> core::result::Result<bool, i32> {
    if flags & FILE_DISPOSITION_FLAG_ON_CLOSE != 0 {
        return Err(crate::status::STATUS_NOT_SUPPORTED);
    }
    Ok(flags & FILE_DISPOSITION_FLAG_DELETE != 0)
}

/// The status for a class with no mapping: `STATUS_INVALID_INFO_CLASS`, from the header.
#[must_use]
pub const fn unserved_class() -> i32 {
    status::STATUS_INVALID_INFO_CLASS
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers are the header's.  If one of these ever changes, it changes here, and this
    /// test is the reason someone notices.
    #[test]
    fn the_class_numbers_are_the_headers() {
        // `sdk/include/xdk/iotypes.h`, `FILE_INFORMATION_CLASS` at line 1256.
        assert_eq!(FILE_DIRECTORY_INFORMATION, 1);
        assert_eq!(FILE_FULL_DIRECTORY_INFORMATION, 2);
        assert_eq!(FILE_BOTH_DIRECTORY_INFORMATION, 3);
        assert_eq!(FILE_BASIC_INFORMATION, 4);
        assert_eq!(FILE_STANDARD_INFORMATION, 5);
        assert_eq!(FILE_INTERNAL_INFORMATION, 6);
        assert_eq!(FILE_EA_INFORMATION, 7);
        assert_eq!(FILE_ACCESS_INFORMATION, 8);
        assert_eq!(FILE_NAME_INFORMATION, 9);
        assert_eq!(FILE_DISPOSITION_INFORMATION, 13);
        assert_eq!(FILE_DISPOSITION_INFORMATION_EX, 64);
        assert_eq!(FILE_DISPOSITION_FLAG_DELETE, 0x1);
        assert_eq!(FILE_DISPOSITION_FLAG_ON_CLOSE, 0x8);
        assert_eq!(FILE_POSITION_INFORMATION, 14);
        assert_eq!(FILE_MODE_INFORMATION, 16);
        assert_eq!(FILE_ALIGNMENT_INFORMATION, 17);
        assert_eq!(FILE_END_OF_FILE_INFORMATION, 20);
        assert_eq!(FILE_NETWORK_OPEN_INFORMATION, 34);
        assert_eq!(FILE_ATTRIBUTE_TAG_INFORMATION, 35);
        assert_eq!(FILE_ID_BOTH_DIRECTORY_INFORMATION, 37);
        // `FSINFOCLASS` at line 1380.
        assert_eq!(FILE_FS_VOLUME_INFORMATION, 1);
        assert_eq!(FILE_FS_LABEL_INFORMATION, 2);
        assert_eq!(FILE_FS_SIZE_INFORMATION, 3);
        assert_eq!(FILE_FS_DEVICE_INFORMATION, 4);
        assert_eq!(FILE_FS_ATTRIBUTE_INFORMATION, 5);
    }

    /// Every class this driver claims maps to the query that answers it, and the ones it does
    /// not claim are refused rather than answered with something of the wrong shape.
    #[test]
    /// `SetEndOfFile` is three requests on ReactOS, and this is the third: the position, the end of file, then
    /// the allocation size (`dll/win32/kernel32/client/file/fileinfo.c:943-1005`).  Its number comes from
    /// `ndk/iotypes.h:469`, one below the end-of-file class, and a driver that refuses it breaks `SetEndOfFile`
    /// entirely -- measured as win32=87 on every file, in both write modes.
    #[test]
    fn the_allocation_class_sits_below_the_end_of_file_one() {
        assert_eq!(FILE_ALLOCATION_INFORMATION, 19);
        assert_eq!(FILE_END_OF_FILE_INFORMATION, 20);
        assert_eq!(unserved_class(), status::STATUS_INVALID_INFO_CLASS);
    }

    #[test]
    fn the_classes_map_or_are_refused() {
        assert_eq!(query_for(FILE_BASIC_INFORMATION), Some(Query::Basic));
        assert_eq!(query_for(FILE_STANDARD_INFORMATION), Some(Query::Standard));
        assert_eq!(query_for(FILE_INTERNAL_INFORMATION), Some(Query::Internal));
        assert_eq!(query_for(FILE_EA_INFORMATION), Some(Query::Ea));
        assert_eq!(query_for(FILE_NETWORK_OPEN_INFORMATION), Some(Query::NetworkOpen));
        assert_eq!(query_for(FILE_NAME_INFORMATION), Some(Query::Name));
        assert_eq!(FILE_ALTERNATE_NAME_INFORMATION, 21);
        assert_eq!(query_for(FILE_ALTERNATE_NAME_INFORMATION), Some(Query::AlternateName));

        assert_eq!(volume_query_for(FILE_FS_SIZE_INFORMATION), Some(Query::FsSize));
        assert_eq!(volume_query_for(FILE_FS_FULL_SIZE_INFORMATION), Some(Query::FsFullSize));
        assert_eq!(volume_query_for(FILE_FS_VOLUME_INFORMATION), Some(Query::FsVolume));
        assert_eq!(volume_query_for(FILE_FS_ATTRIBUTE_INFORMATION), Some(Query::FsAttribute));
        assert_eq!(volume_query_for(FILE_FS_DEVICE_INFORMATION), Some(Query::FsDevice));

        // A directory enumeration is not a fixed query, and the other record shapes are not
        // this driver's to answer.
        assert!(serves_directory(FILE_BOTH_DIRECTORY_INFORMATION));
        assert_eq!(query_for(FILE_BOTH_DIRECTORY_INFORMATION), None);
        assert!(!serves_directory(FILE_DIRECTORY_INFORMATION));
        assert!(!serves_directory(FILE_FULL_DIRECTORY_INFORMATION));
        assert_eq!(query_for(FILE_DIRECTORY_INFORMATION), None, "a different record layout");

        // Classes a caller may ask for that are not answered, and the number zero, which is not
        // a class at all.
        for class in [0u32, FILE_DISPOSITION_INFORMATION, FILE_ID_BOTH_DIRECTORY_INFORMATION, 9999] {
            assert_eq!(query_for(class), None, "class {class}");
        }
        // Free space's class is answered now; the control class still is not.
        assert_eq!(volume_query_for(FILE_FS_FULL_SIZE_INFORMATION), Some(Query::FsFullSize));
        assert_eq!(volume_query_for(FILE_FS_CONTROL_INFORMATION), None);
        assert_eq!(unserved_class() as u32, 0xC000_0003, "STATUS_INVALID_INFO_CLASS");
    }

    /// The Ex class's flag word, decoded.
    ///
    /// Class 13 carries one byte ("delete?"); class 64 carries a dword of flags.  Serving 64 as well is
    /// for modern callers -- **it is not what fixed `DeleteFile` on ReactOS**, which never sent a
    /// disposition at all (see `FILE_ATTRIBUTE_TAG_INFORMATION`).
    #[test]
    fn the_disposition_flags_decode_to_delete_or_a_named_refusal() {
        assert_eq!(disposition_ex(FILE_DISPOSITION_FLAG_DELETE), Ok(true));
        assert_eq!(disposition_ex(0), Ok(false), "clear means do not delete");
        assert_eq!(
            disposition_ex(FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS),
            Ok(true),
            "POSIX semantics asks for immediate deletion, which is what this driver does"
        );
        assert_eq!(
            disposition_ex(FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_ON_CLOSE),
            Err(crate::status::STATUS_NOT_SUPPORTED),
            "delete-on-close is refused rather than done early, and the refusal is named"
        );
    }
}
