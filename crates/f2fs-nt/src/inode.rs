// SPDX-License-Identifier: GPL-2.0-only
//! The per-inode block: the section pointers the memory manager fills in, and the
//! `FSRTL_COMMON_FCB_HEADER` the memory manager reads.
//!
//! Two contracts meet in one allocation, because the memory manager needs both at the same
//! `FILE_OBJECT`:
//!
//! * **`FILE_OBJECT::SectionObjectPointer`** must name a `SECTION_OBJECT_POINTERS` (three pointers)
//!   or `NtCreateSection` refuses the file (`ntsection.c:1495` / `mm/section.c:2455`), and no
//!   executable or DLL on the volume can be loaded.
//! * **`FILE_OBJECT::FsContext`** must point at an `FSRTL_COMMON_FCB_HEADER` whose `ValidDataLength`
//!   the page-in path reads to decide whether a page holds file data or is a zero-filled hole
//!   (`ntoskrnl/mm/section.c:1800-1802`).  This driver learned that the hard way: with a per-handle
//!   context published as `FsContext`, the cast read a `Vec` pointer as a valid-data length, every page
//!   looked "past the end of valid data", and the guest mapped a file as **zeros without ever asking
//!   the filesystem for a byte** -- no paging read reached the driver at all.
//!
//! So one non-paged block per inode carries both:
//!
//! ```text
//! offset 0                     SECTION_OBJECT_POINTERS   (DataSectionObject, SharedCacheMap, ImageSectionObject)
//! SECTION_SIZE                 FSRTL_COMMON_FCB_HEADER   (NodeTypeCode .. ValidDataLength)
//! RESOURCE_OFFSET              ERESOURCE                 (the header's Resource points here)
//! INO_OFFSET                   u32 inode number
//! ```
//!
//! and the block is freed after the last file object on the inode is deleted.  A section holds a
//! reference to its file object, so `IRP_MJ_CLOSE` is the first moment the memory manager can have
//! released every section -- which is why the free is counted at close.
//!
//! The layout arithmetic is FFI-free and tested on the host; the allocation, the `ERESOURCE`
//! initialisation and the free are kernel calls in `dispatch.rs`.

use alloc::collections::BTreeMap;

/// `SECTION_OBJECT_POINTERS`: three pointers, and nothing else.
pub const SECTION_SIZE: usize = 3 * core::mem::size_of::<usize>();

/// Where the `FSRTL_COMMON_FCB_HEADER` starts.
pub const FCB_OFFSET: usize = SECTION_SIZE;

/// Where the `ERESOURCE` that the header's `Resource` points at starts.
///
/// **Padded to eight bytes**, because `ExInitializeResourceLite` documents that its storage must be:
/// it links the resource into the kernel's global resource list, and a misaligned `LIST_ENTRY` in a
/// list the whole kernel walks is not something to leave to the allocator's alignment.
pub const RESOURCE_OFFSET: usize = (FCB_OFFSET + crate::measured::FCB_SIZE + 7) & !7;

/// Where the `PagingIoResource` that the header's second resource pointer points at starts.
///
/// A second resource, not the main one: the cache manager's lazy writer acquires **this** one shared
/// while it writes a page (`fastfat/resrcsup.c:443-451`), and paging I/O must not contend with the
/// resource a future cached `CcCopyWrite` holds.  Sharing one resource would work on this kernel but
/// would make two different contracts (mutation and paging) share a lock the kernel documents apart.
pub const PAGING_RESOURCE_OFFSET: usize =
    (RESOURCE_OFFSET + crate::measured::ERESOURCE_SIZE + 7) & !7;

/// Where the `CACHE_MANAGER_CALLBACKS` table lives.
///
/// `CcInitializeCacheMap` keeps the pointer it is given, so the table has to outlive the cache map;
/// it lives in the block, whose last release is the last close on the inode.
pub const CALLBACKS_OFFSET: usize =
    (PAGING_RESOURCE_OFFSET + crate::measured::ERESOURCE_SIZE + 7) & !7;

