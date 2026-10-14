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

use crate::serve::FileFacts;
use crate::serve::VolumeFacts;

/// A mounted volume's state, held in the driver's device extension.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VolumeContext {
    /// What a volume query answers with.
    pub facts: VolumeFacts,
    /// The volume's size in blocks, for the bounds every read and write is checked against.
    pub total_blocks: u64,
    /// The mounted volume, once `IRP_MN_MOUNT_VOLUME` has claimed one.  `None` means attached but
    /// not mounted, and every operation that needs the tree refuses rather than guessing.
    pub mount: Option<crate::perform::Mount>,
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
}

impl FileContext {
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
        let context = FileContext { ino: 42, facts: facts(), is_directory: false };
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
