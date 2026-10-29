// SPDX-License-Identifier: GPL-2.0-only
//! The cache manager's two structures, laid out by this driver and read by `Cc`.
//!
//! `CcInitializeCacheMap` is handed a `CC_FILE_SIZES` (three `LARGE_INTEGER`s) and a
//! `CACHE_MANAGER_CALLBACKS` (four function pointers) **by address**, and it keeps the pointers, so
//! both have to stay alive for the life of the cache map.  Their layouts are measured rather than
//! assumed, like every other structure this driver gives the kernel:
//!
//! | structure | x86-64 | i386 |
//! | --- | --- | --- |
//! | `sizeof(CC_FILE_SIZES)` | 24 | 24 |
//! | `offsetof(CC_FILE_SIZES, FileSize)` | 8 | 8 |
//! | `offsetof(CC_FILE_SIZES, ValidDataLength)` | 16 | 16 |
//! | `sizeof(CACHE_MANAGER_CALLBACKS)` | 32 | 16 |
//! | `offsetof(..., ReleaseFromLazyWrite)` | 8 | 4 |
//! | `offsetof(..., AcquireForReadAhead)` | 16 | 8 |
//! | `offsetof(..., ReleaseFromReadAhead)` | 24 | 12 |
//!
//! # What the cache manager does with them
//!
//! ReactOS 0.4.16's `CcInitializeCacheMap` (`ntoskrnl/cc/fs.c:78`) calls
//! `CcRosInitializeFileCache` (`cc/view.c:1286`), which
//!
//! * stores the sizes and the callbacks in a `SharedCacheMap` it allocates and publishes through
//!   `FILE_OBJECT::SectionObjectPointer->SharedCacheMap` -- the second pointer of the per-inode block
//!   this driver already owns;
//! * allocates a `PrivateCacheMap` **per file object** and hangs it on the file object;
//! * and, for the first handle, creates the cache's own section with
//!   `MmCreateSection(..., PAGE_READWRITE, SEC_RESERVE, ..., FileObject)`.
//!
//! That last step is why the sections phase had to come first: the cache manager's pages are a section
//! over this driver's file object, and every cache miss becomes an `IRP_MJ_READ` with `IRP_PAGING_IO`
//! -- the path measured in `docs/vm-evidence.md`.
//!
//! The callbacks are the cache manager's way of asking the filesystem for permission: the lazy writer
//! thread calls `AcquireForLazyWrite(context, wait)`, writes the page (through this driver's paging
//! write), then calls `ReleaseFromLazyWrite(context)`.  The context is the inode's `ERESOURCE`, and the
//! callbacks acquire and release exactly that -- **not** the request gate: the lazy writer's write must
//! be able to take the gate itself, so holding it in the callback would deadlock a non-recursive gate.

/// One file's sizes, as `Cc` wants them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileSizes {
    /// `AllocationSize`: bytes reserved for the file.
    pub allocation: u64,
    /// `FileSize`: the end of file.
    pub file_size: u64,
    /// `ValidDataLength`: the part of the file that holds real data.
    pub valid_data_length: u64,
}

/// The bytes of a `CC_FILE_SIZES`, ready to hand to `CcInitializeCacheMap`/`CcSetFileSizes`.
#[repr(C, align(8))]
pub struct SizesBlock {
    /// The encoded structure.
    pub bytes: [u8; crate::measured::CC_FILE_SIZES_SIZE],
}

impl SizesBlock {
    /// Encodes `sizes`.
    #[must_use]
    pub fn new(sizes: FileSizes) -> Self {
        let mut block = Self { bytes: [0; crate::measured::CC_FILE_SIZES_SIZE] };
        block.set(sizes);
        block
    }

    /// Overwrites the block with `sizes`.
    pub fn set(&mut self, sizes: FileSizes) {
        let put = |at: usize, value: u64, bytes: &mut [u8; crate::measured::CC_FILE_SIZES_SIZE]| {
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        };
        put(crate::measured::CC_FS_ALLOCATION, sizes.allocation, &mut self.bytes);
        put(crate::measured::CC_FS_SIZE, sizes.file_size, &mut self.bytes);
        // `ValidDataLength` may not run past the file size; the cache manager asserts on it.
        put(
            crate::measured::CC_FS_VDL,
            sizes.valid_data_length.min(sizes.file_size),
            &mut self.bytes,
        );
    }

    /// The sizes currently encoded.
    #[must_use]
    pub fn get(&self) -> FileSizes {
        let get = |at: usize| {
            u64::from_le_bytes(self.bytes[at..at + 8].try_into().expect("eight bytes"))
        };
        FileSizes {
            allocation: get(crate::measured::CC_FS_ALLOCATION),
            file_size: get(crate::measured::CC_FS_SIZE),
            valid_data_length: get(crate::measured::CC_FS_VDL),
        }
    }

