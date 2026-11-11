// SPDX-License-Identifier: GPL-2.0-only
//! `IRP_MJ_CREATE`: validating the request, and deciding what to do with the name.
//!
//! Two jobs, both of them pure, and both of them places where a driver that guesses is wrong in a
//! way a caller will act on:
//!
//! * **validation.**  The I/O manager checks some combinations before the request ever reaches a
//!   filesystem and leaves others to it.  The rules encoded here are ReactOS's own, from
//!   `ntoskrnl/io/iomgr/file.c`: `FILE_DIRECTORY_FILE` is only meaningful with
//!   `FILE_CREATE`, `FILE_OPEN` or `FILE_OPEN_IF`, and a handful of flags cannot accompany it at
//!   all.  A request that violates one is `STATUS_INVALID_PARAMETER` rather than something a
//!   driver interprets;
//! * **the disposition table.**  Six dispositions against three states of the name produce
//!   eighteen outcomes, and every one of them is a status a caller distinguishes.  ReactOS's
//!   fastfat handles three of the dispositions in one arm (`FILE_SUPERSEDE`, `FILE_OVERWRITE`,
//!   `FILE_OVERWRITE_IF` all go to `FatSupersedeOrOverwriteFile`) and splits only when it reports
//!   the action, at `create.c:6683`, and its `default` arm is a **bugcheck**: an unexpected
//!   disposition is not a code path, it is undefined behaviour.  This module instead refuses
//!   anything outside the six, which is the answer a Rust driver can give.
//!
//! The constants are the installed DDK headers', and the file-type answers
//! (`STATUS_FILE_IS_A_DIRECTORY`, `STATUS_NOT_A_DIRECTORY`) are the ones fastfat returns when a
//! name's type contradicts what the caller asked for.

use crate::status;

/// `FILE_SUPERSEDE`.
pub const FILE_SUPERSEDE: u32 = 0x0000_0000;
/// `FILE_OPEN`.
pub const FILE_OPEN: u32 = 0x0000_0001;
/// `FILE_CREATE`.
pub const FILE_CREATE: u32 = 0x0000_0002;
/// `FILE_OPEN_IF`.
pub const FILE_OPEN_IF: u32 = 0x0000_0003;
/// `FILE_OVERWRITE`.
pub const FILE_OVERWRITE: u32 = 0x0000_0004;
/// `FILE_OVERWRITE_IF`.
pub const FILE_OVERWRITE_IF: u32 = 0x0000_0005;

/// The action reported in `IoStatus.Information` when a file was replaced entirely.
pub const FILE_SUPERSEDED: u32 = 0x0000_0000;
/// ... when an existing file was opened.
pub const FILE_OPENED: u32 = 0x0000_0001;
/// ... when a file was created.
pub const FILE_CREATED: u32 = 0x0000_0002;
/// ... when an existing file's contents were overwritten.
pub const FILE_OVERWRITTEN: u32 = 0x0000_0003;

/// `FILE_DIRECTORY_FILE`.
pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
/// `FILE_WRITE_THROUGH`.
pub const FILE_WRITE_THROUGH: u32 = 0x0000_0002;
/// `FILE_SYNCHRONOUS_IO_ALERT`.
pub const FILE_SYNCHRONOUS_IO_ALERT: u32 = 0x0000_0010;
/// `FILE_SYNCHRONOUS_IO_NONALERT`.
pub const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
/// `FILE_NON_DIRECTORY_FILE`.
pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
/// `FILE_DELETE_ON_CLOSE`.
pub const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
/// `FILE_OPEN_BY_FILE_ID`.
pub const FILE_OPEN_BY_FILE_ID: u32 = 0x0000_2000;
/// `FILE_OPEN_FOR_BACKUP_INTENT`.
pub const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x0000_4000;
/// `FILE_OPEN_REPARSE_POINT`.
pub const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// `FILE_COMPLETE_IF_OPLOCKED`.
pub const FILE_COMPLETE_IF_OPLOCKED: u32 = 0x0000_0100;
/// `FILE_NO_COMPRESSION`.
pub const FILE_NO_COMPRESSION: u32 = 0x0000_8000;
/// `FILE_OPEN_FOR_FREE_SPACE_QUERY` -- **`0x0080_0000`**, the bit `GetDiskFreeSpaceEx` sends.
///
/// It used to be written here as `0x0001_0000`, which is `FILE_OPEN_REQUIRING_OPLOCK`; the
/// free-space bit was therefore absent from the whitelist below and every `GetDiskFreeSpaceEx`
/// got `STATUS_INVALID_PARAMETER` (`ERROR_INVALID_PARAMETER`, 87) from its
/// `FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_FREE_SPACE_QUERY` open.
/// The value is from `sdk/include/ndk/iotypes.h:138` and the kernel's own whitelist
/// (`ntoskrnl/io/iomgr/file.c:3015-3027`).
pub const FILE_OPEN_FOR_FREE_SPACE_QUERY: u32 = 0x0080_0000;

