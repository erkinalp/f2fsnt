// SPDX-License-Identifier: GPL-2.0-only
//! The Segment Information Table: which blocks inside each segment are live.
//!
//! SIT is the inverse of the allocation log.  A segment is 512 blocks; each SIT
//! entry carries a 64-byte bitmap of which of those blocks still hold live data,
//! plus the segment's allocation type and age.  Free-space accounting, segment
//! selection for writing, and garbage collection are all driven from here, so a
//! misread SIT means the allocator overwrites live data.
//!
//! # Addressing, and why the two copies are bit-selected
//!
//! `SIT_ENTRY_PER_BLOCK` is 55, so SIT block `i` covers segments
//! `[55i, 55(i+1))`.  Like NAT, each SIT block has two possible homes and the
//! checkpoint's SIT version bitmap records which one is live
//! (`current_sit_addr()` in `fs/f2fs/segment.h`):
//!
//! ```text
//! sit_base_addr + (segno / 55)                     copy A
//! sit_base_addr + (segno / 55) + sit_blocks        copy B
//! ```
//!
//! # Why the load is verified rather than trusted
//!
//! Two invariants are cheap and decisive:
//!
//! * the popcount of `valid_map` must equal the entry's stored valid-block count
//!   (this is `fsck.f2fs`'s `Wrong SIT valid blocks` assertion); and
//! * the sum over all segments must equal the checkpoint's `valid_block_count`
//!   (the check `fsck.f2fs` reports as `valid_block_count matching with CP`).
//!
//! The second is also how a **SIT journal** shows up: on a volume that was not
//! cleanly unmounted the checkpoint carries recent SIT updates in its journals,
//! and the on-disk area alone is then stale.  Journal replay is **not
//! implemented** here, so a mismatch is reported as a specific, actionable error
//! instead of being silently absorbed into wrong free-space figures.

use alloc::vec::Vec;

use crate::checkpoint::Checkpoint;
use crate::error::{Error, FsError, Result};
use crate::layout::{F2fsSitEntry, BLK_SIZE, SIT_ENTRY_PER_BLOCK};
use crate::superblock::Geometry;
use crate::BlockDevice;

/// `current_sit_addr()`: the live block address of the SIT block covering
/// `segno`.
#[must_use]
pub fn sit_addr(geo: &Geometry, ck: &Checkpoint, segno: u32) -> u32 {
    let index = segno / SIT_ENTRY_PER_BLOCK as u32;
    geo.sit_blkaddr + index + if ck.sit_copy_is_second(index) { geo.sit_blocks } else { 0 }
}

/// What reading the SIT observed, for a caller that may reconcile the checkpoint's derived counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    /// Sum of every entry's valid-block count -- what `valid_block_count` should be.
    pub total_valid_blocks: u64,
    /// Main segments holding at least one live block -- what `free_segment_count` derives from.
    pub live_segments: u32,
}

/// The Segment Information Table, fully loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sit {
    entries: Vec<F2fsSitEntry>,
    /// Segments whose entry came from the checkpoint's **SIT journal** rather than the SIT area.
    ///
    /// `mkfs.f2fs` leaves its first SIT updates there: a bare freshly formatted volume has an
    /// all-zero SIT area and a checkpoint that counts two valid blocks.  Replaying the journal in
    /// memory makes the volume readable; a writer must also flush these segments to the SIT area at
    /// its next checkpoint, because that is what the journal's presence means -- the entries are
    /// authoritative and the area is stale.  `f2fs-tools` does exactly that in
    /// `flush_sit_journal_entries`.
    journal_segnos: Vec<u32>,
}

impl Sit {
    /// Segments whose entry came from the checkpoint's SIT journal and so still has to be flushed to
    /// the SIT area at the next checkpoint.
    #[must_use]
    pub fn journal_segnos(&self) -> &[u32] {
        &self.journal_segnos
    }