    /// The structure's address, which is what the cache manager is given.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.bytes.as_ptr()
    }
}

/// The four callbacks, in the order the kernel's structure places them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Callbacks {
    /// `AcquireForLazyWrite(Context, Wait)`: TRUE when the lock was taken.
    pub lazy_acquire: usize,
    /// `ReleaseFromLazyWrite(Context)`.
    pub lazy_release: usize,
    /// `AcquireForReadAhead(Context, Wait)`.
    pub ahead_acquire: usize,
    /// `ReleaseFromReadAhead(Context)`.
    pub ahead_release: usize,
}

/// The bytes of a `CACHE_MANAGER_CALLBACKS`, ready to hand to `CcInitializeCacheMap`.
#[repr(C, align(8))]
pub struct CallbacksBlock {
    /// The encoded structure.
    pub bytes: [u8; crate::measured::CC_CALLBACKS_SIZE],
}

impl CallbacksBlock {
    /// Encodes `callbacks`.
    #[must_use]
    pub fn new(callbacks: Callbacks) -> Self {
        let mut block = Self { bytes: [0; crate::measured::CC_CALLBACKS_SIZE] };
        for (at, function) in [
            (crate::measured::CC_CB_LAZY_ACQUIRE, callbacks.lazy_acquire),
            (crate::measured::CC_CB_LAZY_RELEASE, callbacks.lazy_release),
            (crate::measured::CC_CB_AHEAD_ACQUIRE, callbacks.ahead_acquire),
            (crate::measured::CC_CB_AHEAD_RELEASE, callbacks.ahead_release),
        ] {
            block.bytes[at..at + core::mem::size_of::<usize>()]
                .copy_from_slice(&function.to_le_bytes());
        }
        block
    }

    /// The structure's address.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.bytes.as_ptr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The encodings are the measured layouts: each field lands where the kernel reads it.
    #[test]
    fn the_layouts_are_the_measured_ones() {
        assert_eq!(crate::measured::CC_FILE_SIZES_SIZE, 24);
        assert!(crate::measured::CC_FS_SIZE > crate::measured::CC_FS_ALLOCATION);
        assert!(crate::measured::CC_FS_VDL > crate::measured::CC_FS_SIZE);
        // The callback table is four pointers, in the documented order, and its last entry ends inside it.
        assert_eq!(
            crate::measured::CC_CALLBACKS_SIZE,
            4 * core::mem::size_of::<usize>()
        );
        assert!(crate::measured::CC_CB_LAZY_RELEASE > crate::measured::CC_CB_LAZY_ACQUIRE);
        assert!(crate::measured::CC_CB_AHEAD_ACQUIRE > crate::measured::CC_CB_LAZY_RELEASE);
        assert!(crate::measured::CC_CB_AHEAD_RELEASE > crate::measured::CC_CB_AHEAD_ACQUIRE);
        assert!(
            crate::measured::CC_CB_AHEAD_RELEASE + core::mem::size_of::<usize>()
                <= crate::measured::CC_CALLBACKS_SIZE
        );
    }

    /// The three sizes round trip, and a valid-data length past the file size is clamped -- the cache
    /// manager asserts on that, and a boot should not die for a stale size.
    #[test]
    fn the_sizes_round_trip_and_clamp() {
        let mut block = SizesBlock::new(FileSizes {
            allocation: 8192,
            file_size: 5000,
            valid_data_length: 9000,
        });
        assert_eq!(
            block.get(),
            FileSizes { allocation: 8192, file_size: 5000, valid_data_length: 5000 }
        );
        block.set(FileSizes { allocation: 0, file_size: 0, valid_data_length: 0 });
        assert_eq!(block.get(), FileSizes::default());
    }

    /// Each callback lands at its own measured slot, so the lazy writer cannot call the read-ahead
    /// release by mistake.
    #[test]
    fn the_callback_table_lands_each_function_in_its_slot() {
        let table = Callbacks { lazy_acquire: 0x11, lazy_release: 0x22, ahead_acquire: 0x33, ahead_release: 0x44 };
        let block = CallbacksBlock::new(table);
        let read = |at: usize| {
            usize::from_le_bytes(
                block.bytes[at..at + core::mem::size_of::<usize>()]
                    .try_into()
                    .expect("a pointer-sized slice"),
            )
        };
        assert_eq!(read(crate::measured::CC_CB_LAZY_ACQUIRE), 0x11);
        assert_eq!(read(crate::measured::CC_CB_LAZY_RELEASE), 0x22);
        assert_eq!(read(crate::measured::CC_CB_AHEAD_ACQUIRE), 0x33);
        assert_eq!(read(crate::measured::CC_CB_AHEAD_RELEASE), 0x44);
    }
}
