// SPDX-License-Identifier: GPL-2.0-only
//! The Node Address Table.
//!
//! Every node (inode, direct node, indirect node) has a stable *node id* and a
//! movable *block address*.  The NAT is the mapping, and because F2FS is
//! log-structured the mapping changes on every write — so NAT entries are the
//! most frequently updated metadata in the filesystem.
//!
//! # Addressing
//!
//! `NAT_ENTRY_PER_BLOCK` is 455, so NAT block `i` covers node ids
//! `[455i, 455(i+1))`.  Each NAT block has **two possible homes**, interleaved
//! within one segment so that a single segment holds both copies:
//!
//! ```text
//! nat_blkaddr + (i << 1) - (i & (blocks_per_seg - 1))      copy A
//! nat_blkaddr + (i << 1) - (i & (blocks_per_seg - 1)) + N  copy B   (N = blocks_per_seg)
//! ```
//!
//! Which copy is live is recorded by one bit per NAT block in the checkpoint's
//! NAT version bitmap (`current_nat_addr()` in `fs/f2fs/node.h`).  Reading the
//! wrong copy yields a stale block address, so this bit is load-bearing.
//!
//! # `nat_bits` is deliberately ignored
//!
//! When `CP_NAT_BITS_FLAG` is set the checkpoint carries two extra 1-bit-per-
//! NAT-block summaries.  Their only purpose is to let the kernel **skip reading
//! whole NAT blocks** while building its free-nid list; they are a scan
//! optimisation, not a second source of truth.  An on-demand lookup reads the
//! NAT block itself, so ignoring them changes no result — only the cost of the
//! write path's initial free-nid scan, which is noted in `docs/verification.md`.

use alloc::vec::Vec;
use core::cell::RefCell;

use crate::checkpoint::Checkpoint;
use crate::error::{Error, FsError, Result};
use crate::layout::{F2fsNatEntry, BLK_SIZE, NAT_ENTRY_PER_BLOCK};
use crate::superblock::Geometry;
use crate::BlockDevice;

/// How many NAT blocks to keep resident.  Eight blocks (32 KiB) is ample for
/// the sequential and inode-at-a-time access patterns a filesystem sees.
const CACHE_BLOCKS: usize = 8;

/// Node Address Table reader.
///
/// # Cache validity, and a trap worth stating
///
/// Blocks are cached by NAT block index alone, which makes the cache valid for
/// exactly one checkpoint state: the version bitmap decides *which copy* a NAT
/// block index maps to, so an entry cached before a commit is stale after it, and
/// the cache cannot tell.  A caller must therefore construct a fresh `Nat` (or call
/// [`Nat::invalidate`]) whenever the checkpoint or its version bitmap changes.
/// Mounting does this naturally; reusing one `Nat` across a write is the mistake.
#[derive(Clone)]
#[derive(Debug)]
pub struct Nat {
    cache: RefCell<Vec<(u32, Vec<u8>)>>,
    journal: Vec<(u32, F2fsNatEntry)>,
}

impl Nat {
    /// Builds a NAT reader, applying any checkpoint NAT journal.
    ///
    /// A cleanly unmounted volume has an empty journal; a dirty one is replayed
    /// by the caller passing the entries from
    /// [`Checkpoint::nat_journal`](crate::checkpoint::Checkpoint::nat_journal).
    #[must_use]
    pub fn new(journal: Vec<(u32, F2fsNatEntry)>) -> Self {
        Self { cache: RefCell::new(Vec::new()), journal }
    }

    /// A NAT reader that replays this one's journal **and then** `extra`.
    ///
    /// A `Writer` keeps the entries it has set since the last commit in a separate list, because they are
    /// published (and journalled) as part of the commit.  A reader that wants to see the writer's live view has
    /// to have both: the replayed journal, and the entries that have not been committed yet.  The block cache
    /// starts empty rather than shared -- a cached block may be one the writer has since rewritten, and a
    /// stale block in a reader is exactly the failure this is trying to make impossible.
    #[must_use]
    pub fn extended(&self, extra: &[(u32, F2fsNatEntry)]) -> Self {
        let mut journal = self.journal.clone();
        journal.extend_from_slice(extra);
        Self { cache: RefCell::new(Vec::new()), journal }
    }