    /// Reads every SIT entry for the main area.
    ///
    /// # Errors
    /// * [`Error::Corrupt`] with [`FsError::InconsistentSit`] if an entry's
    ///   `valid_map` disagrees with its own valid-block count.
    /// * [`Error::Unsupported`] if the total disagrees with the checkpoint,
    ///   which on a non-clean volume means unimplemented journal replay.
    /// * [`Error::Io`] on a device failure.
    pub fn load(dev: &dyn BlockDevice, geo: &Geometry, ck: &Checkpoint) -> Result<Self> {
        let main_segs = geo.segment_count_main;
        let blocks = geo.sit_block_count;
        let mut entries = Vec::with_capacity(main_segs as usize);

        for b in 0..blocks {
            let index = b;
            let addr = geo.sit_blkaddr
                + index
                + if ck.sit_copy_is_second(index) { geo.sit_blocks } else { 0 };
            let mut buf = alloc::vec![0u8; BLK_SIZE];
            dev.read_block(u64::from(addr), &mut buf).map_err(Error::Io)?;

            let first = index * SIT_ENTRY_PER_BLOCK as u32;
            let last = ((index + 1) * SIT_ENTRY_PER_BLOCK as u32).min(main_segs);
            for segno in first..last {
                let off = (segno % SIT_ENTRY_PER_BLOCK as u32) as usize * F2fsSitEntry::SIZE;
                entries.push(F2fsSitEntry::read(&buf[off..]));
            }
        }

        // The checkpoint's SIT journal overrides the SIT area for the segments it names.  Without
        // this a freshly `mkfs.f2fs`-formatted volume looks empty to us: the area is all zeros while
        // the checkpoint counts the root inode and root directory, and the totals then disagree.
        let mut journal_segnos = Vec::new();
        for (segno, entry) in ck.sit_journal(dev)? {
            let slot = entries
                .get_mut(segno as usize)
                .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
            *slot = entry;
            journal_segnos.push(segno);
        }

        for entry in &entries {
            // The bitmap and the count must agree, or we would report free space for blocks that are
            // actually live.  Checked *after* the journal, because the journal is authoritative.
            let counted = crate::bit::count_ones(&entry.valid_map, geo.blocks_per_seg as usize);
            if counted != usize::from(entry.valid_blocks()) {
                return Err(Error::Corrupt(FsError::InconsistentSit));
            }
        }

        let total: u64 = entries.iter().map(|e| u64::from(e.valid_blocks())).sum();
        if total != ck.raw.valid_block_count {
            // The counters are *derived* from the areas, so a caller that may write can reconcile
            // them; a reader cannot, so it says what is wrong and lets the caller choose.
            return Err(Error::needs_repair(
                "SIT total disagrees with the checkpoint after replaying its journal",
            ));
        }

        Ok(Self { entries, journal_segnos })
    }

    /// Reads the SIT and **reports** what it observed instead of refusing a counter mismatch.
    ///
    /// This is what a repairing caller needs: the areas are the observed state and the checkpoint's
    /// counters are derived from them, so the counters can be reconciled without touching a single
    /// data block.  A structural problem -- a `valid_map` that contradicts its own count, a journal
    /// segment outside the main area -- is still an error, because no loss-free answer exists for it.
    ///
    /// # Errors
    /// As [`Sit::load`], minus the counter comparison.
    pub fn load_observed(
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
    ) -> Result<(Self, Observation)> {
        let main_segs = geo.segment_count_main;
        let mut entries = Vec::with_capacity(main_segs as usize);
        for b in 0..geo.sit_block_count {
            let addr = geo.sit_blkaddr
                + b
                + if ck.sit_copy_is_second(b) { geo.sit_blocks } else { 0 };
            let mut buf = alloc::vec![0u8; BLK_SIZE];
            dev.read_block(u64::from(addr), &mut buf).map_err(Error::Io)?;
            let first = b * SIT_ENTRY_PER_BLOCK as u32;
            let last = ((b + 1) * SIT_ENTRY_PER_BLOCK as u32).min(main_segs);
            for segno in first..last {
                let off = (segno % SIT_ENTRY_PER_BLOCK as u32) as usize * F2fsSitEntry::SIZE;
                entries.push(F2fsSitEntry::read(&buf[off..]));
            }
        }
        let mut journal_segnos = Vec::new();
        for (segno, entry) in ck.sit_journal(dev)? {
            let slot = entries
                .get_mut(segno as usize)
                .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
            *slot = entry;
            journal_segnos.push(segno);
        }
        let mut total = 0u64;
        let mut live_segments = 0u32;
        for entry in &entries {
            let counted = crate::bit::count_ones(&entry.valid_map, geo.blocks_per_seg as usize);
            if counted != usize::from(entry.valid_blocks()) {
                return Err(Error::Corrupt(FsError::InconsistentSit));
            }
            if counted != 0 {
                live_segments += 1;
            }
            total += u64::from(entry.valid_blocks());
        }
        Ok((
            Self { entries, journal_segnos },
            Observation { total_valid_blocks: total, live_segments },
        ))
    }

