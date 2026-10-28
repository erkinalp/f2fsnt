// SPDX-License-Identifier: GPL-2.0-only
//! What the driver keeps between requests: a volume's state, and a file's.
//!
//! An NT filesystem driver is given an `IRP` and nothing else, so both facts it needs travel in
//! structures the I/O manager already carries: the volume's state in the **device extension**,
//! and the file's in `FILE_OBJECT::FsContext`, which `IRP_MJ_CREATE` fills in and every later
//! request reads.  These are those two, and they are plain data so that the handlers which use
//! them can be reasoned about -- and tested -- without a kernel.
//!
//! The distinction the handlers rest on: a request that never went through
//! `IRP_MJ_CREATE` carries a **null** `FsContext`, and answering it is not a matter of guessing
//! a file.  It is refused, which is what [`FileContext::from_fs_context`] returns `None` for.

use core::ffi::c_void;

use alloc::vec::Vec;

use crate::serve::FileFacts;
use crate::serve::VolumeFacts;

/// How a write becomes durable.
///
/// The difference is *when a write can be read back*, not speed in the abstract:
///
/// * [`WriteThrough`](WriteMode::WriteThrough) commits on every write, so a read sees it at once.  The
///   default, and the safe one.
/// * [`WriteBack`](WriteMode::WriteBack) leaves the write in the log and commits on flush and shutdown -- what
///   NT's `FlushFileBuffers` contract asks for.  Reads go through `Writer::view()`, which replays the writer's
///   uncommitted NAT entries, so they see it too.
///
/// **`WriteBack` is selectable, and it is measured.**  It needs one writer for the mount's lifetime, and that is
/// only safe when *every* mutating path shares it: a writer reads the checkpoint when it opens, so two live
/// writers each publish a state that omits the other's log entries.  Every mutating path goes through
/// `perform::with_writer` for exactly that reason.  On ReactOS 2026-10-28 write-back passed a torture round end
/// to end -- 26 of 26 files copied in with their contents compared, clean shutdown, reboot, 26 of 26 copied out,
/// every digest matching under the host reader on all three extracted volumes -- with the mode verified as
/// present in the guest (`WriteBack REG_DWORD 0x1`, read back from the registry before the service started).
///
/// Two defects had to be fixed for that, and both were a write-back session reading state its own deferred writes
/// had not published: `SetEndOfFile` deciding a file's current length from a fresh mount (which zero-filled every
/// file), and the session's view resolving an inode to its *first* buffered NAT entry instead of its latest.
/// Write-through remains the default because it is the safe one, not because write-back does not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteMode {
    /// Commit per write.
    #[default]
    WriteThrough,
    /// Leave writes in the log; commit on flush and shutdown.
    WriteBack,
}

/// A mounted volume's state, held in the driver's device extension.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VolumeContext {
    /// What a volume query answers with.
    pub facts: VolumeFacts,
    /// The volume's size in blocks, for the bounds every read and write is checked against.
    pub total_blocks: u64,
    /// Set when the volume could not be repaired and was mounted **read-only** instead of refused.
    ///
    /// A power cut can leave a volume whose damage no loss-free repair can fix, and refusing to mount
    /// it turns that into a machine that will not boot.  Mounting it read-only gives the user a
    /// readable volume and a system that starts, and every write answers
    /// `STATUS_MEDIA_WRITE_PROTECTED` instead of corrupting it further.
    pub read_only: bool,
    /// The mounted volume, once `IRP_MN_MOUNT_VOLUME` has claimed one.  `None` means attached but
    /// not mounted, and every operation that needs the tree refuses rather than guessing.
    pub mount: Option<crate::perform::Mount>,
    /// How writes become durable.  See [`WriteMode`].
    pub write_mode: WriteMode,
}

/// What the device extension actually holds: the volume's state, plus the write-back writer.
///
/// The writer lives here rather than in [`VolumeContext`] for two reasons: `VolumeContext` is plain data with
/// `Clone`/`PartialEq` derives that tests use, and a `Writer` is neither; and its lifetime has to be the
/// device's, not a request's.  `'static` is honest here because the driver's `BlockDevice` is a wrapper over
/// `real_device: *mut c_void` with no borrow of its own.
///
/// When `writer` is `None` nothing has been written since the volume was mounted, so there is nothing to
/// commit.  When it is `Some`, an acknowledged write may be in the log and must reach a checkpoint before the
/// volume is dismounted or flushed -- that is the whole of the write-back contract.
pub struct DeviceState {
    /// Everything a volume query or a file operation reads.
    pub volume: VolumeContext,
    /// The open writer, once a write has happened on this mount.
    pub writer: Option<f2fs_core::mutate::Writer<'static>>,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self { volume: VolumeContext::default(), writer: None }
    }
}

impl core::ops::Deref for DeviceState {
    type Target = VolumeContext;
    /// A `DeviceState` *is* the volume's state plus a writer, so every read-only caller takes the context
    /// without knowing the writer exists -- which is why the write-back change touched the `write` call sites
    /// and almost nothing else.
    fn deref(&self) -> &VolumeContext {
        &self.volume
    }
}

impl core::ops::DerefMut for DeviceState {
    fn deref_mut(&mut self) -> &mut VolumeContext {
        &mut self.volume
    }
}