/// The flags ReactOS's I/O manager **allows** alongside `FILE_DIRECTORY_FILE`.
///
/// The rule is a **whitelist**, not a list of forbidden flags, and this constant used to be the latter --
/// which refused combinations the kernel permits and the kernel itself sends.  From
/// `ntoskrnl/io/iomgr/file.c:3007-3020`, a create that sets `FILE_DIRECTORY_FILE` without
/// `FILE_NON_DIRECTORY_FILE` is `STATUS_INVALID_PARAMETER` when any bit **outside** this set is present.
/// `FILE_OPEN_REPARSE_POINT` is in the set, and `IopOpenLinkOrRenameTarget` sends
/// `FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT` (measured on the guest as
/// options `0x200021`) for the directory a rename or a link targets -- so the old rule refused the very
/// open every `MoveFileExW` makes, and then accepted it on ReactOS's retry.
pub const ALLOWED_WITH_DIRECTORY: u32 = FILE_DIRECTORY_FILE
    | FILE_SYNCHRONOUS_IO_ALERT
    | FILE_SYNCHRONOUS_IO_NONALERT
    | FILE_WRITE_THROUGH
    | FILE_COMPLETE_IF_OPLOCKED
    | FILE_OPEN_FOR_BACKUP_INTENT
    | FILE_DELETE_ON_CLOSE
    | FILE_OPEN_FOR_FREE_SPACE_QUERY
    | FILE_OPEN_BY_FILE_ID
    | FILE_NO_COMPRESSION
    | FILE_OPEN_REPARSE_POINT;

/// What the resolved name turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// Nothing of that name exists.
    Missing,
    /// A regular file (or a special file) exists.
    File,
    /// A directory exists.
    Directory,
}

/// What the driver should do once the decision is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Create the name.
    Create,
    /// Open what is there, unchanged.
    Open,
    /// Discard what is there and create it again.
    Replace,
}

/// Validates a create request's options against its disposition.
///
/// # Errors
/// `STATUS_INVALID_PARAMETER` for a combination ReactOS's I/O manager also refuses: the rules are
/// its own rather than this driver's taste.
pub fn validate(disposition: u32, options: u32) -> core::result::Result<(), i32> {
    if (options & FILE_DIRECTORY_FILE) != 0 && (options & FILE_NON_DIRECTORY_FILE) == 0 {
        // A directory was asked for, so the disposition must be one that can make one.
        if !matches!(disposition, FILE_CREATE | FILE_OPEN | FILE_OPEN_IF) {
            return Err(status::STATUS_INVALID_PARAMETER);
        }
    }
    // The kernel's whitelist, modelled as one: with `FILE_DIRECTORY_FILE` set and
    // `FILE_NON_DIRECTORY_FILE` clear, a bit outside the allowed set is `STATUS_INVALID_PARAMETER`
    // (`ntoskrnl/io/iomgr/file.c:3007-3020`).
    if (options & FILE_DIRECTORY_FILE) != 0
        && (options & FILE_NON_DIRECTORY_FILE) == 0
        && (options & !ALLOWED_WITH_DIRECTORY) != 0
    {
        return Err(status::STATUS_INVALID_PARAMETER);
    }
    Ok(())
}