/// Where the inode number is kept, so a block can be identified from a debugger dump.
pub const INO_OFFSET: usize = (CALLBACKS_OFFSET + crate::measured::CC_CALLBACKS_SIZE + 7) & !7;

/// Where the inode's fingerprint is kept: three `u64`s that identify *which file* this block describes.
///
/// **An inode number alone is not an identity.**  The core reuses inode numbers after a delete, and a block
/// can outlive its file (the memory manager's `DataSectionObject` lingers, and the cache manager may still
/// hold a reference), so a new file that inherits the number would inherit the old block's section and, with
/// it, the old file's cached pages.  Measured: five read-after-write rows returned the same four bytes (a
/// directory entry) for every file.  A block is reused only when this fingerprint still matches the inode
/// the create resolved.
pub const FINGERPRINT_OFFSET: usize = INO_OFFSET + 8;

/// The whole block, rounded up so a pointer access at the end stays inside it.
pub const BLOCK_SIZE: usize = (FINGERPRINT_OFFSET + 24 + 7) & !7;

/// The pool tag for an inode block.  Four ASCII bytes, little-endian like every NT tag.
pub const TAG: u32 = u32::from_le_bytes(*b"F2IN");

/// `NodeTypeCode`, a marker only this driver reads.  `'FC'`, like a control block.
pub const NODE_TYPE: u16 = 0x4643;

#[inline]
fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

#[inline]
fn get_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

fn put_usize(bytes: &mut [u8], at: usize, value: usize) {
    let width = core::mem::size_of::<usize>();
    bytes[at..at + width].copy_from_slice(&value.to_le_bytes());
}

/// The FSRTL fields of a block, as a value.
///
/// The three sizes are what the memory manager reads; `allocation` is what a query reports, and
/// `valid_data_length` is the one `MmMakeSegmentResident` consults before it reads a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sizes {
    /// `AllocationSize`: bytes allocated for the file.
    pub allocation: u64,
    /// `FileSize`: the end of file.
    pub file_size: u64,
    /// `ValidDataLength`: the part of the file that holds real data (never a hole here).
    pub valid_data_length: u64,
}

/// Initialises the header fields of a zeroed block: node type and size, the two resource pointers,
/// and the inode number.
///
/// `base` is the block's own address, and it is needed because the header stores **absolute
/// pointers** to the resources inside the block.  Storing the block-relative offset instead looked
/// right -- nothing in the sections path dereferenced them -- until `CcFlushCache` reached
/// `FsRtlAcquireFileForCcFlushEx`, which calls `ExIsResourceAcquiredSharedLite(FcbHeader->Resource)`
/// on it (`fsrtl/fastio.c:1736-1740`): the guest page-faulted reading address 0x34, the offset itself.
///
/// The `ERESOURCE`s are **not** initialised here: that is `ExInitializeResourceLite`, a kernel call,
/// and it lives in `dispatch.rs` next to the allocation.
pub fn init_block(bytes: &mut [u8], base: usize, ino: u32) {
    // **Every FCB field is relative to `FCB_OFFSET`, not to the block.**  Applying the header's own
    // offsets to the block base writes the node type and the sizes into the section pointers -- the
    // memory manager then reads a `CSHORT` node type as `DataSectionObject`, and a close that trusts
    // those words deletes an `ERESOURCE` it has just overwritten.  The guest bugchecked in
    // `ExDeleteResourceLite` on exactly that corruption.
    let at = |field: usize| FCB_OFFSET + field;
    bytes[at(crate::measured::FCB_NODETYPE)..at(crate::measured::FCB_NODETYPE) + 2]
        .copy_from_slice(&NODE_TYPE.to_le_bytes());
    bytes[at(crate::measured::FCB_NODESIZE)..at(crate::measured::FCB_NODESIZE) + 2]
        .copy_from_slice(&(crate::measured::FCB_SIZE as u16).to_le_bytes());
    put_usize(bytes, at(crate::measured::FCB_RESOURCE), base + RESOURCE_OFFSET);
    put_usize(bytes, at(crate::measured::FCB_PAGING_RESOURCE), base + PAGING_RESOURCE_OFFSET);
    bytes[INO_OFFSET..INO_OFFSET + 4].copy_from_slice(&ino.to_le_bytes());
}

