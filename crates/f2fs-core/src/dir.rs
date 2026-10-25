// SPDX-License-Identifier: GPL-2.0-only
//! Directories: dentry blocks, inline dentry blocks and lookup.
//!
//! # Layout of a dentry block
//!
//! ```text
//! [   0 ..  27)  dentry_bitmap   one bit per slot (214 slots -> 27 bytes)
//! [  27 ..  30)  reserved
//! [  30 ..2384)  dentry[214]     hash_code, ino, name_len, file_type  (11 B each)
//! [2384 ..4096)  filename[214][8] name bytes, padded to 8-byte slots
//! ```
//!
//! A name occupies `ceil(len / 8)` consecutive slots, so a lookup cannot simply
//! walk slot by slot: it walks *set* bits, and advances by the slot count of the
//! entry it just examined.  [`DentryView::find`] is a direct port of
//! `f2fs_find_target_dentry()`, including the detail that a set bit with a
//! zero-length name advances by **one** slot rather than by `GET_DENTRY_SLOTS`.
//!
//! # Inline directories
//!
//! Small directories keep their dentries inside the inode, starting at
//! `inline_data_addr` (byte 364 of the node body).  The geometry differs — slot
//! count, bitmap size and the reserved gap are all functions of the inode's
//! extra-attribute and inline-xattr sizes — so [`DentryView::inline`] takes the resolved
//! them with the reference macros rather than assuming the block layout.
//!
//! # Large directories
//!
//! Beyond one dentry block, F2FS uses a hashed multi-level scheme: the hash
//! picks a bucket, the bucket spans `bucket_blocks(level)` consecutive dentry
//! blocks, and the block indices come from `dir_block_index()`.  `i_current_depth`
//! bounds the levels searched.

use crate::error::{Error, FsError, Result};
use crate::layout::{BLK_SIZE, DENTRY_OFF, F2FS_NAME_LEN, F2fsDirEntry, FILENAME_OFF, InodeLayout, MAX_DIR_BUCKETS, MAX_DIR_HASH_DEPTH, NR_DENTRY_IN_BLOCK, dentry_slots};

/// `F2FS_FT_*`, the file type stored in a directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileType {
    /// Unknown or unused.
    Unknown,
    /// Regular file.
    RegFile,
    /// Directory.
    Dir,
    /// Character device.
    ChrDev,
    /// Block device.
    BlkDev,
    /// FIFO.
    Fifo,
    /// Socket.
    Sock,
    /// Symbolic link.
    Symlink,
}

impl FileType {
    /// Decodes the stored byte.
    #[must_use]
    pub const fn from_raw(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Unknown,
            1 => Self::RegFile,
            2 => Self::Dir,
            3 => Self::ChrDev,
            4 => Self::BlkDev,
            5 => Self::Fifo,
            6 => Self::Sock,
            7 => Self::Symlink,
            _ => return None,
        })
    }
}

/// A view over either a full dentry block or an inode's inline dentry area.
#[derive(Debug, Clone, Copy)]
pub struct DentryView<'a> {
    /// The bytes containing the dentries (a whole block, or the inline area).
    pub data: &'a [u8],
    /// Slot count: 214 for a block, `NR_INLINE_DENTRY(inode)` inline.
    pub max: usize,
    /// Offset of the bitmap inside `data`.
    pub bitmap_off: usize,
    /// Offset of `dentry[0]` inside `data`.
    pub dentry_off: usize,
    /// Offset of `filename[0]` inside `data`.
    pub filename_off: usize,
}

impl<'a> DentryView<'a> {
    /// A view over a regular 4096-byte dentry block.
    #[must_use]
    pub fn block(data: &'a [u8]) -> Self {
        Self {
            data,
            max: NR_DENTRY_IN_BLOCK,
            bitmap_off: 0,
            dentry_off: DENTRY_OFF,
            filename_off: FILENAME_OFF,
        }
    }

    /// A view over an inode's inline dentry area.
    ///
    /// `area` must be the inline data region, i.e. starting at
    /// [`crate::layout::F2fsInode::inline_data_offset`] of the node body.
    #[must_use]
    pub fn inline(layout: &InodeLayout, area: &'a [u8]) -> Self {
        // **Geometry from the resolved layout, never from the raw inode.**  `i_inline_xattr_size` is
        // only meaningful when the volume has `FLEXIBLE_INLINE_XATTR`; without it the kernel assumes
        // `DEFAULT_INLINE_XATTR_ADDRS` and those two bytes of `i_addr[0]` are a data pointer.  Reading
        // the raw field gives 192 slots instead of 182 on every kernel-created inline directory with
        // inline xattrs, which shifts the dentry and filename areas and makes the directory unreadable.
        let bitmap = layout.inline_dentry_bitmap_size();
        let reserved = layout.inline_reserved_size();
        let max = layout.nr_inline_dentry();
        let dentry_off = bitmap + reserved;
        Self {
            data: area,
            max,
            bitmap_off: 0,
            dentry_off,
            filename_off: dentry_off + max * F2fsDirEntry::SIZE,
        }
    }