/// One open file's state, held in `FILE_OBJECT::FsContext`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileContext {
    /// The inode this handle names.
    pub ino: u32,
    /// The facts every information-class query answers from.
    pub facts: FileFacts,
    /// Whether the inode is a directory, which decides whether a directory enumeration is
    /// answerable at all.
    pub is_directory: bool,
    /// The directory this name was created in, and the name itself.
    ///
    /// A `FileContext` names an inode, and two operations need the *name* rather than the inode:
    /// deleting (which removes a dentry from its parent) and renaming.  `IRP_MJ_CREATE` knows both, so
    /// it is the only place they can be recorded.
    pub parent_ino: u32,
    /// The last component of the path this handle was opened by.
    pub name: alloc::vec::Vec<u8>,
    /// Whether the handle was opened with `FILE_WRITE_THROUGH`, which promises that a write is durable
    /// when it returns.
    ///
    /// The driver records it because write-back would otherwise break that promise silently: the mode
    /// defers plain data writes, and a caller that asked for write-through -- which is how an application
    /// says "I cannot lose this" -- would get the deferred behaviour anyway.  `FILE_WRITE_THROUGH` is the
    /// per-handle version of the same contract, and honouring it costs one commit.
    pub write_through: bool,
    /// Where the next directory enumeration on this handle resumes.
    ///
    /// NT has no per-request position for the ordinary directory classes -- a null file name means
    /// "continue the scan you were doing" -- so the position is **handle state**, exactly as
    /// fastfat keeps it in the CCB's `OffsetToStartSearchFrom`.  Without it a second query restarts
    /// from the beginning, which is the loop every directory-enumerating application hits.
    pub directory_cursor: u32,
    /// The pattern an enumeration was started with, held for the life of the scan.
    ///
    /// A **continuation does not repeat the pattern**: NT callers pass the last entry's *name* as the
    /// next request's `FileName`, with `SL_RESTART_SCAN` clear.  So the filter is handle state, exactly
    /// as the cursor is, and forgetting it would silently turn `dir D:\\*.txt` into "list everything" as
    /// soon as the second record was asked for.
    pub pattern: Option<alloc::string::String>,
}

impl FileContext {
    /// The context behind an `FsContext` pointer, mutably.
    ///
    /// A directory enumeration advances the handle's cursor, so that path needs write access.  A
    /// driver must serialise requests on one handle for this to be sound; this one does not yet,
    /// and says so rather than pretending otherwise.
    ///
    /// # Safety
    /// As [`Self::from_fs_context`], and no other thread may be reading or writing it.
    #[must_use]
    pub unsafe fn from_fs_context_mut(fs_context: *mut c_void) -> Option<&'static mut Self> {
        if fs_context.is_null() {
            return None;
        }
        // SAFETY: the caller guarantees the pointer is one this driver allocated as a
        // `FileContext` and has not freed, and that this reference is unique.
        Some(unsafe { &mut *fs_context.cast::<Self>() })
    }

    /// The context behind an `FsContext` pointer.
    ///
    /// `None` for a null pointer -- an IRP that never went through create -- and `None` is the
    /// honest answer there rather than a default: a driver that invents a file context answers
    /// a caller about a file nobody opened.
    ///
    /// # Safety
    /// `fs_context` must be either null or a pointer this driver put there, i.e. one that came
    /// from a `Box<FileContext>` it leaked on purpose.
    #[must_use]
    pub unsafe fn from_fs_context(fs_context: *mut c_void) -> Option<&'static Self> {
        if fs_context.is_null() {
            return None;
        }
        // SAFETY: the caller guarantees the pointer is one this driver allocated as a
        // `FileContext` and has not freed.
        Some(unsafe { &*fs_context.cast::<Self>() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::info::{attribute, BasicInformation, StandardInformation};

    fn facts() -> FileFacts {
        FileFacts {
            basic: BasicInformation { file_attributes: attribute::ARCHIVE, ..Default::default() },
            standard: StandardInformation { end_of_file: 11, number_of_links: 1, ..Default::default() },
            index: 42,
            ..Default::default()
        }
    }

    /// A null `FsContext` is refused rather than turned into a file.
    #[test]
    fn a_request_that_never_went_through_create_has_no_context() {
        // SAFETY: null is explicitly allowed by the contract.
        assert!(unsafe { FileContext::from_fs_context(core::ptr::null_mut()) }.is_none());
    }

    /// A context the driver allocated comes back as itself, and the handlers read their facts
    /// from it.
    #[test]
    fn a_context_comes_back_as_itself() {
        let context = FileContext {
            ino: 42,
            facts: facts(),
            is_directory: false,
            parent_ino: 3,
            name: b"name".to_vec(),
            write_through: false,
            directory_cursor: 0,
                    pattern: None,
        };
        let leaked = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(context.clone()));
        // SAFETY: `leaked` is a `FileContext` this test owns, and it outlives the read.
        let read = unsafe { FileContext::from_fs_context(leaked.cast::<c_void>()) }.expect("a context");
        assert_eq!(read, &context);
        assert_eq!(read.ino, 42);
        assert_eq!(read.facts.standard.end_of_file, 11);
        // SAFETY: reclaiming the box this test leaked, exactly once.
        drop(unsafe { alloc::boxed::Box::from_raw(leaked) });
    }
}
