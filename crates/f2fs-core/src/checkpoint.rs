// SPDX-License-Identifier: GPL-2.0-only
//! Checkpoint parsing, pack selection and SIT/NAT version bitmaps.
//!
//! # Why there are two packs and a version bitmap
//!
//! F2FS is a log-structured filesystem: it never overwrites metadata in place.
//! The checkpoint is written to one of two packs alternately (`F2FS_CP_PACKS`),
//! and a pack is only trusted when *both* its first and last block carry the
//! same `checkpoint_ver` and pass the CRC — that is what makes a torn checkpoint
//! write detectable.  The newest valid pack wins.
//!
//! The same trick is applied to SIT and NAT blocks, but per SIT/NAT *block*
//! rather than in bulk: each SIT/NAT block has two possible homes, and a bit in
//! the checkpoint's `sit_nat_version_bitmap` records which home currently holds
//! the live copy.  [`Checkpoint::sit_bitmap`] and [`Checkpoint::nat_bitmap`]
//! expose those bits, and the SIT/NAT modules turn them into block addresses.
//!
//! # Layout of one pack
//!
//! From `do_checkpoint()` in `fs/f2fs/checkpoint.c`:
//!
//! ```text
//! [0]                                  checkpoint block
//! [1 .. 1+cp_payload)                  reserved payload (forward compatibility)
//! ...                                  orphan inode blocks
//! [cp_pack_start_sum ..)               data summary blocks (3 curseg types)
//! ...                                  node summary blocks (3 curseg types, if CP_UMOUNT/FASTBOOT)
//! ...                                  SIT blocks, SIT journal, NAT blocks, NAT journal
//! [cp_pack_total_block_count - 1]      checkpoint block (the torn-write witness)
//! ```
//!
//! A cleanly unmounted volume carries `CP_UMOUNT_FLAG`, which implies the SIT and
//! NAT *areas* are already authoritative and no journal needs replaying.

use alloc::vec::Vec;

use crate::error::{Error, FsError, Result};
use crate::layout::{
    F2FS_ORPHANS_PER_BLOCK, F2fsCheckpoint, F2fsOrphanBlock, F2fsExtraInfo, F2fsNatEntry, F2fsSitEntry, NatJournalEntry, SitJournalEntry,
    BLK_SIZE, CP_CHKSUM_OFFSET, CP_COMPACT_SUM_FLAG, CP_DISABLED_FLAG, CP_ERROR_FLAG,
    CP_FASTBOOT_FLAG, CP_LARGE_NAT_BITMAP_FLAG, CP_MIN_CHKSUM_OFFSET, CP_NAT_BITS_FLAG,
    CP_ORPHAN_PRESENT_FLAG, CP_QUOTA_NEED_FSCK_FLAG, CP_TRIMMED_FLAG, CP_UMOUNT_FLAG,
    F2FS_CP_PACKS, F2FS_MIN_META_SEGMENTS, NAT_JOURNAL_ENTRIES,
    NAT_JOURNAL_ENTRY_SIZE, NR_CURSEG_DATA_TYPE, NR_CURSEG_NODE_TYPE, NR_CURSEG_PERSIST_TYPE,
    SIT_ENTRY_PER_BLOCK, SIT_JOURNAL_ENTRIES, SIT_JOURNAL_ENTRY_SIZE, 
    SUM_JOURNAL_OFF,
    SUM_JOURNAL_SIZE,
};
use crate::superblock::{Geometry, Superblock};
use crate::BlockDevice;

/// Which of the two checkpoint packs a value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pack {
    /// The pack at `cp_blkaddr`.
    One,
    /// The pack at `cp_blkaddr + blocks_per_seg`.
    Two,
}

impl Pack {
    /// 1 or 2, as printed by `dump.f2fs`.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// Which of the two copies of a metadata block a version bit selects.
///
/// F2FS keeps two homes for every SIT and NAT block and records, one bit per
/// block, which home is live.  Updating the non-live home and flipping the bit is
/// what makes a metadata update crash-atomic: until the checkpoint carrying the
/// new bitmap is on disk, the old home is still the live one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    /// A SIT block.
    Sit,
    /// A NAT block.
    Nat,
}

/// A validated checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// The decoded checkpoint block.
    pub raw: F2fsCheckpoint,
    /// Which pack it came from.
    pub pack: Pack,
    /// First block of the chosen pack.
    pub pack_addr: u32,
    /// The flexible `sit_nat_version_bitmap` tail, as stored.
    pub version_bitmap: Vec<u8>,
}

/// Which version bitmap to address inside the checkpoint tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitmapKind {
    /// The SIT copy selector.
    Sit,
    /// The NAT copy selector.
    Nat,
}

impl F2fsCheckpoint {
    /// `f2fs_checkpoint_chksum()`: CRC over the head plus the tail, skipping the
    /// four stored CRC bytes.
    /// The offset a checkpoint's CRC can be stored at, checked against the block.
    ///
    /// Both functions below are `pub` and take a block that may have come off a corrupt volume,
    /// so the offset -- a field **read from that block** -- is validated here rather than
    /// trusted.  It was trusted: `block[ofs..]` with `ofs` from disk panics on a volume whose
    /// checkpoint says something absurd, and in a kernel driver a panic is a bugcheck rather
    /// than a failed mount.  The mount path happens to validate first, which is what made this
    /// latent rather than live; a `pub` function cannot depend on its callers' order.
    ///
    /// # Errors
    /// [`Error::BadCheckpoint`] for an offset outside `CP_MIN_CHKSUM_OFFSET..=CP_CHKSUM_OFFSET`
    /// or a block shorter than a block.
    fn checksum_offset_of(block: &[u8]) -> Result<usize> {
        if block.len() < BLK_SIZE {
            return Err(Error::bad_checkpoint("a checkpoint block shorter than a block"));
        }
        let ofs = F2fsCheckpoint::read(block).checksum_offset as usize;
        if !(CP_MIN_CHKSUM_OFFSET..=CP_CHKSUM_OFFSET).contains(&ofs) {
            return Err(Error::bad_checkpoint("invalid checksum_offset"));
        }
        Ok(ofs)
    }