/// Decides a create: the action to report, and what to do with the name.
///
/// The table is six dispositions by three states, and every cell is a status a caller acts on.
/// An unknown disposition is refused rather than guessed -- fastfat bugchecks there, which is the
/// kernel's way of saying it is not a code path.
///
/// # Errors
/// The status the caller's request produces: `STATUS_OBJECT_NAME_NOT_FOUND` or
/// `STATUS_OBJECT_NAME_COLLISION` for a disposition that insists on the name's state,
/// `STATUS_FILE_IS_A_DIRECTORY` or `STATUS_NOT_A_DIRECTORY` when the name's type contradicts the
/// options, and `STATUS_INVALID_PARAMETER` for a disposition outside the six.
pub fn decide(
    disposition: u32,
    options: u32,
    presence: Presence,
) -> core::result::Result<(u32, Step), i32> {
    validate(disposition, options)?;
    // The file type the caller insists on, if any, before the disposition is considered.
    match (presence, options & FILE_DIRECTORY_FILE, options & FILE_NON_DIRECTORY_FILE) {
        (Presence::Directory, 0, non_directory) if non_directory != 0 => {
            return Err(status::STATUS_FILE_IS_A_DIRECTORY);
        }
        (Presence::File, directory, _) if directory != 0 => {
            return Err(status::STATUS_NOT_A_DIRECTORY);
        }
        _ => {}
    }
    let exists = presence != Presence::Missing;
    match disposition {
        FILE_SUPERSEDE => Ok(if exists {
            (FILE_SUPERSEDED, Step::Replace)
        } else {
            (FILE_CREATED, Step::Create)
        }),
        FILE_OPEN => {
            if exists {
                Ok((FILE_OPENED, Step::Open))
            } else {
                Err(status::STATUS_OBJECT_NAME_NOT_FOUND)
            }
        }
        FILE_CREATE => {
            if exists {
                Err(status::STATUS_OBJECT_NAME_COLLISION)
            } else {
                Ok((FILE_CREATED, Step::Create))
            }
        }
        FILE_OPEN_IF => {
            if exists {
                Ok((FILE_OPENED, Step::Open))
            } else {
                Ok((FILE_CREATED, Step::Create))
            }
        }
        FILE_OVERWRITE => {
            if exists {
                Ok((FILE_OVERWRITTEN, Step::Replace))
            } else {
                Err(status::STATUS_OBJECT_NAME_NOT_FOUND)
            }
        }
        FILE_OVERWRITE_IF => {
            if exists {
                Ok((FILE_OVERWRITTEN, Step::Replace))
            } else {
                Ok((FILE_CREATED, Step::Create))
            }
        }
        _ => Err(status::STATUS_INVALID_PARAMETER),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `GetDiskFreeSpaceEx` sends `FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT |
    /// FILE_OPEN_FOR_FREE_SPACE_QUERY` (`0x0080_0021`); refusing that open is what made `dir` and every
    /// free-space caller see zero on a volume with free space.
    #[test]
    fn the_free_space_query_open_is_allowed_with_a_directory() {
        assert_eq!(FILE_OPEN_FOR_FREE_SPACE_QUERY, 0x0080_0000, "the SDK's value, not 0x0001_0000");
        let options =
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_FREE_SPACE_QUERY;
        assert_eq!(validate(FILE_OPEN, options), Ok(()));
        // The bit the old mask carried in its place (`FILE_OPEN_REQUIRING_OPLOCK`) is not in the
        // kernel's whitelist, so it must still be refused with a directory.
        assert_eq!(
            validate(FILE_OPEN, FILE_DIRECTORY_FILE | 0x0001_0000),
            Err(status::STATUS_INVALID_PARAMETER)
        );
    }

    /// The whole table: six dispositions against three states, every cell.
    ///
    /// Written as a loop over the eighteen because a table with a hand-written assertion per cell
    /// is one where a missing cell looks like a passing test.
    #[test]
    fn the_disposition_table_is_complete() {
        use Presence::{Directory, File, Missing};
        use Step::{Create, Open, Replace};
        // (disposition, presence, expected)
        let table: [(u32, Presence, core::result::Result<(u32, Step), i32>); 18] = [
            (FILE_SUPERSEDE, Missing, Ok((FILE_CREATED, Create))),
            (FILE_SUPERSEDE, File, Ok((FILE_SUPERSEDED, Replace))),
            (FILE_SUPERSEDE, Directory, Ok((FILE_SUPERSEDED, Replace))),
            (FILE_OPEN, Missing, Err(status::STATUS_OBJECT_NAME_NOT_FOUND)),
            (FILE_OPEN, File, Ok((FILE_OPENED, Open))),
            (FILE_OPEN, Directory, Ok((FILE_OPENED, Open))),
            (FILE_CREATE, Missing, Ok((FILE_CREATED, Create))),
            (FILE_CREATE, File, Err(status::STATUS_OBJECT_NAME_COLLISION)),
            (FILE_CREATE, Directory, Err(status::STATUS_OBJECT_NAME_COLLISION)),
            (FILE_OPEN_IF, Missing, Ok((FILE_CREATED, Create))),
            (FILE_OPEN_IF, File, Ok((FILE_OPENED, Open))),
            (FILE_OPEN_IF, Directory, Ok((FILE_OPENED, Open))),
            (FILE_OVERWRITE, Missing, Err(status::STATUS_OBJECT_NAME_NOT_FOUND)),
            (FILE_OVERWRITE, File, Ok((FILE_OVERWRITTEN, Replace))),
            (FILE_OVERWRITE, Directory, Ok((FILE_OVERWRITTEN, Replace))),
            (FILE_OVERWRITE_IF, Missing, Ok((FILE_CREATED, Create))),
            (FILE_OVERWRITE_IF, File, Ok((FILE_OVERWRITTEN, Replace))),
            (FILE_OVERWRITE_IF, Directory, Ok((FILE_OVERWRITTEN, Replace))),
        ];
        for (disposition, presence, expected) in table {
            assert_eq!(
                decide(disposition, 0, presence),
                expected,
                "disposition {disposition} with {presence:?}"
            );
        }
    }

    /// A name whose type contradicts what was asked for is refused with the status fastfat
    /// returns, and the disposition never gets a chance to create or overwrite it.
    #[test]
    fn a_name_of_the_wrong_type_is_refused() {
        assert_eq!(
            decide(FILE_OPEN_IF, FILE_NON_DIRECTORY_FILE, Presence::Directory),
            Err(status::STATUS_FILE_IS_A_DIRECTORY)
        );
        assert_eq!(
            decide(FILE_OPEN_IF, FILE_DIRECTORY_FILE, Presence::File),
            Err(status::STATUS_NOT_A_DIRECTORY)
        );
        // A double-click on a directory with `FILE_NON_DIRECTORY_FILE` must not overwrite it,
        // whatever the disposition says.
        for disposition in [FILE_SUPERSEDE, FILE_OVERWRITE, FILE_OVERWRITE_IF] {
            assert_eq!(
                decide(disposition, FILE_NON_DIRECTORY_FILE, Presence::Directory),
                Err(status::STATUS_FILE_IS_A_DIRECTORY),
                "disposition {disposition} must not replace a directory"
            );
        }
        // And the right type is accepted.
        assert!(decide(FILE_OPEN_IF, FILE_DIRECTORY_FILE, Presence::Directory).is_ok());
        assert!(decide(FILE_OPEN_IF, FILE_NON_DIRECTORY_FILE, Presence::File).is_ok());
    }

    /// The validation rules are ReactOS's, and they are checked before the name is consulted --
    /// so an invalid request is refused whatever the name turns out to be.
    #[test]
    fn invalid_combinations_are_refused_before_the_name_is_read() {
        // `FILE_DIRECTORY_FILE` is only meaningful with the three dispositions that can make a
        // directory.  (The I/O manager's own rule, from `iomgr/file.c`.)
        for disposition in [FILE_SUPERSEDE, FILE_OVERWRITE, FILE_OVERWRITE_IF] {
            for presence in [Presence::Missing, Presence::File, Presence::Directory] {
                assert_eq!(
                    decide(disposition, FILE_DIRECTORY_FILE, presence),
                    Err(status::STATUS_INVALID_PARAMETER),
                    "disposition {disposition} with FILE_DIRECTORY_FILE"
                );
            }
        }
        for disposition in [FILE_CREATE, FILE_OPEN, FILE_OPEN_IF] {
            assert!(validate(disposition, FILE_DIRECTORY_FILE).is_ok());
        }
        // **`FILE_OPEN_REPARSE_POINT` *can* accompany a directory request** -- the kernel's whitelist
        // includes it, and `IopOpenLinkOrRenameTarget` sends exactly `FILE_DIRECTORY_FILE |
        // FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT` for the directory a rename targets.
        // This assertion used to demand the refusal, and that refusal is what made every `MoveFileExW`
        // take its retry path.
        assert!(validate(FILE_OPEN_IF, FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT).is_ok());
        assert!(
            validate(
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT
            )
            .is_ok(),
            "the exact combination the guest measured: options 0x200021"
        );
        // A bit the kernel does not allow is still refused.  This assertion used to name
        // `0x0080_0000` (`FILE_OPEN_FOR_FREE_SPACE_QUERY`) as the outside bit -- it is in the
        // kernel's whitelist, and naming it here encoded the very bug that made `GetDiskFreeSpaceEx`
        // fail; the free-space bit has its own test above.  `FILE_SEQUENTIAL_ONLY` is genuinely
        // outside the whitelist.
        assert_eq!(
            validate(FILE_OPEN, FILE_DIRECTORY_FILE | 0x0000_0004),
            Err(status::STATUS_INVALID_PARAMETER),
            "a flag outside the whitelist"
        );
        // Both type flags together is *not* this rule's business: ReactOS skips it then, and so
        // does this driver, rather than inventing a stricter one.
        assert!(validate(FILE_OPEN, FILE_DIRECTORY_FILE | FILE_NON_DIRECTORY_FILE).is_ok());
    }

    /// A disposition outside the six is refused.  fastfat bugchecks there, which is the kernel
    /// saying it is not a code path; a driver that interpreted it would be guessing at a caller's
    /// intent with a file's existence at stake.
    #[test]
    fn an_unknown_disposition_is_refused() {
        for disposition in [6u32, 7, 0xFFFF_FFFF] {
            assert_eq!(
                decide(disposition, 0, Presence::File),
                Err(status::STATUS_INVALID_PARAMETER),
                "disposition {disposition}"
            );
        }
    }
}

/// Whether a `UNICODE_STRING`'s `Length` can be believed.
///
/// `as_units` builds a slice from `Length` and `to_f2fs_path` walks it, so a corrupt length would walk
/// off the name buffer and fault inside the memory manager -- which is the assertion a create was dying
/// on.  A name is at most `MaximumLength` bytes, an even number, and never more than a page.
#[must_use]
pub fn name_length_is_plausible(length: usize, maximum: usize) -> bool {
    length % 2 == 0 && length <= maximum && length <= MAXIMUM_NAME_BYTES
}


/// The longest name this driver will believe: one page of UTF-16, which is far more than any
/// filesystem name and small enough that a corrupt `Length` cannot make it walk memory.
pub const MAXIMUM_NAME_BYTES: usize = 4096;

#[cfg(test)]
mod name_length_tests {
    use super::{name_length_is_plausible, MAXIMUM_NAME_BYTES};

    #[test]
    fn plausible_names_are_accepted() {
        assert!(name_length_is_plausible(0, 0), "the volume itself has an empty name");
        assert!(name_length_is_plausible(2, 4));
        assert!(name_length_is_plausible(MAXIMUM_NAME_BYTES, MAXIMUM_NAME_BYTES));
    }

    #[test]
    fn implausible_names_are_refused() {
        assert!(!name_length_is_plausible(3, 8), "an odd length is not a UTF-16 count");
        assert!(!name_length_is_plausible(10, 8), "longer than its own buffer");
        assert!(!name_length_is_plausible(MAXIMUM_NAME_BYTES + 2, 65534), "more than a page");
    }
}