    /// Does `segno` hold at least one live block?
    #[must_use]
    pub fn segment_is_live(&self, segno: u32) -> bool {
        self.entries
            .get(segno as usize)
            .is_some_and(|e| e.valid_blocks() != 0)
    }

    /// The entry for `segno`, or `None` if out of range.
    /// Replaces a segment's entry.
    ///
    /// The write path uses this to mark a newly allocated block live.  It
    /// deliberately does **not** validate the invariant that `vblocks`' low ten
    /// bits equal the popcount of `valid_map`: that is checked when a volume is
    /// loaded ([`Sit::load`]), so a writer that breaks it fails loudly at the next
    /// mount instead of corrupting accounting silently.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `segno` is outside the main area.
    pub fn replace(&mut self, segno: u32, entry: F2fsSitEntry) -> Result<()> {
        let slot = self
            .entries
            .get_mut(segno as usize)
            .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
        *slot = entry;
        Ok(())
    }

    /// Gets a segment's entry, if `segno` is inside the main area.
    #[must_use]
    pub fn get(&self, segno: u32) -> Option<&F2fsSitEntry> {
        self.entries.get(segno as usize)
    }

    /// Total live blocks, which equals the checkpoint's `valid_block_count`.
    #[must_use]
    pub fn valid_blocks(&self) -> u64 {
        self.entries.iter().map(|e| u64::from(e.valid_blocks())).sum()
    }

    /// Segments in the main area.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table is empty (only possible on a degenerate volume).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every entry, indexed by segment number.
    #[must_use]
    pub fn entries(&self) -> &[F2fsSitEntry] {
        &self.entries
    }

    /// Whether a main-area block address currently holds live data.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `blkaddr` is outside the main area.
    pub fn is_block_valid(&self, geo: &Geometry, blkaddr: u32) -> Result<bool> {
        if !geo.is_main_addr(blkaddr) {
            return Err(Error::Corrupt(FsError::InvalidBlkaddr));
        }
        let segno = geo.segno_of(blkaddr);
        let off = geo.blkoff_of(blkaddr) as usize;
        Ok(self
            .get(segno)
            .is_some_and(|e| e.is_valid_block(off)))
    }