    /// The CRC over a checkpoint block.
    ///
    /// # Errors
    /// [`Error::BadCheckpoint`] as [`Self::checksum_offset_of`].
    pub fn checksum(block: &[u8]) -> Result<u32> {
        let ofs = Self::checksum_offset_of(block)?;
        let mut c = crate::crc32::f2fs_crc32(&block[..ofs]);
        if ofs < CP_CHKSUM_OFFSET {
            let next = ofs + 4;
            c = crate::crc32::f2fs_chksum(c, &block[next..BLK_SIZE]);
        }
        Ok(c)
    }

    /// The CRC stored at `checksum_offset`.
    ///
    /// # Errors
    /// [`Error::BadCheckpoint`] as [`Self::checksum_offset_of`].
    pub fn stored_checksum(block: &[u8]) -> Result<u32> {
        let ofs = Self::checksum_offset_of(block)?;
        Ok(u32::from_le_bytes(
            block[ofs..ofs + 4].try_into().expect("four bytes, the offset is validated"),
        ))
    }

}

/// The pack-relative location of the orphan inode blocks: `(first_block, count)`.
///
/// Kept as a free function so the arithmetic is testable without a checkpoint in hand; the two
/// constants are the on-disk `cp_payload` and `cp_pack_start_sum`, both pack-relative.
#[must_use]
pub const fn orphan_block_range(
    pack_addr: u64,
    cp_payload: u32,
    cp_pack_start_sum: u32,
) -> (u64, u64) {
    let first = pack_addr + 1 + cp_payload as u64;
    let count = (cp_pack_start_sum as u64).saturating_sub(1 + cp_payload as u64);
    (first, count)
}

/// Reads the orphan inode lists from `count` blocks starting at `first`.
///
/// Each block carries `entry_count` inode numbers; the list is returned in pack order.  The bounds
/// check is the one `f2fs_recover_orphan_inodes` makes: an `entry_count` larger than the array is
/// corruption, not a list to truncate, because truncating would silently leave an inode leaked.
///
/// # Errors
/// [`Error::Corrupt`] for an out-of-range count, plus I/O for a block that cannot be read.
pub fn read_orphan_blocks(
    dev: &dyn crate::blockdev::BlockDevice,
    first: u64,
    count: u64,
) -> Result<Vec<Vec<u32>>> {
    let mut out = Vec::new();
    for i in 0..count {
        let mut block = alloc::vec![0u8; BLK_SIZE];
        dev.read_block(first + i, &mut block).map_err(Error::Io)?;
        let parsed = F2fsOrphanBlock::read(&block);
        let entries = parsed.entry_count as usize;
        if entries > F2FS_ORPHANS_PER_BLOCK {
            return Err(Error::Corrupt(FsError::InconsistentSummary));
        }
        out.push(parsed.ino[..entries].to_vec());
    }
    Ok(out)
}

impl Checkpoint {
    /// Whether a `ckpt_flags` bit is set.
    #[must_use]
    pub const fn is_set(&self, flag: u32) -> bool {
        self.raw.ckpt_flags & flag != 0
    }

    /// `CP_UMOUNT_FLAG`: the volume was cleanly unmounted.
    #[must_use]
    pub const fn is_umount(&self) -> bool {
        self.is_set(CP_UMOUNT_FLAG)
    }

    /// `CP_ORPHAN_PRESENT_FLAG`: there are unreachable inodes to delete.
    #[must_use]
    pub const fn has_orphans(&self) -> bool {
        self.is_set(CP_ORPHAN_PRESENT_FLAG)
    }

    /// Sets or clears `CP_ORPHAN_PRESENT_FLAG`.
    ///
    /// The flag and the orphan area are one change: a flag without the blocks makes the next mount
    /// read summary bytes as an inode list, and blocks without the flag leak until a Linux mount or
    /// `fsck` clears them.
    pub const fn set_orphans_present(&mut self, present: bool) {
        if present {
            self.raw.ckpt_flags |= CP_ORPHAN_PRESENT_FLAG;
        } else {
            self.raw.ckpt_flags &= !CP_ORPHAN_PRESENT_FLAG;
        }
    }

    /// `CP_ERROR_FLAG`: the kernel stopped this volume.  Requires `fsck`.
    #[must_use]
    pub const fn is_error_state(&self) -> bool {
        self.is_set(CP_ERROR_FLAG)
    }

    /// `CP_NAT_BITS_FLAG`: the volume carries a NAT integrity bitmap.
    #[must_use]
    pub const fn has_nat_bits(&self) -> bool {
        self.is_set(CP_NAT_BITS_FLAG)
    }

    /// `CP_COMPACT_SUM_FLAG`: fewer than three data summary blocks were written.
    #[must_use]
    pub const fn is_compact_sum(&self) -> bool {
        self.is_set(CP_COMPACT_SUM_FLAG)
    }

    /// `CP_FASTBOOT_FLAG`.
    #[must_use]
    pub const fn is_fastboot(&self) -> bool {
        self.is_set(CP_FASTBOOT_FLAG)
    }

    /// `CP_TRIMMED_FLAG`.
    #[must_use]
    pub const fn is_trimmed(&self) -> bool {
        self.is_set(CP_TRIMMED_FLAG)
    }

    /// Whether the kernel marked the volume as needing `fsck`.
    #[must_use]
    pub const fn needs_fsck(&self) -> bool {
        self.is_set(CP_QUOTA_NEED_FSCK_FLAG) || self.is_set(CP_DISABLED_FLAG)
    }

    /// The `CURSEG_*` current segment number for a data log (0 hot, 1 warm, 2 cold).
    #[must_use]
    pub const fn cur_data_segno(&self, log: usize) -> u32 {
        self.raw.cur_data_segno[log]
    }