    /// A NAT reader with no journal.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    /// Number of journal entries being replayed.
    #[must_use]
    pub fn journal_len(&self) -> usize {
        self.journal.len()
    }

    /// `NAT_BLOCK_OFFSET(nid)`.
    #[must_use]
    pub const fn block_offset(nid: u32) -> u32 {
        nid / NAT_ENTRY_PER_BLOCK as u32
    }

    /// `current_nat_addr()`: the live block address of NAT block `index`.
    #[must_use]
    pub fn block_addr(geo: &Geometry, ck: &Checkpoint, index: u32) -> u32 {
        let base = geo.nat_blkaddr + (index << 1) - (index & (geo.blocks_per_seg - 1));
        if ck.nat_copy_is_second(index) {
            base + geo.blocks_per_seg
        } else {
            base
        }
    }

    /// The NAT entry for `nid`, consulting the journal first.
    ///
    /// **The journal is searched newest-first.**  A session that rewrites an inode buffers one entry per
    /// rewrite, so the same `nid` appears several times; `Writer::read_inode` already searches its own buffer
    /// in reverse for exactly that reason, and a reader looking through [`Self::extended`] -- which is how
    /// `Writer::view` builds the session's live view -- has to agree with it.  Searching forwards returned the
    /// *first* buffered entry, so after a second write the view resolved the inode to its state after the first
    /// one: the file read back with the older length and the older addresses.  Measured on ReactOS
    /// 2026-10-28: `size-65537.bin` (one 64 KiB write plus one byte) failed its readback while every file
    /// written in a single call passed, and the copy-out phase -- which writes in 4096-byte chunks, so every
    /// multi-block file takes several calls -- failed on exactly the multi-block files.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::InconsistentNat`] if `nid` is outside
    /// the addressable range, or an I/O error from the device.
    pub fn entry(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        nid: u32,
    ) -> Result<F2fsNatEntry> {
        if nid == 0 || nid >= geo.max_nid {
            return Err(Error::Corrupt(FsError::InconsistentNat));
        }
        if let Some((_, e)) = self.journal.iter().rev().find(|(n, _)| *n == nid) {
            return Ok(*e);
        }
        let index = Self::block_offset(nid);
        let slot = nid % NAT_ENTRY_PER_BLOCK as u32;
        self.with_block(dev, geo, ck, index, |block| {
            let off = slot as usize * F2fsNatEntry::SIZE;
            F2fsNatEntry::read(&block[off..])
        })
    }

    /// The block address holding `nid`, or [`NULL_ADDR`](crate::layout::NULL_ADDR).
    ///
    /// # Errors
    /// As [`Nat::entry`].
    pub fn block_addr_of(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        nid: u32,
    ) -> Result<u32> {
        Ok(self.entry(dev, geo, ck, nid)?.block_addr)
    }

    /// The inode number owning `nid`.
    ///
    /// # Errors
    /// As [`Nat::entry`].
    pub fn ino_of(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        nid: u32,
    ) -> Result<u32> {
        Ok(self.entry(dev, geo, ck, nid)?.ino)
    }

    /// The NAT entry version, used to detect stale references.
    ///
    /// # Errors
    /// As [`Nat::entry`].
    pub fn version_of(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        nid: u32,
    ) -> Result<u8> {
        Ok(self.entry(dev, geo, ck, nid)?.version)
    }