    /// The validity bitmap.
    #[must_use]
    pub fn bitmap(&self) -> &[u8] {
        let end = (self.bitmap_off + self.max.div_ceil(8)).min(self.data.len());
        &self.data[self.bitmap_off..end]
    }

    /// Whether slot `i` holds a live entry.
    ///
    /// Bit indices are slot indices: in both the block and the inline layout the
    /// bitmap sits at the start of the area, and `bitmap_off` is carried only so
    /// the address arithmetic is explicit rather than assumed.
    #[must_use]
    pub fn is_used(&self, i: usize) -> bool {
        crate::bit::test_bit_le(i - self.bitmap_off, self.bitmap())
    }

    /// The directory entry in slot `i`.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the slot is out of range or the slice is short.
    pub fn entry(&self, i: usize) -> Result<F2fsDirEntry> {
        if i >= self.max {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        let off = self.dentry_off + i * F2fsDirEntry::SIZE;
        let end = off + F2fsDirEntry::SIZE;
        if end > self.data.len() {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        Ok(F2fsDirEntry::read(&self.data[off..end]))
    }

    /// The raw name bytes of the entry in slot `i`.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the name would run past the end of the view.
    pub fn name(&self, i: usize, name_len: usize) -> Result<&'a [u8]> {
        if name_len == 0 || name_len > F2FS_NAME_LEN {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        let off = self.filename_off + i * crate::layout::F2FS_SLOT_LEN;
        let end = off + name_len;
        if end > self.data.len() {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        Ok(&self.data[off..end])
    }

    /// `f2fs_find_target_dentry()`.
    ///
    /// Returns the slot of the match, if any, plus the largest run of free slots
    /// seen (which the write path needs to place a new entry).  `use_hash`
    /// false forces a byte-exact scan over every slot, which is what the
    /// casefold fallback uses.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedDirent`] for an entry whose
    /// slot range escapes the block.
    pub fn find(&self, hash: u32, name: &[u8], use_hash: bool) -> Result<(Option<usize>, usize)> {
        let mut bit_pos = 0usize;
        let mut max_len = 0usize;
        let mut best_room = 0usize;

        while bit_pos < self.max {
            if !crate::bit::test_bit_le(bit_pos, self.bitmap()) {
                bit_pos += 1;
                max_len += 1;
                continue;
            }
            let de = self.entry(bit_pos)?;
            let name_len = usize::from(de.name_len);
            if name_len == 0 {
                // A set bit with no name: advance by one slot, not by slots().
                bit_pos += 1;
                continue;
            }
            if name_len > F2FS_NAME_LEN || bit_pos + dentry_slots(name_len) > self.max {
                return Err(Error::Corrupt(FsError::CorruptedDirent));
            }
            if !use_hash || de.hash_code == hash {
                let stored = self.name(bit_pos, name_len)?;
                if stored.len() == name.len() && stored == name {
                    return Ok((Some(bit_pos), best_room.max(max_len)));
                }
            }
            best_room = best_room.max(max_len);
            max_len = 0;
            bit_pos += dentry_slots(name_len);
        }
        Ok((None, best_room.max(max_len)))
    }

    /// Calls `f` for every live entry with a non-empty name.
    ///
    /// # Errors
    /// Propagates [`Error::Corrupt`] from a malformed entry.
    pub fn for_each(&self, mut f: impl FnMut(usize, F2fsDirEntry, &'a [u8]) -> Result<()>) -> Result<()> {
        let mut bit_pos = 0usize;
        while bit_pos < self.max {
            if !crate::bit::test_bit_le(bit_pos, self.bitmap()) {
                bit_pos += 1;
                continue;
            }
            let de = self.entry(bit_pos)?;
            let name_len = usize::from(de.name_len);
            if name_len == 0 {
                bit_pos += 1;
                continue;
            }
            if name_len > F2FS_NAME_LEN || bit_pos + dentry_slots(name_len) > self.max {
                return Err(Error::Corrupt(FsError::CorruptedDirent));
            }
            f(bit_pos, de, self.name(bit_pos, name_len)?)?;
            bit_pos += dentry_slots(name_len);
        }
        Ok(())
    }
}

/// `dir_blocks()`: dentry blocks a directory occupies.
#[must_use]
pub const fn dir_blocks(i_size: u64) -> u64 {
    (i_size + BLK_SIZE as u64 - 1) >> 12
}

/// `dir_buckets()`.
#[must_use]
pub const fn dir_buckets(level: u32, dir_level: i32) -> u32 {
    let l = level as i32 + dir_level;
    if l < (MAX_DIR_HASH_DEPTH / 2) as i32 {
        1u32 << l
    } else {
        MAX_DIR_BUCKETS
    }
}

/// `bucket_blocks()`.
#[must_use]
pub const fn bucket_blocks(level: u32) -> u32 {
    if level < MAX_DIR_HASH_DEPTH / 2 {
        2
    } else {
        4
    }
}

/// `dir_block_index()`: the first dentry block of `idx`'s bucket at `level`.
#[must_use]
pub const fn dir_block_index(level: u32, dir_level: i32, idx: u32) -> u64 {
    let mut bidx = 0u64;
    let mut i = 0u32;
    while i < level {
        bidx += (dir_buckets(i, dir_level) * bucket_blocks(i)) as u64;
        i += 1;
    }
    bidx + idx as u64 * bucket_blocks(level) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::tea_hash_name;

    /// Builds a dentry block from `(name, ino, file_type)` triples.
    fn make_block(entries: &[(&[u8], u32, FileType)]) -> alloc::vec::Vec<u8> {
        let mut b = alloc::vec![0u8; BLK_SIZE];
        let mut slot = 0usize;
        for (name, ino, ft) in entries {
            let de = F2fsDirEntry {
                hash_code: tea_hash_name(name),
                ino: *ino,
                name_len: name.len() as u16,
                file_type: *ft as u8,
            };
            de.write(&mut b[DENTRY_OFF + slot * F2fsDirEntry::SIZE..]);
            let noff = FILENAME_OFF + slot * crate::layout::F2FS_SLOT_LEN;
            b[noff..noff + name.len()].copy_from_slice(name);
            crate::bit::set_bit_le(slot, &mut b[..]);
            slot += dentry_slots(name.len());
        }
        b
    }

    #[test]
    fn block_view_geometry_is_the_specified_one() {
        let b = alloc::vec![0u8; BLK_SIZE];
        let v = DentryView::block(&b);
        assert_eq!(v.max, 214);
        assert_eq!(v.dentry_off, 30);
        assert_eq!(v.filename_off, 2384);
        assert_eq!(v.bitmap().len(), 27);
    }

    #[test]
    fn finds_entries_and_reports_free_room() {
        let b = make_block(&[
            (b".", 3, FileType::Dir),
            (b"..", 3, FileType::Dir),
            (b"hello.txt", 4, FileType::RegFile),
            (b"link.txt", 5, FileType::Symlink),
        ]);
        let v = DentryView::block(&b);
        let (slot, _) = v.find(tea_hash_name(b"hello.txt"), b"hello.txt", true).unwrap();
        assert_eq!(slot, Some(2));
        let (slot, _) = v.find(tea_hash_name(b"link.txt"), b"link.txt", true).unwrap();
        assert_eq!(slot, Some(4));
        assert_eq!(v.entry(4).unwrap().file_type, FileType::Symlink as u8);
        assert_eq!(v.name(4, 8).unwrap(), b"link.txt");

        // A miss reports the largest free run (slots 3 and 5 are free).
        let (slot, room) = v.find(tea_hash_name(b"nope"), b"nope", true).unwrap();
        assert_eq!(slot, None);
        assert!(room >= 1);
    }

    /// The hash gate: a matching name with a *wrong* stored hash must not be
    /// reported when `use_hash` is on, but must be found when it is off.
    #[test]
    fn hash_gate_and_linear_fallback() {
        let mut b = make_block(&[(b"target", 9, FileType::RegFile)]);
        // Corrupt the stored hash.
        b[DENTRY_OFF..DENTRY_OFF + 4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let v = DentryView::block(&b);
        assert_eq!(v.find(tea_hash_name(b"target"), b"target", true).unwrap().0, None);
        assert_eq!(v.find(tea_hash_name(b"target"), b"target", false).unwrap().0, Some(0));
    }

    #[test]
    fn multi_slot_names_advance_correctly() {
        let b = make_block(&[
            (b"a", 1, FileType::RegFile),
            (b"0123456789abcde", 2, FileType::RegFile), // 15 bytes -> 2 slots
            (b"z", 3, FileType::RegFile),
        ]);
        let v = DentryView::block(&b);
        // a@0, 15-byte name@1 (slots 1,2), z@3
        assert_eq!(v.find(tea_hash_name(b"a"), b"a", true).unwrap().0, Some(0));
        assert_eq!(
            v.find(tea_hash_name(b"0123456789abcde"), b"0123456789abcde", true).unwrap().0,
            Some(1)
        );
        assert_eq!(v.find(tea_hash_name(b"z"), b"z", true).unwrap().0, Some(3));
        let mut names = alloc::vec::Vec::new();
        v.for_each(|_, _, n| {
            names.push(alloc::vec::Vec::from(n));
            Ok(())
        })
        .unwrap();
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn malformed_entry_ranges_are_corruption() {
        // Claim a 255-byte name in the last slot: it cannot fit.
        let mut b = alloc::vec![0u8; BLK_SIZE];
        let de = F2fsDirEntry { hash_code: 1, ino: 1, name_len: 255, file_type: 1 };
        de.write(&mut b[DENTRY_OFF + 213 * F2fsDirEntry::SIZE..]);
        crate::bit::set_bit_le(213, &mut b[..]);
        let v = DentryView::block(&b);
        assert!(matches!(v.find(1, b"x", true), Err(Error::Corrupt(FsError::CorruptedDirent))));
    }

    /// **The kernel's rule, not the raw field.**  Without `FLEXIBLE_INLINE_XATTR` the kernel ignores
    /// `i_inline_xattr_size` and assumes 50, so the geometry must not move when that field does.  The
    /// previous version of this test set the field to 50 -- the one value at which the raw read and the
    /// kernel rule agree -- which is why it passed while real volumes failed.
    #[test]
    fn inline_view_follows_the_kernel_rule_not_the_raw_field() {
        use crate::layout::{F2fsInode, InodeLayout, INLINE_XATTR, NODE_BODY_SIZE};
        let mut raw = [0u8; NODE_BODY_SIZE];
        let mut ino = F2fsInode::read(&raw);
        ino.i_inline = INLINE_XATTR;
        ino.write(&mut raw);

        for field in [0u32, 50, 999] {
            let mut ino = F2fsInode::read(&raw);
            ino.i_addr[0] = field << 16;
            ino.write(&mut raw);
            let ino = F2fsInode::read(&raw);
            // No `FLEXIBLE_INLINE_XATTR` in this feature word: 50 applies whatever the field says.
            let layout = InodeLayout::new(&ino, 0).expect("layout");
            assert_eq!(layout.inline_xattr_addrs, 50, "field {field} must be ignored");
            let area = alloc::vec![0u8; layout.max_inline_data()];
            let v = DentryView::inline(&layout, &area);
            assert_eq!(v.max, 182, "182 slots, not 192, for field {field}");
            assert_eq!(v.dentry_off, 23 + 7);
            assert_eq!(v.filename_off, 30 + 182 * 11);
            assert_eq!(v.bitmap().len(), 23);
            ino.write(&mut raw);
        }
    }

    #[test]
    fn directory_geometry_helpers() {
        assert_eq!(dir_blocks(0), 0);
        assert_eq!(dir_blocks(1), 1);
        assert_eq!(dir_blocks(4096), 1);
        assert_eq!(dir_blocks(4097), 2);

        // Level 0 with dir_level 0: one bucket of two blocks.
        assert_eq!(dir_buckets(0, 0), 1);
        assert_eq!(bucket_blocks(0), 2);
        assert_eq!(dir_block_index(0, 0, 0), 0);
        assert_eq!(dir_block_index(0, 0, 1), 2);

        // Level 1: level 0 contributes 1*2 blocks, then buckets of 2.
        assert_eq!(dir_buckets(1, 0), 2);
        assert_eq!(dir_block_index(1, 0, 0), 2);
        assert_eq!(dir_block_index(1, 0, 1), 4);

        // Level 2: 2 + 2*2 = 6 preceding blocks.
        assert_eq!(dir_block_index(2, 0, 0), 6);
        assert_eq!(dir_block_index(2, 0, 3), 12);

        // Depth cap: buckets stop growing at MAX_DIR_BUCKETS and blocks widen.
        assert_eq!(dir_buckets(31, 0), MAX_DIR_BUCKETS);
        assert_eq!(bucket_blocks(31), 4);
        assert_eq!(dir_buckets(20, 20), MAX_DIR_BUCKETS);
    }

    #[test]
    fn file_types_decode() {
        assert_eq!(FileType::from_raw(1), Some(FileType::RegFile));
        assert_eq!(FileType::from_raw(2), Some(FileType::Dir));
        assert_eq!(FileType::from_raw(7), Some(FileType::Symlink));
        assert_eq!(FileType::from_raw(8), None);
    }
}