/// The three sizes a block currently holds.
#[must_use]
pub fn sizes(bytes: &[u8]) -> Sizes {
    Sizes {
        allocation: get_u64(bytes, FCB_OFFSET + crate::measured::FCB_ALLOCATION),
        file_size: get_u64(bytes, FCB_OFFSET + crate::measured::FCB_FILESIZE),
        valid_data_length: get_u64(bytes, FCB_OFFSET + crate::measured::FCB_VDL),
    }
}

/// Sets the three sizes, keeping `valid_data_length` at or below `file_size` (the invariant both the
/// memory manager and the cache manager assume).
pub fn set_sizes(bytes: &mut [u8], sizes: Sizes) {
    let file_size = sizes.file_size;
    let valid = sizes.valid_data_length.min(file_size);
    put_u64(bytes, FCB_OFFSET + crate::measured::FCB_ALLOCATION, sizes.allocation);
    put_u64(bytes, FCB_OFFSET + crate::measured::FCB_FILESIZE, file_size);
    put_u64(bytes, FCB_OFFSET + crate::measured::FCB_VDL, valid);
}

/// What identifies the file a block describes: its size, its last write time and its allocation.
///
/// Three independently moving values, so a reused inode number matches only if the new file happens to
/// have exactly the same size, timestamp and allocation as the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fingerprint {
    /// The file's end of file, in bytes.
    pub size: u64,
    /// `LastWriteTime`, the NT timestamp in 100-ns units.
    pub last_write: u64,
    /// The allocation, in bytes.
    pub allocation: u64,
}

/// Stores a fingerprint in a block.
pub fn set_fingerprint(bytes: &mut [u8], fingerprint: Fingerprint) {
    put_u64(bytes, FINGERPRINT_OFFSET, fingerprint.size);
    put_u64(bytes, FINGERPRINT_OFFSET + 8, fingerprint.last_write);
    put_u64(bytes, FINGERPRINT_OFFSET + 16, fingerprint.allocation);
}

/// Reads the fingerprint a block carries.
#[must_use]
pub fn fingerprint(bytes: &[u8]) -> Fingerprint {
    Fingerprint {
        size: get_u64(bytes, FINGERPRINT_OFFSET),
        last_write: get_u64(bytes, FINGERPRINT_OFFSET + 8),
        allocation: get_u64(bytes, FINGERPRINT_OFFSET + 16),
    }
}

/// The inode number a block was made for.
#[must_use]
pub fn ino(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[INO_OFFSET..INO_OFFSET + 4].try_into().expect("four bytes"))
}

/// One inode block per inode, plus how many file objects name that inode.
#[derive(Debug, Default)]
pub struct InodeTable {
    blocks: BTreeMap<u32, usize>,
    objects: BTreeMap<u32, u32>,
}

impl InodeTable {
    /// A table with no blocks.
    #[must_use]
    pub const fn new() -> Self {
        Self { blocks: BTreeMap::new(), objects: BTreeMap::new() }
    }

    /// Records one more file object on `ino`, at create.
    pub fn object_opened(&mut self, ino: u32) {
        *self.objects.entry(ino).or_insert(0) += 1;
    }

    /// Records one fewer file object on `ino`, at close; reports whether that was the **last** one.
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