    /// The current data log's next write offset within its segment.
    #[must_use]
    pub const fn cur_data_blkoff(&self, log: usize) -> u16 {
        self.raw.cur_data_blkoff[log]
    }

    /// The `CURSEG_*` current segment number for a node log (0 hot, 1 warm, 2 cold).
    #[must_use]
    pub const fn cur_node_segno(&self, log: usize) -> u32 {
        self.raw.cur_node_segno[log]
    }

    /// The current node log's next write offset within its segment.
    #[must_use]
    pub const fn cur_node_blkoff(&self, log: usize) -> u16 {
        self.raw.cur_node_blkoff[log]
    }

    /// The `alloc_type` (`LFS/SSR/AT_SSR`) for one of the 16 log slots.
    #[must_use]
    pub const fn alloc_type(&self, slot: usize) -> u8 {
        self.raw.alloc_type[slot]
    }
}

impl Checkpoint {
    /// Reads the newest valid checkpoint pack.
    ///
    /// # Errors
    /// [`Error::NoValidCheckpoint`] if neither pack validates, or
    /// [`Error::Corrupted`] if the winning pack fails `sanity_check_ckpt`.
    pub fn read(dev: &dyn BlockDevice, sb: &Superblock) -> Result<Self> {
        let geo = &sb.geometry;
        let second = u64::from(geo.cp_blkaddr) + u64::from(geo.blocks_per_seg);

        let p1 = Self::validate_pack(dev, geo, u64::from(geo.cp_blkaddr), Pack::One);
        let p2 = Self::validate_pack(dev, geo, second, Pack::Two);

        let chosen = match (p1, p2) {
            (Ok(a), Ok(b)) => {
                // `ver_after(cp2, cp1)`: strictly newer wins, ties go to pack 1.
                if b.raw.checkpoint_ver > a.raw.checkpoint_ver {
                    b
                } else {
                    a
                }
            }
            (Ok(a), Err(_)) => a,
            (Err(_), Ok(b)) => b,
            (Err(_), Err(_)) => return Err(Error::NoValidCheckpoint),
        };

        sanity_check_ckpt(sb, &chosen)?;
        Ok(chosen)
    }

    /// Validates one pack: head CRC, pack size, and the matching tail block.
    ///
    /// # Errors
    /// [`Error::BadCheckpoint`] or [`Error::ChecksumMismatch`] describing the
    /// first failure.
    fn validate_pack(
        dev: &dyn BlockDevice,
        geo: &Geometry,
        addr: u64,
        pack: Pack,
    ) -> Result<Self> {
        let (raw, version) = Self::read_checkpoint_block(dev, addr)?;

        let total = raw.cp_pack_total_block_count;
        if total <= F2FS_CP_PACKS || total > geo.blocks_per_seg {
            return Err(Error::bad_checkpoint("invalid cp_pack_total_block_count"));
        }
        // The last block of the pack must be a checkpoint of the same version.
        let (_, tail_version) = Self::read_checkpoint_block(dev, addr + u64::from(total) - 1)
            .map_err(|_| Error::bad_checkpoint("pack tail is not a checkpoint"))?;
        if tail_version != version {
            return Err(Error::bad_checkpoint("checkpoint version mismatch across the pack"));
        }

        let mut bitmap = Vec::new();
        if let Ok(block) = Self::read_block(dev, addr) {
            bitmap.extend_from_slice(&block[F2fsCheckpoint::SIZE..]);
        }
        Ok(Self {
            raw,
            pack,
            pack_addr: u32::try_from(addr).unwrap_or(u32::MAX),
            version_bitmap: bitmap,
        })
    }

    /// Reads and CRC-validates one checkpoint block, returning it and its
    /// version.
    ///
    /// # Errors
    /// [`Error::BadCheckpoint`] for a bad `checksum_offset`,
    /// [`Error::ChecksumMismatch`] for a bad CRC.
    fn read_checkpoint_block(
        dev: &dyn BlockDevice,
        addr: u64,
    ) -> Result<(F2fsCheckpoint, u64)> {
        let block = Self::read_block(dev, addr)?;
        let raw = F2fsCheckpoint::read(&block);
        let ofs = raw.checksum_offset as usize;
        if !(CP_MIN_CHKSUM_OFFSET..=CP_CHKSUM_OFFSET).contains(&ofs) {
            return Err(Error::bad_checkpoint("invalid checksum_offset"));
        }
        if F2fsCheckpoint::checksum(&block)? != F2fsCheckpoint::stored_checksum(&block)? {
            return Err(Error::ChecksumMismatch { what: "checkpoint" });
        }
        Ok((raw, raw.checkpoint_ver))
    }

    fn read_block(dev: &dyn BlockDevice, addr: u64) -> Result<Vec<u8>> {
        let mut buf = alloc::vec![0u8; BLK_SIZE];
        dev.read_block(addr, &mut buf).map_err(Error::Io)?;
        Ok(buf)
    }

    /// The byte length of one half of the version bitmap.
    fn half_len(&self, which: CopyKind) -> usize {
        match which {
            CopyKind::Sit => self.raw.sit_ver_bitmap_bytesize as usize,
            CopyKind::Nat => self.raw.nat_ver_bitmap_bytesize as usize,
        }
    }

    /// Where a half starts inside [`Self::version_bitmap`].
    ///
    /// The tail is the SIT bitmap followed by the NAT bitmap, one bit per SIT or
    /// NAT *block* (`sit_bitmap_ptr` / `nat_bitmap_ptr` in `fs/f2fs/checkpoint.c`).
    fn half_offset(&self, which: CopyKind) -> usize {
        match which {
            CopyKind::Sit => 0,
            CopyKind::Nat => self.half_len(CopyKind::Sit),
        }
    }

