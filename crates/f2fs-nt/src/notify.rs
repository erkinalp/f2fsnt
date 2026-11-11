//! Directory-change notification.
//!
//! `IRP_MJ_DIRECTORY_CONTROL` / `IRP_MN_NOTIFY_CHANGE_DIRECTORY` is the request behind every
//! `ReadDirectoryChangesW`.  This module gives the kernel's notification package what it needs:
//!
//! * a per-volume `NOTIFY_SYNC` and watch list ([`Notify`]);
//! * a **stable** directory name per watched directory.  The package stores the
//!   `PUNICODE_STRING` pointer rather than copying it (`ntoskrnl/fsrtl/notify.c:879`), so the
//!   name has to live for the mount's lifetime, which is what [`DirName`]'s boxed slice and
//!   boxed `UnicodeString` provide; and
//! * [`Notify::report`], which turns one change in a parent directory into an
//!   `FsRtlNotifyFullReportChange` call with the byte offset convention the package documents
//!   (`fatprocs.h:2169`: the byte before `TargetNameOffset` is the separating backslash).
//!
//! The names are synthetic, not on-disk paths: a directory is reported under `\D<inode>` and a
//! child as `\D<inode>\<name>`.  The package only compares the directory prefix, so the names
//! never have to be resolvable -- what matters is that the prefix is unique per directory and
//! stable while a watch is pending.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_void;

/// `FILE_NOTIFY_CHANGE_FILE_NAME`.
pub const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
/// `FILE_NOTIFY_CHANGE_DIR_NAME`.
pub const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
/// `FILE_NOTIFY_CHANGE_ATTRIBUTES`.
pub const FILE_NOTIFY_CHANGE_ATTRIBUTES: u32 = 0x0000_0004;
/// `FILE_NOTIFY_CHANGE_SIZE`.
pub const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
/// `FILE_NOTIFY_CHANGE_LAST_WRITE`.
pub const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
/// `FILE_NOTIFY_CHANGE_LAST_ACCESS`.
pub const FILE_NOTIFY_CHANGE_LAST_ACCESS: u32 = 0x0000_0020;
/// `FILE_NOTIFY_CHANGE_CREATION`.
pub const FILE_NOTIFY_CHANGE_CREATION: u32 = 0x0000_0040;
/// `FILE_NOTIFY_CHANGE_SECURITY`.
pub const FILE_NOTIFY_CHANGE_SECURITY: u32 = 0x0000_0100;

/// `FILE_ACTION_ADDED`.
pub const FILE_ACTION_ADDED: u32 = 0x0000_0001;
/// `FILE_ACTION_REMOVED`.
pub const FILE_ACTION_REMOVED: u32 = 0x0000_0002;
/// `FILE_ACTION_MODIFIED`.
pub const FILE_ACTION_MODIFIED: u32 = 0x0000_0003;
/// `FILE_ACTION_RENAMED_OLD_NAME`.
pub const FILE_ACTION_RENAMED_OLD_NAME: u32 = 0x0000_0004;
/// `FILE_ACTION_RENAMED_NEW_NAME`.
pub const FILE_ACTION_RENAMED_NEW_NAME: u32 = 0x0000_0005;

/// The synthetic directory name for a directory inode: `\D<ino>`, UTF-16.
///
/// The leading backslash matters: the reported child is `\D<ino>\<name>`, so the byte before the
/// name's offset is a backslash, which is the layout the notification package asserts.
#[must_use]
pub fn directory_name(ino: u32) -> Vec<u16> {
    let mut text = Vec::with_capacity(12);
    for unit in "\\D".encode_utf16() {
        text.push(unit);
    }
    for digit in alloc::format!("{ino}").encode_utf16() {
        text.push(digit);
    }
    text
}

#[cfg(windows)]
use crate::ffi::{self, ListEntry, UnicodeString, PVOID};

/// One watched directory's stable `UnicodeString`.
#[cfg(windows)]
struct DirName {
    /// The UTF-16 text, boxed so its address is stable across map rebalancing.
    text: Box<[u16]>,
    /// The struct the package keeps a pointer to.  Its `Buffer` points into `text`.
    us: UnicodeString,
}

