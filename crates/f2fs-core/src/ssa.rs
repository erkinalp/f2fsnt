// SPDX-License-Identifier: GPL-2.0-only
//! The Segment Summary Area: for every block, what it is and who points at it.
//!
//! Each main-area segment has exactly one summary block, at
//! `ssa_blkaddr + segno`.  It holds one 7-byte entry per block in the segment
//! (`ENTRIES_IN_SUM` = 512, which is why a summary block covers exactly one
//! 2 MiB segment at a 4 KiB block size), then a journal in the spare area, then
//! a 5-byte footer.
//!
//! SSA is the *only* record of what a block is when read cold.  A node block is
//! identified by its own footer, but a **data** block is just bytes: the only way
//! to know which inode and which offset it belongs to is the summary entry
//! (`nid` = the node holding the pointer, `ofs_in_node` = the index within that
//! node).  That makes SSA the basis of crash recovery: given a live data block
//! with no node pointing at it, the summary is what lets the kernel rebuild the
//! pointer.
//!
//! ```text
//! [   0 .. 3584)  entries[512], 7 bytes each
//! [3584 .. 4091)  journal: u16 count, then nat or sit journal entries
//! [4091 .. 4096)  footer: entry_type (0 = data, 1 = node), check_sum
//! ```
//!
//! # The journal's two identities
//!
//! The spare area holds *either* a NAT journal *or* a SIT journal, decided by the
//! footer's `entry_type`: data-summary blocks carry NAT journal entries and
//! node-summary blocks carry SIT journal entries.  That is why
//! [`SummaryBlock::journal_entries`] takes the reader for whichever it is.

use alloc::vec::Vec;

use crate::error::{Error, FsError, Result};
use crate::layout::{
    F2fsNatEntry, F2fsSitEntry, F2fsSummary, NatJournalEntry, SitJournalEntry, SummaryFooter,
    ENTRIES_IN_SUM, NAT_JOURNAL_ENTRIES, NAT_JOURNAL_ENTRY_SIZE, SIT_JOURNAL_ENTRIES,
    SIT_JOURNAL_ENTRY_SIZE, SUM_FOOTER_OFF, SUM_JOURNAL_OFF, SUM_TYPE_NODE,
};
use crate::superblock::Geometry;

/// Which of the spare area's two journals a summary block carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalKind {
    /// NAT journal entries, found in data-summary blocks.
    Nat,
    /// SIT journal entries, found in node-summary blocks.
    Sit,
}

/// `GET_SUM_BLOCK(segno)`: the summary block for a main-area segment.
#[must_use]
pub fn summary_addr(geo: &Geometry, segno: u32) -> Option<u32> {
    if segno >= geo.segment_count_main {
        return None;
    }
    Some(geo.ssa_blkaddr + segno)
}

/// A view over one 4096-byte summary block.
#[derive(Debug, Clone, Copy)]
pub struct SummaryBlock<'a> {
    bytes: &'a [u8],
}