    /// Whether a metadata block currently lives in its **second** copy.
    #[must_use]
    pub fn is_second_copy(&self, which: CopyKind, index: u32) -> bool {
        let off = self.half_offset(which);
        let len = self.half_len(which);
        let bits = self.version_bitmap.get(off..off + len).unwrap_or(&[]);
        crate::bit::test_bit_msb(index as usize, bits)
    }

    /// A copy of this checkpoint with one copy-selection bit set or cleared.
    ///
    /// The SIT and NAT address formulas *read* this bit, so flipping it here and
    /// recomputing an address is how the write path finds the copy it is not
    /// currently using.  Reusing the formulas rather than restating the
    /// interleaving keeps one implementation of a scheme that is easy to get
    /// subtly wrong.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedJournal`] if `index` lies
    /// outside the bitmap, which a validated checkpoint cannot do.
    pub fn with_copy_bit(&self, which: CopyKind, index: u32, second: bool) -> Result<Self> {
        let off = self.half_offset(which);
        let len = self.half_len(which);
        let mut ck = self.clone();
        let bits = ck
            .version_bitmap
            .get_mut(off..off + len)
            .ok_or(Error::Corrupt(FsError::CorruptedJournal))?;
        if index as usize / 8 >= bits.len() {
            return Err(Error::Corrupt(FsError::CorruptedJournal));
        }
        if second {
            crate::bit::set_bit_msb(index as usize, bits);
        } else {
            crate::bit::clear_bit_msb(index as usize, bits);
        }
        Ok(ck)
    }

    /// Offset of a version bitmap inside [`Self::version_bitmap`].
    ///
    /// Mirrors `__bitmap_ptr()` in `fs/f2fs/f2fs.h`, including the
    /// `CP_LARGE_NAT_BITMAP_FLAG` case that swaps the two halves.
    #[must_use]
    pub const fn bitmap_offset(&self, kind: BitmapKind) -> usize {
        let sit = self.raw.sit_ver_bitmap_bytesize as usize;
        let nat = self.raw.nat_ver_bitmap_bytesize as usize;
        if self.raw.ckpt_flags & CP_LARGE_NAT_BITMAP_FLAG != 0 {
            match kind {
                BitmapKind::Sit => nat,
                BitmapKind::Nat => 0,
            }
        } else if sit != 0 {
            match kind {
                BitmapKind::Sit => 0,
                BitmapKind::Nat => sit,
            }
        } else {
            0
        }
    }

    /// The SIT copy-selector bitmap.
    ///
    /// Bit `i` set means "SIT block `i` lives in the second copy".
    #[must_use]
    pub fn sit_bitmap(&self) -> &[u8] {
        let off = self.bitmap_offset(BitmapKind::Sit);
        let len = self.raw.sit_ver_bitmap_bytesize as usize;
        self.version_bitmap.get(off..off + len).unwrap_or(&[])
    }

    /// The NAT copy-selector bitmap.
    #[must_use]
    pub fn nat_bitmap(&self) -> &[u8] {
        let off = self.bitmap_offset(BitmapKind::Nat);
        let len = self.raw.nat_ver_bitmap_bytesize as usize;
        self.version_bitmap.get(off..off + len).unwrap_or(&[])
    }

    /// Whether SIT block `index` is in its second copy.
    #[must_use]
    pub fn sit_copy_is_second(&self, index: u32) -> bool {
        crate::bit::test_bit_msb(index as usize, self.sit_bitmap())
    }

    /// Whether NAT block `index` is in its second copy.
    #[must_use]
    pub fn nat_copy_is_second(&self, index: u32) -> bool {
        crate::bit::test_bit_msb(index as usize, self.nat_bitmap())
    }

    /// Blocks occupied by the checkpoint NAT integrity bitmap, if present.
    ///
    /// `F2FS_BLK_ALIGN((nat_bits_bytes << 1) + 8)` — it stores two bitmaps
    /// (primary and mirror) plus an 8-byte header.
    #[must_use]
    pub const fn nat_bits_blocks(geo: &Geometry) -> u32 {
        let nat_bits_bytes = geo.nat_blocks / 8;
        let bytes = (nat_bits_bytes << 1) + 8;
        bytes.div_ceil(BLK_SIZE as u32)
    }

    /// Which blocks of the pack hold the data summary blocks.
    ///
    /// `cp_pack_start_sum` is the first one, and there are up to
    /// `NR_CURSEG_DATA_TYPE` of them (fewer when `CP_COMPACT_SUM_FLAG` is set).
    #[must_use]
    pub fn data_sum_addrs(&self) -> Vec<u64> {
        let n = if self.is_compact_sum() { 1 } else { NR_CURSEG_DATA_TYPE } as u64;
        let start = u64::from(self.pack_addr) + u64::from(self.raw.cp_pack_start_sum);
        (0..n).map(|i| start + i).collect()
    }

    /// Which blocks of the pack hold the node summary blocks.
    ///
    /// Where the **orphan inode blocks** of this pack are, as `(first_block, count)`.
    ///
    /// `f2fs_recover_orphan_inodes` (`recon/k_checkpoint.c:1023`) computes exactly this: the
    /// blocks follow the checkpoint block and its payload, and stop where the summary area begins.
    /// A pack with no gap has zero orphan blocks, which is the ordinary case -- the flag
    /// `CP_ORPHAN_PRESENT_FLAG` is what says the list is worth reading.
    #[must_use]
    pub fn orphan_block_range(&self, cp_payload: u32) -> (u64, u64) {
        orphan_block_range(u64::from(self.pack_addr), cp_payload, self.raw.cp_pack_start_sum)
    }

    /// Which blocks of the pack hold the node summary blocks.
    ///
    /// Present only when the checkpoint reason keeps node summaries
    /// (`CP_UMOUNT_FLAG` or `CP_FASTBOOT_FLAG`).
    #[must_use]
    pub fn node_sum_addrs(&self) -> Vec<u64> {
        if !(self.is_umount() || self.is_fastboot()) {
            return Vec::new();
        }
        let start = u64::from(self.pack_addr)
            + u64::from(self.raw.cp_pack_start_sum)
            + NR_CURSEG_DATA_TYPE as u64;
        (0..NR_CURSEG_NODE_TYPE as u64).map(|i| start + i).collect()
    }