    /// Calls `f` with the raw bytes of NAT block `index`, caching the block.
    ///
    /// # Errors
    /// I/O errors from the device.
    fn with_block<R>(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        index: u32,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R> {
        {
            let cache = self.cache.borrow();
            if let Some((_, data)) = cache.iter().find(|(i, _)| *i == index) {
                return Ok(f(data));
            }
        }
        let addr = Self::block_addr(geo, ck, index);
        let mut buf = alloc::vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(addr), &mut buf).map_err(Error::Io)?;
        {
            let mut cache = self.cache.borrow_mut();
            if cache.len() >= CACHE_BLOCKS {
                cache.remove(0);
            }
            cache.push((index, buf));
        }
        let cache = self.cache.borrow();
        let data = &cache
            .iter()
            .find(|(i, _)| *i == index)
            .expect("just inserted")
            .1;
        Ok(f(data))
    }

    /// Drops the cached NAT blocks, e.g. after a write path updates them.
    pub fn invalidate(&self) {
        self.cache.borrow_mut().clear();
    }

    /// The checkpoint has been rewritten: this reader's view of the NAT is now stale in **two** ways.
    ///
    /// The version bitmap moved, so a block cached before the commit is the wrong copy; and the journal this
    /// reader replayed has been published into the NAT area and replaced by an empty one, so an entry that came
    /// from the journal is no longer authoritative.  Keeping either makes `session_nat_entry` answer with the
    /// address an inode had *before* the commit -- and the write path frees that address, which is already
    /// dead, so the free is a no-op while the new block is live: **one leaked block per inode rewrite after any
    /// commit.**  Measured: 14 directories with a commit after each counted 43 live blocks where 30 exist, and
    /// `fsck` called the volume `[Fail] [0x2b]`.
    pub fn after_commit(&mut self) {
        self.cache.borrow_mut().clear();
        self.journal.clear();
    }