#[cfg(windows)]
impl DirName {
    fn new(ino: u32) -> Self {
        let text = directory_name(ino).into_boxed_slice();
        let mut this = Self {
            text,
            us: UnicodeString {
                Length: 0,
                MaximumLength: 0,
                Buffer: core::ptr::null_mut(),
            },
        };
        // The box is heap-allocated, so `text`'s address does not move when `this` does.
        this.us = UnicodeString {
            Length: u16::try_from(this.text.len() * 2).unwrap_or(u16::MAX),
            MaximumLength: u16::try_from(this.text.len() * 2).unwrap_or(u16::MAX),
            Buffer: this.text.as_ptr().cast_mut(),
        };
        this
    }
}

/// The volume's notification state.
#[cfg(windows)]
pub struct Notify {
    /// The opaque `NOTIFY_SYNC` `FsRtlNotifyInitializeSync` allocated.
    sync: PVOID,
    /// The watch list the package links `NOTIFY_CHANGE` entries into.
    list: ListEntry,
    /// Whether `sync` is live.
    initialized: bool,
    /// Names of the directories that have ever been watched, kept for the mount's lifetime.
    names: BTreeMap<u32, Box<DirName>>,
    /// Watches currently pending.  Used as a cheap "is anyone listening" gate before a report.
    watches: usize,
}

#[cfg(windows)]
impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl Notify {
    /// An uninitialized notification state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sync: core::ptr::null_mut(),
            list: ListEntry {
                Flink: core::ptr::null_mut(),
                Blink: core::ptr::null_mut(),
            },
            initialized: false,
            names: BTreeMap::new(),
            watches: 0,
        }
    }

    /// Whether there is at least one watch that could match a report.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.initialized && self.watches > 0
    }

    /// Allocates the `NOTIFY_SYNC` and an empty list on first use.
    fn ensure(&mut self) -> bool {
        if self.initialized {
            return true;
        }
        let mut sync: PVOID = core::ptr::null_mut();
        // SAFETY: the package allocates the structure itself and writes the pointer to `sync`.
        unsafe { ffi::FsRtlNotifyInitializeSync(&mut sync) };
        if sync.is_null() {
            return false;
        }
        self.sync = sync;
        self.list = ListEntry {
            Flink: core::ptr::null_mut(),
            Blink: core::ptr::null_mut(),
        };
        // A `LIST_ENTRY` initialized in place points at itself.
        let head: *mut ListEntry = &mut self.list;
        self.list.Flink = head.cast::<c_void>();
        self.list.Blink = head.cast::<c_void>();
        self.initialized = true;
        true
    }

    /// Queues `irp` as a watch on `ino`, owned by the handle whose context is `fcb`.
    ///
    /// `filter` is the caller's `CompletionFilter`; `tree` is `SL_WATCH_TREE`.  The caller must
    /// have marked the IRP pending and must return `STATUS_PENDING`.
    pub fn watch(&mut self, fcb: PVOID, ino: u32, irp: PVOID, tree: bool, filter: u32) {
        if !self.ensure() {
            return;
        }
        let name = self.names.entry(ino).or_insert_with(|| Box::new(DirName::new(ino)));
        let us: *mut UnicodeString = &mut name.us;
        // SAFETY: `DbgPrint` takes a NUL-terminated format and the arguments its verbs name.
        unsafe {
            ffi::DbgPrint(
                b"notify: watch fcb=%p ino=%u irp=%p sync=%p us=%p len=%u\n\0".as_ptr(),
                fcb, ino, irp, self.sync, us.cast::<core::ffi::c_void>(), u32::from(name.us.Length),
            )
        };
        // SAFETY: `sync`/`list` are initialized, `us` outlives the watch (it lives in `names` for
        // the mount's lifetime), and `irp` is the live request the caller owns.
        unsafe {
            ffi::FsRtlNotifyFullChangeDirectory(
                self.sync,
                &mut self.list,
                fcb,
                us,
                u8::from(tree),
                0,
                filter,
                irp,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            );
        }
        self.watches += 1;
        // SAFETY: as above.
        unsafe { ffi::DbgPrint(b"notify: watch queued\n\0".as_ptr()) };
    }

    /// Reports `name` (UTF-8, one component) changed in directory `ino`.
    ///
    /// `filter` is the change class the action belongs to (`FILE_NOTIFY_CHANGE_FILE_NAME` for an
    /// add/remove/rename, `FILE_NOTIFY_CHANGE_SIZE` for a write); the package completes the watches
    /// whose filter includes it.
    pub fn report(&mut self, ino: u32, name: &[u8], filter: u32, action: u32) {
        if !self.is_active() {
            return;
        }
        let Some(dir) = self.names.get(&ino) else {
            return;
        };
        let mut full: Vec<u16> = dir.text.to_vec();
        full.push(u16::from(b'\\'));
        let start = full.len();
        let name16 = String::from_utf8_lossy(name);
        full.extend(name16.encode_utf16());
        let length = u16::try_from(full.len() * 2).unwrap_or(u16::MAX);
        let mut target = UnicodeString {
            Length: length,
            MaximumLength: length,
            Buffer: full.as_mut_ptr(),
        };
        // The offset is the byte position of the last component; the byte before it is the
        // separating backslash, which is the convention the package asserts.
        let offset = u16::try_from(start * 2).unwrap_or(u16::MAX);
        // SAFETY: `sync`/`list` are live, the target string outlives this call, and the optional
        // strings are NULL.
        unsafe {
            ffi::DbgPrint(
                b"notify: report ino=%u len=%u off=%u action=%u\n\0".as_ptr(),
                ino, u32::from(target.Length), u32::from(offset), action,
            )
        };
        unsafe {
            ffi::FsRtlNotifyFullReportChange(
                self.sync,
                &mut self.list,
                &mut target,
                offset,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                filter,
                action,
                core::ptr::null_mut(),
            );
        }
    }

    /// Cancels the watches owned by one file object, on cleanup.
    pub fn cleanup(&mut self, fcb: PVOID) {
        if !self.initialized || fcb.is_null() {
            return;
        }
        // SAFETY: the sync and list are live for the mount; `fcb` is the same context the watch
        // was queued with.
        unsafe { ffi::FsRtlNotifyCleanup(self.sync, &mut self.list, fcb) };
        self.watches = self.watches.saturating_sub(1);
    }

    /// Frees the `NOTIFY_SYNC`.  Only at unmount, after every cleanup.
    pub fn destroy(&mut self) {
        if !self.initialized {
            return;
        }
        // SAFETY: the pointer came from `FsRtlNotifyInitializeSync` and is freed once.
        unsafe { ffi::FsRtlNotifyUninitializeSync(&mut self.sync) };
        self.sync = core::ptr::null_mut();
        self.initialized = false;
        self.names.clear();
        self.watches = 0;
    }
}