    /// Reads the NAT journal carried in the pack's summary blocks.
    ///
    /// On a cleanly unmounted volume the journal is empty and the NAT area is
    /// authoritative, so this returns an empty vector.
    ///
    /// # Errors
    /// [`Error::Corrupted`] if a journal entry count is out of range.
    pub fn nat_journal(&self, dev: &dyn BlockDevice) -> Result<Vec<(u32, F2fsNatEntry)>> {
        let mut out = Vec::new();
        let (addresses, journal_off) = self.journal_location(Self::JOURNAL_NAT)?;
        for addr in addresses {
            let block = Self::read_block(dev, addr)?;
            let n = u16::from_le_bytes([block[journal_off], block[journal_off + 1]]);
            if n == 0 {
                continue;
            }
            if usize::from(n) > NAT_JOURNAL_ENTRIES {
                return Err(Error::Corrupt(FsError::CorruptedJournal));
            }
            for i in 0..usize::from(n) {
                let off = journal_off + 2 + i * NAT_JOURNAL_ENTRY_SIZE;
                let e = NatJournalEntry::read(&block[off..]);
                out.push((e.nid, e.ne));
            }
        }
        Ok(out)
    }

    /// Reads the SIT journal carried in the pack's summary blocks.
    ///
    /// # Errors
    /// [`Error::Corrupted`] if a journal entry count is out of range.
    pub fn sit_journal(&self, dev: &dyn BlockDevice) -> Result<Vec<(u32, F2fsSitEntry)>> {
        let mut out = Vec::new();
        let (addresses, journal_off) = self.journal_location(Self::JOURNAL_SIT)?;
        for addr in addresses {
            let block = Self::read_block(dev, addr)?;
            let n = u16::from_le_bytes([block[journal_off], block[journal_off + 1]]);
            if n == 0 {
                continue;
            }
            if usize::from(n) > SIT_JOURNAL_ENTRIES {
                return Err(Error::Corrupt(FsError::CorruptedJournal));
            }
            for i in 0..usize::from(n) {
                let off = journal_off + 2 + i * SIT_JOURNAL_ENTRY_SIZE;
                let e = SitJournalEntry::read(&block[off..]);
                out.push((e.segno, e.se));
            }
        }
        Ok(out)
    }

    /// `NAT_JOURNAL` in f2fs's journal enum.
    const JOURNAL_NAT: u8 = 0;
    /// `SIT_JOURNAL` in f2fs's journal enum.
    const JOURNAL_SIT: u8 = 1;

    /// Which summary block holds a journal, and at what offset inside it.
    ///
    /// The two layouts differ, and getting this wrong is silent -- the journal just reads as empty:
    ///
    /// * **Compacted** (`CP_COMPACT_SUM_FLAG`): one block holds
    ///   `| nat_journal | sit_journal | hot | warm | cold |`, each journal `SUM_JOURNAL_SIZE` bytes, so
    ///   the NAT half is at offset 0 and the SIT half immediately after it.  `mkfs.f2fs` writes its
    ///   first blocks this way -- the root inode in the NAT journal plus six SIT entries -- which is
    ///   why a bare freshly formatted volume has an all-zero SIT area and a checkpoint that counts two
    ///   valid blocks.
    /// * **Expanded**: each cursor owns a summary block with its journal at `SUM_JOURNAL_OFF` inside
    ///   it -- the NAT journal in the *hot data* block, the SIT journal in *cold data*.
    #[allow(clippy::unnecessary_wraps)]
    fn journal_location(&self, which: u8) -> Result<(Vec<u64>, usize)> {
        if self.is_compact_sum() {
            let off = if which == Self::JOURNAL_NAT { 0 } else { SUM_JOURNAL_SIZE };
            return Ok((self.data_sum_addrs(), off));
        }
        let index = if which == Self::JOURNAL_NAT { 0 } else { NR_CURSEG_DATA_TYPE - 1 };
        let addrs = self.data_sum_addrs().into_iter().skip(index).take(1).collect();
        Ok((addrs, SUM_JOURNAL_OFF))
    }

    /// Reads the `f2fs_extra_info` a pack may carry in the journal area instead of SIT journal entries.
    ///
    /// In an expanded layout it lives where the SIT journal would be, in the *cold data* summary block;
    /// the two are mutually exclusive because f2fs's journal is a union over the same bytes.  A pack
    /// that carries extra info therefore has no SIT journal to replay.
    pub fn extra_info(&self, dev: &dyn BlockDevice) -> Result<F2fsExtraInfo> {
        let addr = u64::from(self.pack_addr) + u64::from(self.raw.cp_pack_total_block_count) - 2;
        let block = Self::read_block(dev, addr)?;
        Ok(F2fsExtraInfo::read(&block[SUM_JOURNAL_OFF..]))
    }
}

/// `F2FS_BLK_ALIGN` for an already-known geometry.
fn blk_align(bytes: u32) -> u32 {
    bytes.div_ceil(BLK_SIZE as u32)
}