    /// Segments with no live blocks, i.e. reclaimable or never used.
    #[must_use]
    pub fn free_segment_count(&self) -> u32 {
        self.entries.iter().filter(|e| e.valid_blocks() == 0).count() as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two copies, selected by one bit of the SIT version bitmap per SIT
    /// block index.
    #[test]
    fn addressing_selects_the_copy_by_bitmap_bit() {
        let raw = crate::superblock::tests::reference_superblock();
        let geo = crate::superblock::validate(&raw, 32768).unwrap();
        let mk = |bit: bool| {
            let mut ck = crate::checkpoint::tests::reference_checkpoint();
            let mut vb = alloc::vec![0u8; BLK_SIZE - crate::layout::F2fsCheckpoint::SIZE];
            if bit {
                crate::bit::set_bit_msb(0, &mut vb[0..64]);
            }
            ck.ckpt_flags = 0;
            crate::checkpoint::Checkpoint {
                raw: ck,
                pack: crate::checkpoint::Pack::One,
                pack_addr: 512,
                version_bitmap: vb,
            }
        };
        let a = mk(false);
        let b = mk(true);
        // SIT block 0 covers segments 0..55; block 1 covers 55..110.
        assert_eq!(sit_addr(&geo, &a, 0), 1536);
        assert_eq!(sit_addr(&geo, &a, 54), 1536);
        assert_eq!(sit_addr(&geo, &a, 55), 1537);
        // The bit for SIT block 0 moves every segment it covers, and only those.
        assert_eq!(sit_addr(&geo, &b, 0), 1536 + 512);
        assert_eq!(sit_addr(&geo, &b, 54), 1536 + 512);
        assert_eq!(sit_addr(&geo, &b, 55), 1537, "SIT block 1 has its own bit");
        assert_eq!(geo.sit_blocks, 512);
    }

    /// A segment whose bitmap and count disagree must be rejected: the count is
    /// what free-space accounting trusts, and the bitmap is what allocation
    /// obeys, so a disagreement means writing over live data.
    #[test]
    fn bitmap_count_disagreement_is_rejected() {
        let raw = crate::superblock::tests::reference_superblock();
        let geo = crate::superblock::validate(&raw, 32768).unwrap();
        let ck = {
            let mut c = crate::checkpoint::tests::reference_checkpoint();
            c.valid_block_count = 1; // one live block somewhere
            c.ckpt_flags = 0;
            crate::checkpoint::Checkpoint {
                raw: c,
                pack: crate::checkpoint::Pack::One,
                pack_addr: 512,
                version_bitmap: alloc::vec![0u8; BLK_SIZE - crate::layout::F2fsCheckpoint::SIZE],
            }
        };
        let dev = crate::blockdev::VecDevice::zeroed(32768);

        // All-zero SIT entries: popcount 0, stored count 0, total 0 != 1.  That is a *derived*
        // disagreement, so it is reported as repairable rather than unsupported -- the distinction a
        // boot path needs in order to decide between reconciling the counters and refusing to write.
        assert!(matches!(
            Sit::load(&dev, &geo, &ck),
            Err(Error::NeedsRepair { .. })
        ));

        // Now a bitmap claiming two live blocks while the count says one.
        let addr = sit_addr(&geo, &ck, 0);
        let mut block = alloc::vec![0u8; BLK_SIZE];
        let mut entry = F2fsSitEntry { vblocks: 1, valid_map: [0; 64], mtime: 0 };
        crate::bit::set_bit_msb(0, &mut entry.valid_map);
        crate::bit::set_bit_msb(1, &mut entry.valid_map);
        entry.write(&mut block[..F2fsSitEntry::SIZE]);
        dev.write_block(u64::from(addr), &block).unwrap();
        assert!(matches!(
            Sit::load(&dev, &geo, &ck),
            Err(Error::Corrupt(FsError::InconsistentSit))
        ));
    }

    #[test]
    fn loads_a_consistent_table_and_reports_validity() {
        let raw = crate::superblock::tests::reference_superblock();
        let geo = crate::superblock::validate(&raw, 32768).unwrap();
        let ck = {
            let mut c = crate::checkpoint::tests::reference_checkpoint();
            c.valid_block_count = 3;
            c.ckpt_flags = 0;
            crate::checkpoint::Checkpoint {
                raw: c,
                pack: crate::checkpoint::Pack::One,
                pack_addr: 512,
                version_bitmap: alloc::vec![0u8; BLK_SIZE - crate::layout::F2fsCheckpoint::SIZE],
            }
        };
        let dev = crate::blockdev::VecDevice::zeroed(32768);

        // Segment 2 has three live blocks, in a copy chosen by the bitmap.
        let mut entry = F2fsSitEntry { vblocks: 3, valid_map: [0; 64], mtime: 7 };
        for i in [0usize, 5, 511] {
            crate::bit::set_bit_msb(i, &mut entry.valid_map);
        }
        let addr = sit_addr(&geo, &ck, 2);
        let mut block = alloc::vec![0u8; BLK_SIZE];
        entry.write(&mut block[2 * F2fsSitEntry::SIZE..]);
        dev.write_block(u64::from(addr), &block).unwrap();

        let sit = Sit::load(&dev, &geo, &ck).unwrap();
        assert_eq!(sit.len(), geo.segment_count_main as usize);
        assert_eq!(sit.valid_blocks(), 3);
        assert_eq!(sit.get(2).unwrap().valid_blocks(), 3);
        assert_eq!(sit.get(2).unwrap().alloc_type(), 0);
        assert_eq!(sit.free_segment_count(), geo.segment_count_main - 1);

        // Blocks inside segment 2.
        assert!(sit.is_block_valid(&geo, geo.main_block(2, 0)).unwrap());
        assert!(sit.is_block_valid(&geo, geo.main_block(2, 5)).unwrap());
        assert!(sit.is_block_valid(&geo, geo.main_block(2, 511)).unwrap());
        assert!(!sit.is_block_valid(&geo, geo.main_block(2, 1)).unwrap());
        // A different segment is untouched.
        assert!(!sit.is_block_valid(&geo, geo.main_block(3, 0)).unwrap());
        // Outside the main area is an error, not a false.
        assert!(sit.is_block_valid(&geo, geo.main_blkaddr - 1).is_err());
    }
}




