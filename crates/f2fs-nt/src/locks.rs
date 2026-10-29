// SPDX-License-Identifier: GPL-2.0-only
//! The per-inode byte-range lock table.
//!
//! NT byte-range locks are **per inode**, not per handle: two handles on one file must see one lock
//! state, which is why the reference embeds one `FILE_LOCK` in the file's control block
//! (`fastfat/fatstruc.h`, initialised in `strucsup.c:1555`).  This driver has no control block kept
//! across requests -- a handle carries a [`FileContext`](crate::context::FileContext) and nothing else
//! -- so the equivalent is one `FILE_LOCK` per inode, allocated on the first lock request for that
//! inode.
//!
//! The bookkeeping is here, without FFI, so that the part that can silently leak or free a live lock
//! is testable on the host: the module compiles and its tests run on Linux, while the kernel calls that
//! allocate, unlock and free live in `dispatch.rs` behind `#[cfg(windows)]`.
//!
//! ## What the two numbers mean
//!
//! An entry is `(inode, handle)` where `handle` is the address `FsRtlAllocateFileLock` returned,
//! carried as a `usize` because this module must compile where the kernel does not.  **Zero is not a
//! handle**: the allocator returning null is a failure, and the caller must not record it.
//!
//! ## Why the lifetime is counted at close and not at cleanup
//!
//! `IRP_MJ_CLEANUP` arrives when a handle is closed; `IRP_MJ_CLOSE` arrives when the **file object is
//! deleted**, and the I/O manager holds a reference on the file object for every request still in
//! flight.  So a `FILE_LOCK` can only be freed when the last file object for the inode is deleted --
//! freeing it at the last *cleanup* is a use-after-free for a blocking lock that was queued by a file
//! object whose own close has not happened yet.  That is the case [`LockTable::object_opened`] and
//! [`LockTable::object_closed`] exist for, and it is why the reference FSDs keep the `FILE_LOCK` in a
//! reference-counted control block that outlives every file object.
//!
//! ## Why the release is narrower than the reference's
//!
//! `fastfat` calls `FsRtlFastUnlockAll(FileLock, FileObject, Process, NULL)` on **every** cleanup
//! (`cleanup.c:719`) and relies on the package to drop exactly that file object's ranges.  On NT it
//! does.  **On ReactOS 0.4.16 -- the kernel this project measures on -- it does not:** the
//! exclusive-range loop walks the whole range table and unlocks every entry, with each entry's own
//! process (`0.4.16 ntoskrnl/fsrtl/filelock.c:1058-1076`).  Master has since added the
//! `ProcessId != Process` filter; the release kernel has not, and the guest measured the consequence:
//! a child process that had never taken a lock opened the file, had its read correctly refused,
//! closed -- and its cleanup removed the parent's exclusive lock.  The next process's write was then
//! allowed and the holder's own `UnlockFileEx` answered `ERROR_NOT_LOCKED`.
//!
//! So [`LockTable::release_on_last_object`] releases only when one file object is left, where "every
//! range in the table" and "this object's ranges" are the same set.  The cost is stated rather than
//! hidden: on 0.4.16 a lock taken by a handle that closes while another handle on the same inode
//! remains is released no earlier than the last file object's cleanup.
//!
//! ## What the two moments are
//!
//! * **cleanup**, last object only: the ranges go (`FsRtlFastUnlockAll`), nothing is freed;
//! * **close**, last file object only: the `FILE_LOCK` is uninitialised and freed
//!   (`FsRtlUninitializeFileLock`, then `FsRtlFreeFileLock`).
//!
//! The order -- unlock before free, and free only at the last object -- is what the tests pin.

use alloc::collections::BTreeMap;

/// One `FILE_LOCK` per inode, plus how many file objects name that inode.
#[derive(Debug, Default)]
pub struct LockTable {
    entries: BTreeMap<u32, usize>,
    objects: BTreeMap<u32, u32>,
}

impl LockTable {
    /// A table with no locks and no open file objects.
    #[must_use]
    pub const fn new() -> Self {
        Self { entries: BTreeMap::new(), objects: BTreeMap::new() }
    }

    /// Records one more file object on `ino`, at create.
    ///
    /// Every `IRP_MJ_CREATE` that installs a file context calls this, whether or not the file is ever
    /// locked: the count is what tells the close path whether the inode's `FILE_LOCK` may be freed.
    pub fn object_opened(&mut self, ino: u32) {
        *self.objects.entry(ino).or_insert(0) += 1;
    }