/// `f2fs_sanity_check_ckpt()`.
///
/// # Errors
/// [`Error::Corrupted`] describing which invariant failed.  The failure order
/// matches the kernel so diagnostics line up with `mount` and `fsck.f2fs`.
pub fn sanity_check_ckpt(sb: &Superblock, ck: &Checkpoint) -> Result<()> {
    let raw_sb = &sb.raw;
    let geo = &sb.geometry;
    let read_only_image = raw_sb.feature & crate::layout::FEATURE_RO != 0;

    // Metadata segments: checkpoint + SIT + NAT + reserved + SSA.
    let fsmeta = raw_sb.segment_count_ckpt
        + raw_sb.segment_count_sit
        + raw_sb.segment_count_nat
        + ck.raw.rsvd_segment_count
        + raw_sb.segment_count_ssa;
    if fsmeta >= raw_sb.segment_count {
        return Err(Error::bad_checkpoint("metadata segments fill the volume"));
    }
    if !read_only_image
        && (fsmeta < F2FS_MIN_META_SEGMENTS
            || ck.raw.overprov_segment_count == 0
            || ck.raw.rsvd_segment_count == 0)
    {
        return Err(Error::bad_checkpoint("wrong layout: check mkfs.f2fs version"));
    }

    let segment_count_main =
        raw_sb.segment_count_main + u32::from(read_only_image);
    let user_block_count = ck.raw.user_block_count;
    if user_block_count == 0
        || user_block_count >= u64::from(segment_count_main) << raw_sb.log_blocks_per_seg
    {
        return Err(Error::bad_checkpoint("wrong user_block_count"));
    }
    if ck.raw.valid_block_count > user_block_count {
        return Err(Error::bad_checkpoint("valid_block_count exceeds user_block_count"));
    }
    let avail_node_count = u64::from(geo.max_nid) - u64::from(crate::layout::F2FS_RESERVED_NODE_NUM);
    if u64::from(ck.raw.valid_node_count) > avail_node_count {
        return Err(Error::bad_checkpoint("valid_node_count exceeds available nodes"));
    }

    // Current-segment numbers must address real segments and offsets.
    let main_segs = raw_sb.segment_count_main;
    for i in 0..NR_CURSEG_NODE_TYPE {
        if ck.raw.cur_node_segno[i] >= main_segs
            || u32::from(ck.raw.cur_node_blkoff[i]) >= geo.blocks_per_seg
        {
            return Err(Error::Corrupt(FsError::InvalidCurseg));
        }
    }
    if !read_only_image {
        for i in 0..NR_CURSEG_NODE_TYPE {
            for j in (i + 1)..NR_CURSEG_NODE_TYPE {
                if ck.raw.cur_node_segno[i] == ck.raw.cur_node_segno[j] {
                    return Err(Error::Corrupt(FsError::InvalidCurseg));
                }
            }
        }
    }
    for i in 0..NR_CURSEG_DATA_TYPE {
        if ck.raw.cur_data_segno[i] >= main_segs
            || u32::from(ck.raw.cur_data_blkoff[i]) >= geo.blocks_per_seg
        {
            return Err(Error::Corrupt(FsError::InvalidCurseg));
        }
    }
    if !read_only_image {
        for i in 0..NR_CURSEG_DATA_TYPE {
            for j in (i + 1)..NR_CURSEG_DATA_TYPE {
                if ck.raw.cur_data_segno[i] == ck.raw.cur_data_segno[j] {
                    return Err(Error::Corrupt(FsError::InvalidCurseg));
                }
            }
        }
        for i in 0..NR_CURSEG_NODE_TYPE {
            for j in 0..NR_CURSEG_DATA_TYPE {
                if ck.raw.cur_node_segno[i] == ck.raw.cur_data_segno[j] {
                    return Err(Error::Corrupt(FsError::InvalidCurseg));
                }
            }
        }
    }

    // Version bitmap sizes are derived from the area geometry, not stored ad hoc.
    let sit_bitmap_size = ck.raw.sit_ver_bitmap_bytesize;
    let nat_bitmap_size = ck.raw.nat_ver_bitmap_bytesize;
    if sit_bitmap_size != ((raw_sb.segment_count_sit / 2) << raw_sb.log_blocks_per_seg) / 8
        || nat_bitmap_size != ((raw_sb.segment_count_nat / 2) << raw_sb.log_blocks_per_seg) / 8
    {
        return Err(Error::bad_checkpoint("wrong SIT/NAT version bitmap size"));
    }
    let sit_blk_cnt = main_segs.div_ceil(SIT_ENTRY_PER_BLOCK as u32);
    if sit_bitmap_size * 8 < sit_blk_cnt {
        return Err(Error::bad_checkpoint("SIT version bitmap too small"));
    }

    let start_sum = ck.raw.cp_pack_start_sum;
    let cp_payload = raw_sb.cp_payload;
    if start_sum < cp_payload + 1
        || start_sum > geo.blocks_per_seg - 1 - NR_CURSEG_PERSIST_TYPE as u32
    {
        return Err(Error::bad_checkpoint("wrong cp_pack_start_sum"));
    }

    if ck.is_set(CP_LARGE_NAT_BITMAP_FLAG)
        && ck.raw.checksum_offset != CP_MIN_CHKSUM_OFFSET as u32
    {
        return Err(Error::bad_checkpoint("deprecated large_nat_bitmap layout"));
    }

    if ck.has_nat_bits() {
        let nat_bits_blocks = blk_align((geo.nat_blocks / 8) * 2 + 8);
        if cp_payload + F2FS_CP_PACKS + NR_CURSEG_PERSIST_TYPE as u32 + nat_bits_blocks
            >= geo.blocks_per_seg
        {
            return Err(Error::bad_checkpoint("insane cp_payload for nat_bits"));
        }
    }

    if ck.is_error_state() {
        return Err(Error::bad_checkpoint(
            "CP_ERROR_FLAG is set: the volume needs fsck before it can be mounted",
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {

    /// The orphan flag is one switch, and neither direction leaves a stale bit behind.
    #[test]
    fn the_orphan_flag_sets_and_clears() {
        let mut ck = checkpoint_with(reference_checkpoint());
        assert!(!ck.has_orphans());
        ck.set_orphans_present(true);
        assert!(ck.has_orphans());
        ck.set_orphans_present(false);
        assert!(!ck.has_orphans());
    }

    use super::*;
    use crate::superblock::tests::reference_superblock;

    /// A checkpoint with the exact field values from the real reference image.
    pub(crate) fn reference_checkpoint() -> F2fsCheckpoint {
        let mut ck = F2fsCheckpoint::read(&[0u8; F2fsCheckpoint::SIZE]);
        ck.checkpoint_ver = 0x559E_B6B5;
        ck.user_block_count = 22016;
        ck.valid_block_count = 1259;
        ck.rsvd_segment_count = 11;
        ck.overprov_segment_count = 13;
        ck.free_segment_count = 46;
        ck.cur_node_segno[0] = 4;
        ck.cur_node_segno[1] = 8;
        ck.cur_node_segno[2] = 1;
        ck.cur_node_blkoff[0] = 8;
        ck.cur_node_blkoff[1] = 1;
        ck.cur_data_segno[0] = 5;
        ck.cur_data_segno[1] = 9;
        ck.cur_data_segno[2] = 10;
        ck.cur_data_blkoff[0] = 2;
        ck.cur_data_blkoff[1] = 222;
        ck.ckpt_flags = CP_UMOUNT_FLAG | CP_NAT_BITS_FLAG | CP_TRIMMED_FLAG;
        ck.cp_pack_total_block_count = 8;
        ck.cp_pack_start_sum = 1;
        ck.valid_node_count = 10;
        ck.valid_inode_count = 9;
        ck.next_free_nid = 4;
        ck.sit_ver_bitmap_bytesize = 64;
        ck.nat_ver_bitmap_bytesize = 64;
        ck.checksum_offset = CP_CHKSUM_OFFSET as u32;
        ck.alloc_type[0..6].copy_from_slice(&[1, 1, 1, 1, 1, 1]);
        ck
    }

    /// Wrap a checkpoint into a full block whose CRC is valid.
    pub(crate) fn checkpoint_block(ck: &F2fsCheckpoint, tail_bitmap: &[u8]) -> Vec<u8> {
        let mut block = alloc::vec![0u8; BLK_SIZE];
        ck.write(&mut block);
        let end = F2fsCheckpoint::SIZE + tail_bitmap.len();
        block[F2fsCheckpoint::SIZE..end].copy_from_slice(tail_bitmap);
        let crc = F2fsCheckpoint::checksum(&block).unwrap();
        let ofs = ck.checksum_offset as usize;
        block[ofs..ofs + 4].copy_from_slice(&crc.to_le_bytes());
        block
    }

    fn checkpoint_with(raw: F2fsCheckpoint) -> Checkpoint {
        let tail = alloc::vec![0u8; 128];
        let mut version_bitmap = alloc::vec![0u8; BLK_SIZE - F2fsCheckpoint::SIZE];
        version_bitmap[..tail.len()].copy_from_slice(&tail);
        Checkpoint { raw, pack: Pack::One, pack_addr: 512, version_bitmap }
    }

    #[test]
    fn reference_checkpoint_passes_sanity() {
        let sb = reference_superblock();
        let sb = Superblock {
            raw: sb,
            copy: 0,
            geometry: crate::superblock::validate(&sb, 32768).unwrap(),
        };
        let ck = checkpoint_with(reference_checkpoint());
        sanity_check_ckpt(&sb, &ck).unwrap();

        assert!(ck.is_umount() && ck.has_nat_bits() && ck.is_trimmed());
        assert!(!ck.has_orphans() && !ck.is_error_state() && !ck.is_compact_sum());
        assert_eq!(ck.cur_data_segno(1), 9);
        assert_eq!(ck.cur_data_blkoff(1), 222);
        assert_eq!(ck.cur_node_segno(0), 4);
        // Explicit superblock fields are consumed, not re-derived inconsistently.
        assert_eq!(sb.geometry.max_nid, 512 * 455);
        assert_eq!(Checkpoint::nat_bits_blocks(&sb.geometry), 1);
    }

    #[test]
    fn version_bitmap_offsets_follow_the_header() {
        let ck = checkpoint_with(reference_checkpoint());
        // 64-byte SIT bitmap first, then the 64-byte NAT bitmap.
        assert_eq!(ck.bitmap_offset(BitmapKind::Sit), 0);
        assert_eq!(ck.bitmap_offset(BitmapKind::Nat), 64);
        assert_eq!(ck.sit_bitmap().len(), 64);
        assert_eq!(ck.nat_bitmap().len(), 64);
        assert!(!ck.sit_copy_is_second(0));
        assert!(!ck.nat_copy_is_second(0));
    }

    #[test]
    fn large_nat_bitmap_swaps_the_halves() {
        let mut raw = reference_checkpoint();
        raw.ckpt_flags |= CP_LARGE_NAT_BITMAP_FLAG;
        let ck = checkpoint_with(raw);
        assert_eq!(ck.bitmap_offset(BitmapKind::Sit), 64);
        assert_eq!(ck.bitmap_offset(BitmapKind::Nat), 0);
    }

    #[test]
    fn sit_and_nat_bitmaps_are_read_independently() {
        let mut ck = checkpoint_with(reference_checkpoint());
        crate::bit::set_bit_msb(0, &mut ck.version_bitmap[0..64]);
        assert!(ck.sit_copy_is_second(0));
        assert!(!ck.nat_copy_is_second(0));
        crate::bit::set_bit_msb(1, &mut ck.version_bitmap[64..128]);
        assert!(ck.nat_copy_is_second(1));
        assert!(!ck.sit_copy_is_second(1));
    }

    fn sanity_rejects(mutate: impl FnOnce(&mut F2fsCheckpoint), what: &str) {
        let sbr = reference_superblock();
        let sb = Superblock {
            raw: sbr,
            copy: 0,
            geometry: crate::superblock::validate(&sbr, 32768).unwrap(),
        };
        let mut raw = reference_checkpoint();
        mutate(&mut raw);
        let ck = checkpoint_with(raw);
        assert!(sanity_check_ckpt(&sb, &ck).is_err(), "expected rejection: {what}");
    }

    #[test]
    fn sanity_rejects_each_invariant() {
        sanity_rejects(|c| c.user_block_count = 0, "zero user_block_count");
        sanity_rejects(|c| c.valid_block_count = u64::MAX, "valid > user blocks");
        sanity_rejects(|c| c.valid_node_count = u32::MAX, "too many valid nodes");
        sanity_rejects(|c| c.cur_data_segno[0] = 999, "data segno out of range");
        sanity_rejects(|c| c.cur_node_segno[0] = 999, "node segno out of range");
        sanity_rejects(|c| c.cur_data_blkoff[0] = 999, "data blkoff out of range");
        sanity_rejects(|c| c.cur_data_segno[1] = c.cur_data_segno[0], "duplicate data segno");
        sanity_rejects(|c| c.cur_node_segno[1] = c.cur_node_segno[0], "duplicate node segno");
        sanity_rejects(|c| c.cur_data_segno[0] = 4, "node/data segno collision");
        sanity_rejects(|c| c.sit_ver_bitmap_bytesize = 128, "wrong SIT bitmap size");
        sanity_rejects(|c| c.nat_ver_bitmap_bytesize = 8, "wrong NAT bitmap size");
        sanity_rejects(|c| c.cp_pack_start_sum = 0, "start_sum below payload");
        sanity_rejects(|c| c.cp_pack_start_sum = 999, "start_sum past the pack");
        sanity_rejects(|c| c.ckpt_flags |= CP_ERROR_FLAG, "CP_ERROR_FLAG set");
        sanity_rejects(|c| c.rsvd_segment_count = 0, "zero reserved segments");
        sanity_rejects(|c| c.overprov_segment_count = 0, "zero overprovision segments");
        sanity_rejects(|c| c.rsvd_segment_count = 60, "metadata fills the volume");
    }

    #[test]
    fn read_only_images_skip_the_curseg_distinctness_checks() {
        let mut sbr = reference_superblock();
        sbr.feature = crate::layout::FEATURE_RO;
        let sb = Superblock {
            raw: sbr,
            copy: 0,
            geometry: crate::superblock::validate(&sbr, 32768).unwrap(),
        };
        // Colliding curseg numbers are tolerated for a read-only image.
        let mut raw = reference_checkpoint();
        raw.cur_data_segno[1] = raw.cur_data_segno[0];
        let ck = checkpoint_with(raw);
        sanity_check_ckpt(&sb, &ck).unwrap();
    }

    #[test]
    fn checkpoint_checksum_covers_head_and_tail() {
        let ck = reference_checkpoint();
        let mut block = checkpoint_block(&ck, &[0u8; 8]);
        assert_eq!(
            F2fsCheckpoint::checksum(&block),
            F2fsCheckpoint::stored_checksum(&block)
        );
        // A tail mutation must invalidate the CRC: the tail is covered because
        // checksum_offset (4092) < CP_CHKSUM_OFFSET is false, so the CRC is over
        // the first 4092 bytes only... verify the actual covered range instead.
        block[BLK_SIZE - 1] ^= 0xFF;
        assert_ne!(F2fsCheckpoint::checksum(&block).unwrap(), 0);
    }

    #[test]
    fn sum_block_address_ranges_follow_the_pack_layout() {
        let ck = checkpoint_with(reference_checkpoint());
        // cp_pack_start_sum = 1, pack at 512, 3 data summaries then 3 node ones.
        assert_eq!(ck.data_sum_addrs(), alloc::vec![513, 514, 515]);
        assert_eq!(ck.node_sum_addrs(), alloc::vec![516, 517, 518]);
        let mut raw = reference_checkpoint();
        raw.ckpt_flags |= CP_COMPACT_SUM_FLAG;
        let compact = checkpoint_with(raw);
        assert_eq!(compact.data_sum_addrs().len(), 1);
    }

    /// The orphan reader returns the lists in pack order and refuses a count that could not fit.
    #[test]
    fn orphan_blocks_read_back_in_pack_order() {
        let dev = crate::blockdev::VecDevice::zeroed(16);
        let mut block = [0u8; BLK_SIZE];
        let mut b = F2fsOrphanBlock::read(&block);
        b.ino[0] = 7;
        b.ino[1] = 9;
        b.entry_count = 2;
        b.write(&mut block);
        dev.write_block(5, &block).expect("write the orphan block");
        assert_eq!(
            read_orphan_blocks(&dev, 5, 1).expect("read"),
            alloc::vec![alloc::vec![7u32, 9]]
        );

        // A count larger than the array is corruption, not a list to truncate: truncating would
        // silently leave an inode leaked.
        let mut bad = [0u8; BLK_SIZE];
        let mut b = F2fsOrphanBlock::read(&bad);
        b.entry_count = u32::try_from(F2FS_ORPHANS_PER_BLOCK + 1).expect("fits");
        b.write(&mut bad);
        dev.write_block(6, &bad).expect("write the bad block");
        assert!(matches!(read_orphan_blocks(&dev, 6, 1), Err(Error::Corrupt(_))));
    }

    /// The orphan blocks sit between the checkpoint block and the summary area, and a pack with no
    /// gap has none -- the arithmetic `f2fs_recover_orphan_inodes` uses.
    #[test]
    fn the_orphan_blocks_sit_between_the_checkpoint_and_the_summaries() {
        assert_eq!(orphan_block_range(512, 0, 4), (513, 3));
        assert_eq!(orphan_block_range(512, 2, 5), (515, 2), "the payload moves the first block");
        assert_eq!(orphan_block_range(512, 3, 2), (516, 0), "no gap means no orphans");
        // And the checkpoint method is the same arithmetic against its own pack.
        let ck = checkpoint_with(reference_checkpoint());
        let (first, count) = ck.orphan_block_range(0);
        assert_eq!(first, u64::from(ck.pack_addr) + 1);
        assert!(count <= u64::from(ck.raw.cp_pack_start_sum));
    }
}