/// Host-build stand-in: the notification package exists only in the kernel, so the host tests see
/// the pure name and constant helpers but no live watches.
#[cfg(not(windows))]
pub struct Notify {
    /// Always zero on the host.
    watches: usize,
}

#[cfg(not(windows))]
impl Notify {
    /// An inert state.
    #[must_use]
    pub const fn new() -> Self {
        Self { watches: 0 }
    }

    /// No watch can exist on the host.
    #[must_use]
    pub fn is_active(&self) -> bool {
        false
    }

    /// Inert.
    pub fn watch(&mut self, _fcb: *mut c_void, _ino: u32, _irp: *mut c_void, _tree: bool, _filter: u32) {}

    /// Inert.
    pub fn report(&mut self, _ino: u32, _name: &[u8], _filter: u32, _action: u32) {}

    /// Inert.
    pub fn cleanup(&mut self, _fcb: *mut c_void) {}

    /// Inert.
    pub fn destroy(&mut self) {}
}

#[cfg(not(windows))]
impl Default for Notify {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_name_is_a_unique_prefix() {
        assert_eq!(String::from_utf16(&directory_name(0)).unwrap(), "\\D0");
        assert_eq!(String::from_utf16(&directory_name(42)).unwrap(), "\\D42");
    }

    #[test]
    fn the_report_offset_points_at_the_last_component() {
        // `\D42\file`: the name starts at byte 10 (five UTF-16 units), and the unit before it is
        // the backslash the notification package asserts.
        let dir = directory_name(42);
        let start = dir.len() + 1;
        assert_eq!(start * 2, 10);
        assert_eq!(String::from_utf16(&dir).unwrap(), "\\D42");
    }

    #[test]
    fn the_filter_constants_are_the_win32_values() {
        assert_eq!(FILE_NOTIFY_CHANGE_FILE_NAME, 0x1);
        assert_eq!(FILE_NOTIFY_CHANGE_DIR_NAME, 0x2);
        assert_eq!(FILE_NOTIFY_CHANGE_SIZE, 0x8);
        assert_eq!(FILE_NOTIFY_CHANGE_LAST_WRITE, 0x10);
        assert_eq!(FILE_ACTION_ADDED, 1);
        assert_eq!(FILE_ACTION_RENAMED_OLD_NAME, 4);
    }
}