impl<'a> SummaryBlock<'a> {
    /// Wraps a full summary block.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::InconsistentSummary`] if the slice is
    /// not a whole block.
    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < crate::layout::BLK_SIZE {
            return Err(Error::Corrupt(FsError::InconsistentSummary));
        }
        Ok(Self { bytes })
    }

    /// The summary entry for `offset_in_segment`.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `i` is out of range.
    pub fn entry(&self, i: usize) -> Result<F2fsSummary> {
        if i >= ENTRIES_IN_SUM {
            return Err(Error::Corrupt(FsError::InconsistentSummary));
        }
        Ok(F2fsSummary::read(&self.bytes[i * F2fsSummary::SIZE..]))
    }

    /// Every entry, in segment order.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the block is short.
    pub fn entries(&self) -> Result<Vec<F2fsSummary>> {
        (0..ENTRIES_IN_SUM).map(|i| self.entry(i)).collect()
    }

    /// The footer.
    #[must_use]
    pub fn footer(&self) -> SummaryFooter {
        SummaryFooter::read(&self.bytes[SUM_FOOTER_OFF..])
    }

    /// `SUM_TYPE_DATA` (0) or `SUM_TYPE_NODE` (1).
    #[must_use]
    pub fn entry_type(&self) -> u8 {
        self.footer().entry_type
    }

    /// Whether the footer says this segment holds node blocks.
    #[must_use]
    pub fn is_node_segment(&self) -> bool {
        self.entry_type() == SUM_TYPE_NODE
    }

    /// Whether the footer says this segment holds data blocks.
    #[must_use]
    pub fn is_data_segment(&self) -> bool {
        !self.is_node_segment()
    }

    /// The footer's stored checksum.
    #[must_use]
    pub fn check_sum(&self) -> u32 {
        self.footer().check_sum
    }

    /// The journal's entry count (`n_nats` or `n_sits`, same u16 slot).
    #[must_use]
    pub fn journal_count(&self) -> u16 {
        u16::from_le_bytes([self.bytes[SUM_JOURNAL_OFF], self.bytes[SUM_JOURNAL_OFF + 1]])
    }

    /// Which journal this block carries, per its footer type.
    #[must_use]
    pub fn journal_kind(&self) -> JournalKind {
        if self.is_node_segment() {
            JournalKind::Sit
        } else {
            JournalKind::Nat
        }
    }

    /// The NAT journal entries in this block (data-summary blocks only).
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedJournal`] if the count is out
    /// of range for the spare area.
    pub fn nat_journal(&self) -> Result<Vec<(u32, F2fsNatEntry)>> {
        let n = usize::from(self.journal_count());
        if n > NAT_JOURNAL_ENTRIES {
            return Err(Error::Corrupt(FsError::CorruptedJournal));
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let off = SUM_JOURNAL_OFF + 2 + i * NAT_JOURNAL_ENTRY_SIZE;
            let e = NatJournalEntry::read(&self.bytes[off..]);
            out.push((e.nid, e.ne));
        }
        Ok(out)
    }

    /// The SIT journal entries in this block (node-summary blocks only).
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedJournal`] if the count is out
    /// of range for the spare area.
    pub fn sit_journal(&self) -> Result<Vec<(u32, F2fsSitEntry)>> {
        let n = usize::from(self.journal_count());
        if n > SIT_JOURNAL_ENTRIES {
            return Err(Error::Corrupt(FsError::CorruptedJournal));
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let off = SUM_JOURNAL_OFF + 2 + i * SIT_JOURNAL_ENTRY_SIZE;
            let e = SitJournalEntry::read(&self.bytes[off..]);
            out.push((e.segno, e.se));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{BLK_SIZE, SUM_TYPE_DATA};

    fn geometry() -> Geometry {
        let raw = crate::superblock::tests::reference_superblock();
        crate::superblock::validate(&raw, 32768).unwrap()
    }

    #[test]
    fn summary_blocks_are_one_per_segment() {
        let geo = geometry();
        assert_eq!(summary_addr(&geo, 0), Some(geo.ssa_blkaddr));
        assert_eq!(summary_addr(&geo, 1), Some(geo.ssa_blkaddr + 1));
        assert_eq!(summary_addr(&geo, 3), Some(geo.ssa_blkaddr + 3));
        // Past the main area there is no summary block.
        assert_eq!(summary_addr(&geo, geo.segment_count_main), None);
    }

    #[test]
    fn entries_are_seven_byte_strided_and_the_footer_is_at_the_end() {
        let mut b = alloc::vec![0u8; BLK_SIZE];
        // Write a distinguishable entry at index 3.
        let s = F2fsSummary { nid: 0x11223344, version: 5, ofs_in_node: 0x0abc };
        s.write(&mut b[3 * F2fsSummary::SIZE..]);
        // Data footer.
        SummaryFooter { entry_type: SUM_TYPE_DATA, check_sum: 0xDEAD_BEEF }.write(&mut b[SUM_FOOTER_OFF..]);

        let sb = SummaryBlock::new(&b).unwrap();
        assert_eq!(sb.entry(3).unwrap(), s);
        assert_eq!(sb.entry(0).unwrap().nid, 0);
        assert!(sb.entry(ENTRIES_IN_SUM).is_err());
        assert_eq!(sb.entry_type(), SUM_TYPE_DATA);
        assert!(sb.is_data_segment() && !sb.is_node_segment());
        assert_eq!(sb.check_sum(), 0xDEAD_BEEF);
        assert_eq!(sb.journal_kind(), JournalKind::Nat);
        assert_eq!(sb.entries().unwrap().len(), ENTRIES_IN_SUM);
        // The last entry still fits before the journal.
        assert_eq!(ENTRIES_IN_SUM * F2fsSummary::SIZE, SUM_JOURNAL_OFF);
    }

    #[test]
    fn a_node_footer_selects_the_sit_journal() {
        let mut b = alloc::vec![0u8; BLK_SIZE];
        SummaryFooter { entry_type: SUM_TYPE_NODE, check_sum: 0 }.write(&mut b[SUM_FOOTER_OFF..]);
        let sb = SummaryBlock::new(&b).unwrap();
        assert!(sb.is_node_segment());
        assert_eq!(sb.journal_kind(), JournalKind::Sit);
        // An all-zero spare area is an empty journal, not corruption.
        assert_eq!(sb.journal_count(), 0);
        assert!(sb.nat_journal().unwrap().is_empty());
        assert!(sb.sit_journal().unwrap().is_empty());
    }

    #[test]
    fn journals_are_decoded_and_bounds_checked() {
        // A NAT journal with one entry.
        let mut b = alloc::vec![0u8; BLK_SIZE];
        b[SUM_JOURNAL_OFF..SUM_JOURNAL_OFF + 2].copy_from_slice(&1u16.to_le_bytes());
        let e = NatJournalEntry {
            nid: 42,
            ne: F2fsNatEntry { version: 3, ino: 7, block_addr: 4242 },
        };
        e.write(&mut b[SUM_JOURNAL_OFF + 2..]);
        let sb = SummaryBlock::new(&b).unwrap();
        assert_eq!(sb.journal_count(), 1);
        let j = sb.nat_journal().unwrap();
        assert_eq!(j, alloc::vec![(42u32, F2fsNatEntry { version: 3, ino: 7, block_addr: 4242 })]);

        // A count beyond the spare area's capacity is corruption, not a match.
        let mut bad = alloc::vec![0u8; BLK_SIZE];
        bad[SUM_JOURNAL_OFF..SUM_JOURNAL_OFF + 2].copy_from_slice(&999u16.to_le_bytes());
        let sb = SummaryBlock::new(&bad).unwrap();
        assert!(matches!(
            sb.nat_journal(),
            Err(Error::Corrupt(FsError::CorruptedJournal))
        ));
        assert!(matches!(
            sb.sit_journal(),
            Err(Error::Corrupt(FsError::CorruptedJournal))
        ));

        // A short slice is a summary error.
        assert!(matches!(
            SummaryBlock::new(&[0u8; 16]),
            Err(Error::Corrupt(FsError::InconsistentSummary))
        ));
    }
}