    /// Records one fewer file object on `ino`, at close; reports whether that was the **last** one.
    ///
    /// An inode with no recorded object reports `true`, the same honest default
    /// [`OpenCounts`](crate::context::OpenCounts) uses: a close for something this driver never opened
    /// leaves nothing of ours alive, so "last" is the answer that frees rather than the one that leaks.
    pub fn object_closed(&mut self, ino: u32) -> bool {
        match self.objects.get_mut(&ino) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                self.objects.remove(&ino);
                true
            }
        }
    }

    /// How many file objects name `ino`, for a test or a diagnostic.
    #[must_use]
    pub fn objects(&self, ino: u32) -> u32 {
        self.objects.get(&ino).copied().unwrap_or(0)
    }

    /// The lock handle for `ino`, if that inode has byte-range locks.
    ///
    /// `None` is the common case and means **there is nothing to check**: an inode nobody has locked
    /// cannot refuse I/O, and allocating a `FILE_LOCK` on the read path to ask would be a pool
    /// allocation per file for a question with a known answer.
    #[must_use]
    pub fn handle(&self, ino: u32) -> Option<usize> {
        self.entries.get(&ino).copied()
    }

    /// Records `handle` as the lock for `ino`, returning the handle it replaced.
    ///
    /// A replacement is returned rather than dropped silently so the caller can free it; the one call
    /// site allocates only when [`Self::handle`] said there was none, and this return value is the
    /// check that the two cannot disagree without somebody seeing it.
    pub fn record(&mut self, ino: u32, handle: usize) -> Option<usize> {
        self.entries.insert(ino, handle)
    }

    /// Forgets `ino`'s lock, returning the handle so the caller can free it.
    pub fn remove(&mut self, ino: u32) -> Option<usize> {
        self.entries.remove(&ino)
    }

    /// How many inodes hold locks, for a test or a diagnostic.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no inode holds a lock.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops the inode's remaining ranges **only when this is the last live file object**, and frees
    /// nothing.
    ///
    /// # Why not on every cleanup, the way `fastfat` does it
    ///
    /// The reference calls `FsRtlFastUnlockAll(FileLock, FileObject, Process, NULL)` on every cleanup
    /// (`fastfat/cleanup.c:719`), and on NT that drops exactly this file object's ranges.  **ReactOS
    /// 0.4.16 -- the kernel this project measures on -- does not apply the process filter in its
    /// exclusive-range loop.**  Its `FsRtlFastUnlockAll`
    /// (`reactos 0.4.16 ntoskrnl/fsrtl/filelock.c:1058-1076`) walks the whole range table and calls
    /// `FsRtlFastUnlockSingle` for every entry, with each entry's own process, so one file object's
    /// cleanup removes *another process's* locks on the same inode.  Master has since added the
    /// `ProcessId != Process` filter; the release kernel has not.
    ///
    /// Measured on the guest: a child process that had never taken a lock opened the file, had its read
    /// refused by the lock (correct), then closed -- and its cleanup removed the parent's exclusive
    /// range.  The next child's write was allowed, and the parent's own `UnlockFileEx` answered
    /// `ERROR_NOT_LOCKED`.
    ///
    /// So this driver releases at cleanup only when there is **one file object left**, where "every
    /// exclusive range in the table" and "this object's ranges" are the same set.  The cost is stated
    /// rather than hidden: on a kernel where the filter is missing, a lock taken by a handle that closes
    /// while another handle on the same inode remains stays held until the last file object closes.  On
    /// NT the filter exists and the same call would be narrower, so this is conservative in the one
    /// direction that cannot corrupt another process's lock.
    ///
    /// Returns whether it released.
    pub fn release_on_last_object<U>(&self, ino: u32, unlock: U) -> bool
    where
        U: FnOnce(usize),
    {
        if self.objects(ino) > 1 {
            return false;
        }
        match self.handle(ino) {
            Some(handle) => {
                unlock(handle);
                true
            }
            None => false,
        }
    }

    /// Frees `ino`'s lock, once [`Self::object_closed`] has said the last file object is gone.
    ///
    /// `free(handle)` must uninitialise and free the package object.  Returns whether it did, so the
    /// caller's claim ("the last close frees it") is observable.  **A file object still naming the inode
    /// refuses the free even if the caller asks**: that is the use-after-free this whole count exists to
    /// prevent, and putting the refusal in the type means a call site cannot reintroduce it.  Freeing
    /// never happens from [`Self::release`] either.
    pub fn free<F>(&mut self, ino: u32, free: F) -> bool
    where
        F: FnOnce(usize),
    {
        if self.objects(ino) != 0 {
            return false;
        }
        match self.entries.remove(&ino) {
            Some(handle) => {
                free(handle);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LockTable;

    /// The shape the table exists for: **one lock per inode**, found by inode number.
    #[test]
    fn one_handle_per_inode_and_no_confusion_between_inodes() {
        let mut table = LockTable::new();
        assert!(table.handle(3).is_none(), "an untouched inode has nothing to check");
        assert_eq!(table.record(3, 0x1000), None);
        assert_eq!(table.record(4, 0x2000), None);
        assert_eq!(table.handle(3), Some(0x1000));
        assert_eq!(table.handle(4), Some(0x2000));
        assert_eq!(table.len(), 2);
        assert_eq!(table.remove(3), Some(0x1000));
        assert_eq!(table.handle(3), None);
        assert_eq!(table.handle(4), Some(0x2000), "another inode's lock is not touched");
        assert_eq!(table.remove(3), None, "a second removal has nothing to return");
    }

    /// A second record for the same inode must hand the old handle back, not drop it on the floor.
    ///
    /// This cannot happen through the one call site -- it asks first -- and that is exactly why the
    /// table returns it: the invariant is in the type's behaviour rather than in a comment.
    #[test]
    fn recording_twice_returns_the_handle_it_replaced() {
        let mut table = LockTable::new();
        table.record(9, 0x11);
        assert_eq!(table.record(9, 0x22), Some(0x11));
        assert_eq!(table.handle(9), Some(0x22));
        assert_eq!(table.len(), 1);
    }

    /// The file-object count is per inode, and only its last decrement reports last.
    #[test]
    fn the_last_file_object_close_is_the_only_one_that_reports_last() {
        let mut table = LockTable::new();
        table.object_opened(5);
        table.object_opened(5);
        assert_eq!(table.objects(5), 2);
        assert!(!table.object_closed(5), "the first of two file objects is not the last");
        assert_eq!(table.objects(5), 1);
        assert!(table.object_closed(5), "the second is");
        assert_eq!(table.objects(5), 0);
        // An inode this driver never opened reports last, so a stray close frees rather than leaks.
        assert!(table.object_closed(77));
    }

    /// **The lifetime, end to end**: cleanup releases only at the last file object and never frees;
    /// the last close frees, and never before the release.
    ///
    /// The order and the "last object only" rule are both load-bearing.  The rule is the workaround for
    /// the measured ReactOS 0.4.16 defect documented on [`super::LockTable::release_on_last_object`]:
    /// calling `FsRtlFastUnlockAll` while another file object is alive destroys that object's exclusive
    /// ranges on the release kernel.
    #[test]
    fn cleanup_releases_only_at_the_last_object_and_only_the_last_close_frees() {
        use alloc::vec;
        use alloc::vec::Vec;
        use core::cell::RefCell;

        let mut table = LockTable::new();
        let log: RefCell<Vec<&'static str>> = RefCell::new(vec![]);

        table.object_opened(5);
        table.object_opened(5);
        table.record(5, 0xabc);

        // First object's cleanup, with another object still alive: **nothing is unlocked**.  This is
        // the case that removed the parent's lock on the guest.
        assert!(!table.release_on_last_object(5, |_| log.borrow_mut().push("unlock")));
        assert!(log.borrow().is_empty(), "another file object's locks must not be dropped");
        assert!(!table.object_closed(5));

        // Last object's cleanup: the ranges go, and nothing is freed yet.
        assert!(table.release_on_last_object(5, |handle| {
            assert_eq!(handle, 0xabc);
            log.borrow_mut().push("unlock");
        }));
        assert_eq!(*log.borrow(), ["unlock"]);
        assert!(!table.free(5, |_| log.borrow_mut().push("free")), "one object is still alive");
        assert!(table.handle(5).is_some());

        // Last close: free, exactly once, and the table forgets it.
        assert!(table.object_closed(5));
        assert!(table.free(5, |handle| {
            assert_eq!(handle, 0xabc);
            log.borrow_mut().push("free");
        }));
        assert_eq!(*log.borrow(), ["unlock", "free"]);
        assert!(table.handle(5).is_none());
        assert!(table.is_empty());
    }

    /// Releasing an inode nobody locked calls nothing at all -- no allocation, no kernel call.
    #[test]
    fn releasing_an_unlocked_inode_calls_nothing() {
        use core::cell::Cell;

        let table = LockTable::new();
        let called = Cell::new(false);
        table.release_on_last_object(7, |_| called.set(true));
        assert!(!called.get(), "there is no FILE_LOCK to unlock");
    }
}