    /// Every inode number that has a block, in order.  The shutdown flush walks this.
    pub fn inos(&self) -> impl Iterator<Item = u32> + '_ {
        self.blocks.keys().copied()
    }

    /// The block for `ino`, if its first create has allocated one.
    #[must_use]
    pub fn pointer(&self, ino: u32) -> Option<usize> {
        self.blocks.get(&ino).copied()
    }

    /// Records `pointer` as `ino`'s block, returning the block it replaced.
    pub fn record(&mut self, ino: u32, pointer: usize) -> Option<usize> {
        self.blocks.insert(ino, pointer)
    }

    /// Frees `ino`'s block, once [`Self::object_closed`] has said the last file object is gone.
    ///
    /// **A file object still naming the inode refuses the free**: the memory manager writes section
    /// pointers into the block while a mapping exists, and it cannot happen after the last close --
    /// but the refusal is in the type so a call site cannot get the order wrong.
    pub fn free<F>(&mut self, ino: u32, free: F) -> bool
    where
        F: FnOnce(usize),
    {
        if self.objects(ino) != 0 {
            return false;
        }
        match self.blocks.remove(&ino) {
            Some(pointer) => {
                free(pointer);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The block's layout is the measured one: each field lands where the kernel expects it, and no
    /// two fields overlap.
    #[test]
    fn the_block_layout_is_the_measured_one() {
        assert_eq!(SECTION_SIZE, 3 * core::mem::size_of::<usize>());
        assert_eq!(FCB_OFFSET, SECTION_SIZE);
        assert!(RESOURCE_OFFSET >= FCB_OFFSET + crate::measured::FCB_SIZE);
        assert_eq!(RESOURCE_OFFSET % 8, 0, "ExInitializeResourceLite requires 8-byte alignment");
        assert!(PAGING_RESOURCE_OFFSET >= RESOURCE_OFFSET + crate::measured::ERESOURCE_SIZE);
        assert_eq!(PAGING_RESOURCE_OFFSET % 8, 0, "the paging resource is a resource too");
        assert!(CALLBACKS_OFFSET >= PAGING_RESOURCE_OFFSET + crate::measured::ERESOURCE_SIZE);
        assert_eq!(CALLBACKS_OFFSET % 8, 0, "the callback table is handed to the kernel by address");
        assert!(INO_OFFSET >= CALLBACKS_OFFSET + crate::measured::CC_CALLBACKS_SIZE);

        assert!(BLOCK_SIZE >= INO_OFFSET + 4);
        // The FCB fields the memory manager reads are inside the header, in increasing order.
        let fcb = crate::measured::FCB_SIZE;
        for field in [
            crate::measured::FCB_NODETYPE,
            crate::measured::FCB_RESOURCE,
            crate::measured::FCB_ALLOCATION,
            crate::measured::FCB_FILESIZE,
            crate::measured::FCB_VDL,
        ] {
            assert!(field < fcb, "an FCB field at {field} is outside the {fcb}-byte header");
        }
        assert!(crate::measured::FCB_ALLOCATION < crate::measured::FCB_FILESIZE);
        assert!(crate::measured::FCB_FILESIZE < crate::measured::FCB_VDL);
    }

    /// **The FCB writes must not touch the section pointers.**  Applying the header's own field offsets
    /// to the block base put the node type and the sizes into `DataSectionObject`, and the guest
    /// bugchecked in `ExDeleteResourceLite` on the corrupted block.
    #[test]
    fn fcb_writes_leave_the_section_pointers_alone() {
        let mut bytes = [0u8; BLOCK_SIZE];
        init_block(&mut bytes, 0x2000, 9);
        set_sizes(&mut bytes, Sizes { allocation: 1, file_size: 2, valid_data_length: 2 });
        for word in 0..(SECTION_SIZE / core::mem::size_of::<usize>()) {
            let at = word * core::mem::size_of::<usize>();
            let raw = usize::from_le_bytes(
                bytes[at..at + core::mem::size_of::<usize>()].try_into().expect("a pointer-sized slice"),
            );
            assert_eq!(raw, 0, "section pointer {word} must still be null");
        }
        // And the FCB fields really landed at FCB_OFFSET-relative positions.
        let node = u16::from_le_bytes(
            bytes[FCB_OFFSET..FCB_OFFSET + 2].try_into().expect("two bytes"),
        );
        assert_eq!(node, NODE_TYPE);
    }

    /// A block carries the inode, the resource pointer and the sizes it was given.
    #[test]
    fn a_block_round_trips_its_fields() {
        let mut bytes = [0u8; BLOCK_SIZE];
        init_block(&mut bytes, 0x1000, 42);
        assert_eq!(ino(&bytes), 42);
        assert_eq!(sizes(&bytes), Sizes::default());
        let resource_at = FCB_OFFSET + crate::measured::FCB_RESOURCE;
        let resource = usize::from_le_bytes(
            bytes[resource_at..resource_at + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        assert_eq!(resource, 0x1000 + RESOURCE_OFFSET, "the header points at the block's own ERESOURCE");
        let paging_at = FCB_OFFSET + crate::measured::FCB_PAGING_RESOURCE;
        let paging = usize::from_le_bytes(
            bytes[paging_at..paging_at + core::mem::size_of::<usize>()]
                .try_into()
                .expect("a pointer-sized slice"),
        );
        assert_eq!(paging, 0x1000 + PAGING_RESOURCE_OFFSET, "and at its own paging resource");

        set_sizes(
            &mut bytes,
            Sizes { allocation: 8192, file_size: 5000, valid_data_length: 5000 },
        );
        assert_eq!(sizes(&bytes), Sizes { allocation: 8192, file_size: 5000, valid_data_length: 5000 });
        // The inode is not disturbed by a size update.
        assert_eq!(ino(&bytes), 42);
    }

    /// `valid_data_length` can never exceed the file size -- a hole past EOF would let the memory
    /// manager read bytes the file does not have.
    #[test]
    fn valid_data_length_is_clamped_to_the_file_size() {
        let mut bytes = [0u8; BLOCK_SIZE];
        set_sizes(&mut bytes, Sizes { allocation: 0, file_size: 100, valid_data_length: 4096 });
        assert_eq!(sizes(&bytes).valid_data_length, 100);
    }

    /// A fingerprint round trips, and the three values are independent.
    #[test]
    fn a_fingerprint_round_trips() {
        let mut bytes = [0u8; BLOCK_SIZE];
        set_fingerprint(
            &mut bytes,
            Fingerprint { size: 400, last_write: 0x1234_5678_9abc_def0, allocation: 4096 },
        );
        assert_eq!(
            fingerprint(&bytes),
            Fingerprint { size: 400, last_write: 0x1234_5678_9abc_def0, allocation: 4096 }
        );
        assert!(FINGERPRINT_OFFSET + 24 <= BLOCK_SIZE);
    }

    /// One block per inode, kept until the last file object closes.
    #[test]
    fn one_block_per_inode_is_shared_until_the_last_object() {
        let mut table = InodeTable::new();
        table.object_opened(3);
        table.record(3, 0x1000);
        table.object_opened(3);
        assert_eq!(table.pointer(3), Some(0x1000), "a second file object reuses the block");
        assert!(!table.object_closed(3));
        assert!(!table.free(3, |_| panic!("must not free while a file object is alive")));
        assert!(table.object_closed(3));
        assert!(table.free(3, |pointer| assert_eq!(pointer, 0x1000)));
        assert_eq!(table.pointer(3), None);
    }

    /// The enumeration the shutdown flush uses sees every recorded inode, once.
    #[test]
    fn the_inode_numbers_enumerate_once_each() {
        let mut table = InodeTable::new();
        table.record(9, 0x9000);
        table.record(4, 0x4000);
        table.record(9, 0x9001);
        let mut seen: alloc::vec::Vec<u32> = table.inos().collect();
        seen.sort_unstable();
        assert_eq!(seen, alloc::vec![4, 9]);
    }

    /// Recording twice returns the old block so the caller can free it.
    #[test]
    fn recording_twice_returns_the_block_it_replaced() {
        let mut table = InodeTable::new();
        table.record(7, 0x10);
        assert_eq!(table.record(7, 0x20), Some(0x10));
        assert_eq!(table.pointer(7), Some(0x20));
    }
}
