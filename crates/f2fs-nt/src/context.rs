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
/// * [`WriteBack`](WriteMode::WriteBack) leaves the write in the log and commits on flush, on the last close,
///   on shutdown, and whenever the session budget fills -- what NT's `FlushFileBuffers` contract asks for.
///   Reads go through `Writer::view()`, which replays the writer's uncommitted NAT entries, so they see it too.
///   **The default**: NT file systems are lazy writers, and a commit per write measured 0.8 MB/s on the
///   benchmark, which makes the volume unusable rather than safe.
/// * [`WriteThrough`](WriteMode::WriteThrough) commits on every write, so a read sees it at once.  Selected
///   with `WriteBack=0` for a volume whose crash window must be zero wide.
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
/// **Write-back is the default now**, because write-through's per-write checkpoint is a performance defect that
/// the benchmark turned into a number (0.8 MB/s sequential write, and a 16 MB cached write that did not finish
/// in thirteen minutes); `session_should_publish` bounds what a crash can lose, and a dropped volume still
/// mounts and repairs itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteMode {
    /// Commit per write.
    WriteThrough,
    /// Leave writes in the log; commit on flush, last close, shutdown, and when the session budget fills.
    #[default]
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

/// How many handles are open on each inode of this volume.
///
/// **`FILE_DELETE_ON_CLOSE` has to fire when the last handle goes, not the first.**  An application can open
/// the same temporary file twice, close one handle and keep using the other; removing the name at the first
/// close would take the file away underneath it.  Nothing else in this driver counts handles -- share access
/// is not tracked either -- so this type exists for exactly that one promise, and it is small enough to keep
/// the reasoning in one place.
///
/// A `BTreeMap` rather than a counter per context because the count belongs to the *inode*, and two handles
/// on one file are two `FileContext`s.
#[derive(Default)]
pub struct OpenCounts {
    counts: alloc::collections::BTreeMap<u32, u32>,
}

impl OpenCounts {
    /// Records one more handle on `ino`.
    pub fn opened(&mut self, ino: u32) {
        *self.counts.entry(ino).or_insert(0) += 1;
    }