    /// Reads every NAT entry in `[from, to)` and yields `(nid, entry)`.
    ///
    /// This is the scan the write path needs to build its free-node-id set.
    ///
    /// # Errors
    /// I/O errors from the device.
    pub fn scan(
        &self,
        dev: &dyn BlockDevice,
        geo: &Geometry,
        ck: &Checkpoint,
        from: u32,
        to: u32,
    ) -> Result<Vec<(u32, F2fsNatEntry)>> {
        let to = to.min(geo.max_nid);
        let mut out = Vec::with_capacity((to.saturating_sub(from)) as usize);
        let mut nid = from.max(1);
        while nid < to {
            let index = Self::block_offset(nid);
            let first = nid;
            let last = ((index + 1) * NAT_ENTRY_PER_BLOCK as u32).min(to);
            self.with_block(dev, geo, ck, index, |block| {
                for n in first..last {
                    let off = (n % NAT_ENTRY_PER_BLOCK as u32) as usize * F2fsNatEntry::SIZE;
                    out.push((n, F2fsNatEntry::read(&block[off..])));
                }
            })?;
            nid = last;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockdev::VecDevice;

    /// The validated reference geometry, shared with the superblock and
    /// checkpoint tests so there is exactly one description of the layout.
    fn fixture() -> (VecDevice, Geometry, Checkpoint) {
        let dev = VecDevice::zeroed(32768);
        let raw = crate::superblock::tests::reference_superblock();
        let geo = crate::superblock::validate(&raw, 32768).unwrap();
        let ck = Checkpoint {
            raw: crate::checkpoint::tests::reference_checkpoint(),
            pack: crate::checkpoint::Pack::One,
            pack_addr: 512,
            version_bitmap: alloc::vec![0u8; BLK_SIZE - crate::layout::F2fsCheckpoint::SIZE],
        };
        (dev, geo, ck)
    }

    fn write_nat_entry(dev: &VecDevice, geo: &Geometry, ck: &Checkpoint, nid: u32, e: &F2fsNatEntry) {
        let index = Nat::block_offset(nid);
        let addr = Nat::block_addr(geo, ck, index);
        let mut block = alloc::vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(addr), &mut block).unwrap();
        let off = (nid % NAT_ENTRY_PER_BLOCK as u32) as usize * F2fsNatEntry::SIZE;
        e.write(&mut block[off..]);
        dev.write_block(u64::from(addr), &block).unwrap();
    }

    #[test]
    fn nat_addressing_is_interleaved_within_a_segment() {
        let (_, geo, ck) = fixture();
        // For every index this geometry can address (max_nid = 512*455, so
        // block_off < 512) the formula collapses to `nat_blkaddr + index`,
        // which is exactly what `next_nat_addr`'s `^= BIT(9)` expects: the two
        // copies sit one segment apart.
        assert_eq!(Nat::block_addr(&geo, &ck, 0), 2560);
        assert_eq!(Nat::block_addr(&geo, &ck, 1), 2561);
        assert_eq!(Nat::block_addr(&geo, &ck, 511), 3071);
        // Beyond one segment the formula is NOT the identity: copy A of index
        // 512 lands in segment 2 (2560 + 1024), leaving segment 1 to copy B.
        // Such indices only exist once segment_count_nat >= 4.
        assert_eq!(Nat::block_addr(&geo, &ck, 512), 2560 + 1024);
        assert_eq!(Nat::block_addr(&geo, &ck, 1023), 2560 + (2 * 1023 - 511));
        assert_eq!(Nat::block_offset(0), 0);
        assert_eq!(Nat::block_offset(454), 0);
        assert_eq!(Nat::block_offset(455), 1);
    }

    #[test]
    fn the_version_bitmap_selects_the_other_copy() {
        let (_, geo, mut ck) = fixture();
        // version_bitmap[0..64] is the SIT selector; the NAT selector starts at
        // offset sit_ver_bitmap_bytesize (64).  Setting the wrong half is a
        // silent misread, so assert both halves independently.
        crate::bit::set_bit_msb(0, &mut ck.version_bitmap[0..64]);
        assert!(!ck.nat_copy_is_second(0), "SIT bit must not move NAT blocks");
        assert_eq!(Nat::block_addr(&geo, &ck, 0), 2560);

        crate::bit::set_bit_msb(0, &mut ck.version_bitmap[64..128]);
        assert!(ck.nat_copy_is_second(0));
        assert_eq!(Nat::block_addr(&geo, &ck, 0), 2560 + 512);
        // A different NAT block is unaffected.
        assert_eq!(Nat::block_addr(&geo, &ck, 1), 2561);
    }

    #[test]
    fn reads_entries_from_the_right_slot() {
        let (dev, geo, ck) = fixture();
        let nat = Nat::empty();
        for nid in [3u32, 454, 455, 910] {
            let e = F2fsNatEntry { version: (nid % 7) as u8, ino: nid * 2, block_addr: 4096 + nid };
            write_nat_entry(&dev, &geo, &ck, nid, &e);
            // The reader caches whole NAT blocks, so a device-side write has to
            // invalidate it -- exactly as the write path must do.
            nat.invalidate();
            assert_eq!(nat.entry(&dev, &geo, &ck, nid).unwrap(), e, "nid {nid}");
            assert_eq!(nat.block_addr_of(&dev, &geo, &ck, nid).unwrap(), 4096 + nid);
            assert_eq!(nat.ino_of(&dev, &geo, &ck, nid).unwrap(), nid * 2);
        }
    }

    #[test]
    fn the_journal_overrides_the_nat_area() {
        let (dev, geo, ck) = fixture();
        let area = F2fsNatEntry { version: 1, ino: 7, block_addr: 4096 };
        write_nat_entry(&dev, &geo, &ck, 5, &area);

        let plain = Nat::empty();
        assert_eq!(plain.block_addr_of(&dev, &geo, &ck, 5).unwrap(), 4096);

        let journaled = F2fsNatEntry { version: 2, ino: 7, block_addr: 6144 };
        let nat = Nat::new(alloc::vec![(5u32, journaled)]);
        assert_eq!(nat.journal_len(), 1);
        assert_eq!(nat.block_addr_of(&dev, &geo, &ck, 5).unwrap(), 6144);
        // An entry absent from the journal still comes from the area.
        assert_eq!(
            nat.entry(&dev, &geo, &ck, 6).unwrap(),
            F2fsNatEntry { version: 0, ino: 0, block_addr: 0 }
        );
    }

    /// **A journal with two entries for one id answers with the last one.**  This is the shape a write-back
    /// session produces -- one buffered entry per inode rewrite -- and it is what `Writer::view` hands to a
    /// reader.  Searching forwards answered with the *first*, so a file written twice read back as it was after
    /// the first write: the older length and the older addresses.  Measured on ReactOS on a 65537-byte file.
    #[test]
    fn the_last_journal_entry_for_a_nid_wins() {
        let (dev, geo, ck) = fixture();
        write_nat_entry(&dev, &geo, &ck, 5, &F2fsNatEntry { version: 1, ino: 7, block_addr: 4096 });

        let first = F2fsNatEntry { version: 2, ino: 7, block_addr: 6144 };
        let second = F2fsNatEntry { version: 3, ino: 7, block_addr: 8192 };
        let nat = Nat::new(alloc::vec![(5u32, first), (5u32, second)]);
        assert_eq!(nat.journal_len(), 2);
        assert_eq!(
            nat.block_addr_of(&dev, &geo, &ck, 5).unwrap(),
            8192,
            "the session's latest entry is the one a reader must see"
        );
    }

    #[test]
    fn out_of_range_node_ids_are_corruption_not_panics() {
        let (dev, geo, ck) = fixture();
        let nat = Nat::empty();
        assert!(matches!(
            nat.entry(&dev, &geo, &ck, 0),
            Err(Error::Corrupt(FsError::InconsistentNat))
        ));
        assert!(matches!(
            nat.entry(&dev, &geo, &ck, geo.max_nid),
            Err(Error::Corrupt(FsError::InconsistentNat))
        ));
        assert!(nat.entry(&dev, &geo, &ck, geo.max_nid - 1).is_ok());
    }

    #[test]
    fn cache_is_bounded_and_returns_fresh_data() {
        let (dev, geo, ck) = fixture();
        let nat = Nat::empty();
        // Touch more NAT blocks than the cache holds.
        for nid in (0..(CACHE_BLOCKS as u32 * NAT_ENTRY_PER_BLOCK as u32 + 10))
            .step_by(7)
            .filter(|n| *n > 0)
        {
            nat.entry(&dev, &geo, &ck, nid).unwrap();
        }
        assert!(nat.cache.borrow().len() <= CACHE_BLOCKS);
        // Values are read through the cache and must still be correct.
        let e = F2fsNatEntry { version: 9, ino: 1, block_addr: 4242 };
        write_nat_entry(&dev, &geo, &ck, 500, &e);
        nat.invalidate();
        assert_eq!(nat.entry(&dev, &geo, &ck, 500).unwrap(), e);
    }

    #[test]
    fn scan_covers_the_requested_range() {
        let (dev, geo, ck) = fixture();
        let nat = Nat::empty();
        write_nat_entry(&dev, &geo, &ck, 1, &F2fsNatEntry { version: 1, ino: 3, block_addr: 4096 });
        write_nat_entry(&dev, &geo, &ck, 460, &F2fsNatEntry { version: 1, ino: 9, block_addr: 5120 });
        let all = nat.scan(&dev, &geo, &ck, 1, 512).unwrap();
        assert_eq!(all.len(), 511);
        assert_eq!(all[0].0, 1);
        assert_eq!(all[0].1.block_addr, 4096);
        assert_eq!(all[459].0, 460);
        assert_eq!(all[459].1.block_addr, 5120);
        // Clamped to max_nid.
        let clamped = nat.scan(&dev, &geo, &ck, 1, u32::MAX).unwrap();
        assert_eq!(clamped.len() as u32, geo.max_nid - 1);
    }
}