    /// Records one fewer handle on `ino`, and reports whether that was the **last** one.
    ///
    /// An inode that was never counted reports `true`: a close for something this driver did not open a
    /// handle for leaves nothing of ours open, so "last" is the honest answer and the caller's
    /// delete-on-close still happens.
    pub fn closed(&mut self, ino: u32) -> bool {
        match self.counts.get_mut(&ino) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                self.counts.remove(&ino);
                true
            }
        }
    }

    /// How many handles are counted for `ino`, for a test or a trace.
    #[must_use]
    pub fn count(&self, ino: u32) -> u32 {
        self.counts.get(&ino).copied().unwrap_or(0)
    }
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
    /// Handles open per inode, so `FILE_DELETE_ON_CLOSE` can wait for the last one.
    pub open_counts: OpenCounts,
    /// One `FILE_LOCK` per inode that has byte-range locks, so a read or a write can be refused.
    ///
    /// It lives beside `open_counts` rather than inside `VolumeContext` for the same reason the writer
    /// does: the volume's facts are plain data with `Clone`/`PartialEq` derives, and a lock table is
    /// kernel state.  A lock belongs to one mounted filesystem, so one table per volume is the right
    /// shape.
    pub locks: crate::locks::LockTable,
    /// One non-paged block per inode: its section pointers and its `FSRTL_COMMON_FCB_HEADER`.
    ///
    /// The memory manager needs both at the same `FILE_OBJECT` -- the pointers to create a section,
    /// and the header's valid-data length to fill a page -- so they share one allocation.  See
    /// [`crate::inode`].
    pub inodes: crate::inode::InodeTable,
    /// The volume's directory-change watches.
    ///
    /// One `NOTIFY_SYNC` and one watch list per volume, exactly as fastfat keeps them on the VCB,
    /// because the notification package completes a watch by walking that list.
    pub notify: crate::notify::Notify,
    /// A mounted view kept between requests, so a read does not re-mount the volume.
    ///
    /// `F2fs::mount` reads the superblock, the checkpoint and the NAT journal: measured at 336 block
    /// reads for 32 four-kilobyte reads, i.e. **10.5 block reads per request** when nothing is cached.
    /// The mount is kept here and **dropped on every commit**, because a commit rewrites the checkpoint
    /// and a cached one would then describe a volume that no longer exists.
    ///
    /// It is a `Cell`, not a `RefCell`, on purpose: a read path can call back into a read path (a
    /// write reads the inode, then the write itself looks the inode up again), and a `RefCell` turned
    /// that nesting into `RefCell already borrowed` -- a **driver panic while the gate was held**, which
    /// on the installed volume hung the boot for fourteen hours (measured: `PANIC ... perform.rs:1035`
    /// at t=10.7 s with the paging file's first write, then a gate-wait flood).  A `Cell` moves the
    /// view out for the duration of the callback and puts it back, so nesting is harmless: the inner
    /// call sees no cache, mounts its own, and the outer one stores its own again.  The driver's gate
    /// still serialises requests, which is what makes one shared cache safe here.
    pub view: core::cell::Cell<Option<f2fs_core::fs::F2fs<'static>>>,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            volume: VolumeContext::default(),
            writer: None,
            open_counts: OpenCounts::default(),
            locks: crate::locks::LockTable::new(),
            inodes: crate::inode::InodeTable::new(),
            notify: crate::notify::Notify::new(),
            view: core::cell::Cell::new(None),
        }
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
    /// Whether this handle compares names case-insensitively.
    ///
    /// Taken from the create's `SL_CASE_SENSITIVE` and kept for the handle's life, because the flags
    /// that follow the open do not carry it again: a `SET_INFORMATION` delete, a rename, and a
    /// directory enumeration all compare names *for this handle*, so they must fold exactly when the
    /// open did.  `SET_INFORMATION` carries no case flag at all; the create is the only place it is
    /// said.
    pub case_insensitive: bool,
    /// Whether the handle was opened with `FILE_WRITE_THROUGH`, which promises that a write is durable
    /// when it returns.
    ///
    /// The driver records it because write-back would otherwise break that promise silently: the mode
    /// defers plain data writes, and a caller that asked for write-through -- which is how an application
    /// says "I cannot lose this" -- would get the deferred behaviour anyway.  `FILE_WRITE_THROUGH` is the
    /// per-handle version of the same contract, and honouring it costs one commit.
    pub write_through: bool,
    /// Whether the handle was opened with `FILE_DELETE_ON_CLOSE`, which promises to remove the name when
    /// the last handle on the file closes.
    ///
    /// Recorded because ignoring the option is silent: the file stays on the volume, and the caller that
    /// meant to clean it up has no way to notice.
    pub delete_on_close: bool,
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

    /// **The last close is the one that counts.**  `FILE_DELETE_ON_CLOSE` must not fire while another
    /// handle still has the file open: removing the name then takes the file from underneath a caller that
    /// is still using it, which is worse than the leak the option was going to prevent.
    #[test]
    fn only_the_last_close_reports_last() {
        let mut counts = OpenCounts::default();
        counts.opened(7);
        assert_eq!(counts.count(7), 1);
        counts.opened(7);
        assert_eq!(counts.count(7), 2);

        assert!(!counts.closed(7), "the first close is not the last");
        assert_eq!(counts.count(7), 1);
        assert!(counts.closed(7), "the second close is");
        assert_eq!(counts.count(7), 0, "and nothing is left counted");

        // A close for an inode this driver never counted reports last rather than leaking a counter.
        assert!(counts.closed(99));
        assert_eq!(counts.count(99), 0);
    }

    /// Two inodes are counted independently -- closing one must not make another look finished.
    #[test]
    fn counts_are_per_inode() {
        let mut counts = OpenCounts::default();
        counts.opened(1);
        counts.opened(2);
        assert!(counts.closed(1), "one handle on 1, so its close is the last");
        assert_eq!(counts.count(1), 0);
        assert_eq!(counts.count(2), 1, "inode 2 is untouched");
        assert!(counts.closed(2));
    }
}
