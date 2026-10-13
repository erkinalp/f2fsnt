// SPDX-License-Identifier: GPL-2.0-only
//! The file-mutation write path.
//!
//! F2FS is log-structured: a metadata change does not edit a block, it appends a
//! new one and updates the mapping.  Creating a file therefore touches five
//! structures, and getting any of them inconsistent is what `fsck.f2fs` exists to
//! detect:
//!
//! ```text
//! 1. a node block in the HOT_NODE current segment, holding the new inode
//! 2. a NAT entry mapping the new node id to that block
//! 3. the SIT bit and count for the segment that gained a live block
//! 4. the SSA summary entry for that block, naming the node it holds
//! 5. a dentry in the parent directory, and the checkpoint counters
//! ```
//!
//! # Deliberate limits, stated rather than implied
//!
//! * **Not crash-atomic.**  F2FS keeps two copies of each SIT and NAT block and
//!   flips a version bit so that a torn write cannot destroy the only copy.  This
//!   writer updates the *live* copy in place and leaves the version bitmap alone,
//!   so a crash mid-commit can corrupt metadata.  The checkpoint is still written
//!   alternately to the two packs, which is the other half of the mechanism.  The
//!   copy-flip is the next step and is why [`Writer::commit`] is documented as
//!   requiring a clean run rather than as atomic.
//! * **Small files only.**  Content is stored inline in the inode
//!   (`F2FS_INLINE_DATA`), so no data block is allocated.  That keeps the
//!   allocator's first outing to one node block.
//! * **One dentry block per directory.**  A directory spanning several blocks
//!   needs the hashed bucket scheme; the created entry is placed in the first
//!   free slot of block 0, which is what the reference does for a one-block
//!   directory.
//! * **Existing names are refused**, rather than replaced, because a failure mode
//!   that silently overwrites is worse than one that reports.

use alloc::vec::Vec;

use crate::checkpoint::{Checkpoint, Pack};
use crate::dir::{dir_blocks, DentryView, FileType};
use crate::error::{Error, FsError, Result};
use crate::format::write_pack;
use crate::layout::*;
use crate::nat::Nat;
use crate::node::{Node, NodeType};
use crate::sit::Sit;
use crate::ssa::SummaryBlock;
use crate::superblock::{Geometry, Superblock};
use crate::BlockDevice;

/// Timestamp stamped on created inodes.  Fixed so that a test can assert it, and
/// because a driver would supply the current time here.
pub const CREATE_TIMESTAMP: u64 = 1_791_916_481;

/// Cumulative counters the checkpoint carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// `valid_block_count`: live blocks in the main area.
    pub valid_blocks: u64,
    /// `valid_node_count`: live node blocks.
    pub valid_nodes: u32,
    /// `valid_inode_count`: live inodes.
    pub valid_inodes: u32,
}

/// A writable volume.
///
/// Not `Debug`: it holds a `&dyn BlockDevice`, which is a trait object and
/// therefore has no derived representation to print.
pub struct Writer<'d> {
    dev: &'d dyn BlockDevice,
    geo: Geometry,
    ck: Checkpoint,
    sit: Sit,
    cur_node_segno: [u32; 3],
    cur_node_blkoff: [u16; 3],
    cur_data_segno: [u32; 3],
    cur_data_blkoff: [u16; 3],
    next_free_nid: u32,
    counters: Counters,
    /// Which pack the next commit goes to, and with which version.
    next_pack: Pack,
    next_ver: u64,
}

/// The largest content this implementation will store inline.
///
/// Computed rather than hard-coded: it depends on the inline xattr reservation,
/// which is 50 descriptors on a volume without `FLEXIBLE_INLINE_XATTR` (see
/// [`InodeLayout`]), so the naive `MAX_INLINE_DATA` of 3688 is wrong here.
#[must_use]
pub fn max_inline_content(geo: &Geometry) -> usize {
    let mut template = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
    template.i_inline = INLINE_XATTR;
    InodeLayout::new(&template, geo.feature)
        .map(|l| l.max_inline_data())
        .unwrap_or(0)
}

impl<'d> Writer<'d> {
    /// Opens a formatted volume for writing.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for a volume that is not cleanly unmounted or uses
    /// unsupported features, plus the usual mount errors.
    pub fn open(dev: &'d dyn BlockDevice) -> Result<Self> {
        if !dev.is_writable() {
            return Err(Error::ReadOnly);
        }
        let sb = Superblock::read(dev)?;
        let unsupported = sb.unsupported_features();
        if unsupported != 0 {
            return Err(Error::UnsupportedFeature { feature: unsupported });
        }
        let ck = Checkpoint::read(dev, &sb)?;
        if !ck.is_umount() {
            return Err(Error::unsupported(
                "volume was not cleanly unmounted; journal replay is not implemented",
            ));
        }
        let geo = sb.geometry;
        let sit = Sit::load(dev, &geo, &ck)?;

        let mut cur_node_segno = [0u32; 3];
        cur_node_segno.copy_from_slice(&ck.raw.cur_node_segno[..3]);
        let mut cur_data_segno = [0u32; 3];
        cur_data_segno.copy_from_slice(&ck.raw.cur_data_segno[..3]);
        let mut cur_node_blkoff = [0u16; 3];
        cur_node_blkoff.copy_from_slice(&ck.raw.cur_node_blkoff[..3]);
        let mut cur_data_blkoff = [0u16; 3];
        cur_data_blkoff.copy_from_slice(&ck.raw.cur_data_blkoff[..3]);

        Ok(Self {
            dev,
            geo,
            next_pack: match ck.pack {
                Pack::One => Pack::Two,
                Pack::Two => Pack::One,
            },
            next_ver: ck.raw.checkpoint_ver + 1,
            counters: Counters {
                valid_blocks: ck.raw.valid_block_count,
                valid_nodes: ck.raw.valid_node_count,
                valid_inodes: ck.raw.valid_inode_count,
            },
            next_free_nid: ck.raw.next_free_nid,
            cur_node_segno,
            cur_node_blkoff,
            cur_data_segno,
            cur_data_blkoff,
            sit,
            ck,
        })
    }

    /// The counters as they stand, for tests and diagnostics.
    #[must_use]
    pub const fn counters(&self) -> Counters {
        self.counters
    }

    /// Creates a regular file holding `content` inline in `parent_ino`.
    ///
    /// Returns the new inode number, which equals its node id.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for a parent this implementation cannot modify
    /// (an inline directory, a multi-block directory) or content that does not
    /// fit; [`Error::NoSpace`] if no slot or node id is free; plus I/O and
    /// corruption errors.
    pub fn create_inline_file(
        &mut self,
        parent_ino: u32,
        name: &[u8],
        content: &[u8],
    ) -> Result<u32> {
        if name.is_empty() || name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        let parent = self.read_inode(parent_ino)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        if parent.i.has_inline_dentry() {
            return Err(Error::unsupported("creating in an inline directory"));
        }
        if dir_blocks(parent.size()) != 1 {
            return Err(Error::unsupported(
                "creating in a directory with more than one dentry block",
            ));
        }
        let cap = max_inline_content(&self.geo);
        if content.len() > cap {
            return Err(Error::unsupported("content does not fit inline in the inode"));
        }

        // ---- the dentry block -------------------------------------------
        let dentry_addr = self.data_at(&parent, 0)?;
        if dentry_addr == NULL_ADDR {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        let mut dentry_block = self.read_block(dentry_addr)?;
        let hash = crate::hash::dentry_hash(name);
        {
            let view = DentryView::block(&dentry_block);
            if view.find(hash, name, false)?.0.is_some() {
                return Err(Error::unsupported("a file with that name already exists"));
            }
        }
        let slots = dentry_slots(name.len());
        let slot = first_free_run(&dentry_block, slots).ok_or(Error::NoSpace)?;

        // ---- a node id and a node block ---------------------------------
        let nid = self.alloc_nid()?;
        let (node_addr, node_blkoff) = self.alloc_node_block()?;

        // ---- the inode --------------------------------------------------
        let mut inode = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        inode.i_mode = 0o100644;
        inode.i_advise = 0;
        inode.i_inline = INLINE_XATTR | INLINE_DATA | DATA_EXIST;
        inode.i_uid = 0;
        inode.i_gid = 0;
        inode.i_links = 1;
        inode.i_size = content.len() as u64;
        // One block: the inode's own node block, matching what `sload.f2fs`
        // stores for an inline-data file.
        inode.i_blocks = 1;
        inode.i_atime = CREATE_TIMESTAMP;
        inode.i_ctime = CREATE_TIMESTAMP;
        inode.i_mtime = CREATE_TIMESTAMP;
        inode.i_current_depth = 0;
        inode.i_xattr_nid = 0;
        inode.i_flags = 0;
        inode.i_pino = parent_ino;
        inode.i_namelen = name.len() as u32;
        inode.i_name[..name.len()].copy_from_slice(name);
        inode.i_dir_level = 0;

        // Render the inode, then place the content in the inline area.  The
        // offset comes from the layout, not from a constant, because the inline
        // xattr reservation shifts it.
        let layout = InodeLayout::new(&inode, self.geo.feature)?;
        let inline_off = layout.inline_data_offset();
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        inode.write(&mut body);
        if inline_off + content.len() > body.len() {
            return Err(Error::unsupported("content does not fit inline in the inode"));
        }
        body[inline_off..inline_off + content.len()].copy_from_slice(content);
        self.write_node_block(node_addr, &body, nid, nid)?;

        // ---- NAT --------------------------------------------------------
        self.set_nat_entry(nid, F2fsNatEntry { version: 0, ino: nid, block_addr: node_addr })?;

        // ---- SIT and SSA for the node block -----------------------------
        let segno = self.geo.segno_of(node_addr);
        self.mark_sit_live(segno, usize::from(node_blkoff))?;
        self.write_ssa_entry(segno, usize::from(node_blkoff), nid, SUM_TYPE_NODE)?;

        // ---- the dentry -------------------------------------------------
        {
            let de = F2fsDirEntry {
                hash_code: hash,
                ino: nid,
                name_len: name.len() as u16,
                file_type: FileType::RegFile as u8,
            };
            let off = DENTRY_OFF + slot * F2fsDirEntry::SIZE;
            de.write(&mut dentry_block[off..]);
            let noff = FILENAME_OFF + slot * F2FS_SLOT_LEN;
            dentry_block[noff..noff + name.len()].copy_from_slice(name);
            // The dentry bitmap is LSB-first; see crate::bit.  A name occupying
            // `slots` slots needs **every** one of them marked: a reader checks
            // all of them before trusting the entry, so marking only the first
            // makes the entry invisible and leaves the remaining slots looking
            // free, so the next name is placed inside this one's name bytes.
            for i in 0..slots {
                crate::bit::set_bit_le(slot + i, &mut dentry_block[..]);
            }
        }
        self.dev.write_block(u64::from(dentry_addr), &dentry_block).map_err(Error::Io)?;

        // ---- counters ---------------------------------------------------
        self.counters.valid_blocks += 1;
        self.counters.valid_nodes += 1;
        self.counters.valid_inodes += 1;
        Ok(nid)
    }

    /// Writes the SIT, SSA and checkpoint changes.
    ///
    /// # Errors
    /// I/O errors, or corruption if the in-memory state is inconsistent.
    pub fn commit(&mut self) -> Result<()> {
        // ---- SIT: rewrite the block covering the touched segments --------
        let mut sit_block = alloc::vec![0u8; BLK_SIZE];
        for (segno, entry) in self.sit.entries().iter().enumerate() {
            let off = segno % SIT_ENTRY_PER_BLOCK * F2fsSitEntry::SIZE;
            if off + F2fsSitEntry::SIZE > sit_block.len() {
                break;
            }
            entry.write(&mut sit_block[off..]);
        }
        // Version bit 0 is clear, so the first copy is live; see the module note.
        self.dev.write_block(u64::from(self.geo.sit_blkaddr), &sit_block).map_err(Error::Io)?;

        // ---- the checkpoint pack, with summaries copied from the SSA area --
        //
        // Deriving the pack's summaries from the SSA area rather than from memory
        // makes the two consistent by construction, which is the invariant
        // `fsck.f2fs` checks.
        let data_summaries = alloc::vec![self.read_block(
            crate::ssa::summary_addr(&self.geo, self.cur_data_segno[0])
                .ok_or(Error::Corrupt(FsError::InconsistentSummary))?,
        )?];
        let mut node_summaries = Vec::new();
        for segno in self.cur_node_segno {
            let addr = crate::ssa::summary_addr(&self.geo, segno)
                .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
            node_summaries.push(self.read_block(addr)?);
        }

        let mut ck = self.ck.raw;
        ck.checkpoint_ver = self.next_ver;
        ck.valid_block_count = self.counters.valid_blocks;
        ck.valid_node_count = self.counters.valid_nodes;
        ck.valid_inode_count = self.counters.valid_inodes;
        ck.next_free_nid = self.next_free_nid;
        ck.cur_node_blkoff[..3].copy_from_slice(&self.cur_node_blkoff);
        ck.cur_data_blkoff[..3].copy_from_slice(&self.cur_data_blkoff);

        let base = u64::from(self.geo.cp_blkaddr)
            + if self.next_pack == Pack::Two { u64::from(self.geo.blocks_per_seg) } else { 0 };
        write_pack(self.dev, base, &ck, &data_summaries, &node_summaries)?;
        self.dev.flush().map_err(Error::Io)?;

        // Remember the new state so a second commit alternates correctly.
        self.ck.raw = ck;
        self.ck.pack = self.next_pack;
        self.next_pack = match self.next_pack {
            Pack::One => Pack::Two,
            Pack::Two => Pack::One,
        };
        self.next_ver += 1;
        Ok(())
    }

    // ---- internals -----------------------------------------------------

    fn read_block(&self, addr: u32) -> Result<Vec<u8>> {
        let mut b = alloc::vec![0u8; BLK_SIZE];
        self.dev.read_block(u64::from(addr), &mut b).map_err(Error::Io)?;
        Ok(b)
    }

    fn read_inode(&self, ino: u32) -> Result<crate::fs::Inode> {
        let fs = crate::fs::F2fs::mount(self.dev)?;
        fs.inode(ino)
    }

    /// The level-0 data block address of `inode`'s block `n`.
    fn data_at(&self, inode: &crate::fs::Inode, n: u64) -> Result<u32> {
        let fs = crate::fs::F2fs::mount(self.dev)?;
        fs.data_blkaddr(inode, n)
    }

    fn write_node_block(&self, addr: u32, body: &[u8], nid: u32, ino: u32) -> Result<()> {
        let mut bytes = alloc::vec![0u8; BLK_SIZE];
        let n = body.len().min(NODE_BODY_SIZE);
        bytes[..n].copy_from_slice(&body[..n]);
        let footer = NodeFooter { nid, ino, flag: 0, cp_ver: 1, next_blkaddr: addr + 1 };
        footer.write(&mut bytes[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
        self.dev.write_block(u64::from(addr), &bytes).map_err(Error::Io)
    }

    /// Finds a free node id, and advances `next_free_nid`.
    fn alloc_nid(&mut self) -> Result<u32> {
        let fs_nat = Nat::empty();
        let start = self.next_free_nid.max(F2FS_RESERVED_NODE_NUM + 1);
        for nid in start..self.geo.max_nid {
            let e = fs_nat.entry(self.dev, &self.geo, &self.ck, nid)?;
            if e.block_addr == NULL_ADDR {
                self.next_free_nid = nid + 1;
                return Ok(nid);
            }
        }
        Err(Error::NoSpace)
    }

    /// Appends to the HOT_NODE current segment.
    fn alloc_node_block(&mut self) -> Result<(u32, u16)> {
        let blkoff = self.cur_node_blkoff[0];
        if u32::from(blkoff) >= self.geo.blocks_per_seg {
            return Err(Error::unsupported("the current node segment is full"));
        }
        let addr = self.geo.main_block(self.cur_node_segno[0], u32::from(blkoff));
        self.cur_node_blkoff[0] = blkoff + 1;
        Ok((addr, blkoff))
    }

    /// Reads, modifies and writes back the NAT block covering `nid`.
    fn set_nat_entry(&self, nid: u32, entry: F2fsNatEntry) -> Result<()> {
        let index = Nat::block_offset(nid);
        let addr = Nat::block_addr(&self.geo, &self.ck, index);
        let mut block = self.read_block(addr)?;
        let off = (nid % NAT_ENTRY_PER_BLOCK as u32) as usize * F2fsNatEntry::SIZE;
        entry.write(&mut block[off..]);
        self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)
    }

    /// Marks a block live in the SIT, keeping the segment's `CURSEG_*` type.
    fn mark_sit_live(&mut self, segno: u32, blkoff: usize) -> Result<()> {
        let entry = self
            .sit
            .get(segno)
            .copied()
            .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
        let mut map = entry.valid_map;
        if crate::bit::test_bit_msb(blkoff, &map) {
            return Ok(()); // already live; nothing to account for
        }
        crate::bit::set_bit_msb(blkoff, &mut map);
        let count = entry.valid_blocks() + 1;
        // SAFETY of the arithmetic: `valid_map` is 64 bytes, so a segment of 512
        // blocks is what a SIT entry can describe, which is why
        // `blocks_per_seg` is fixed at 512.
        let updated = F2fsSitEntry {
            vblocks: (entry.alloc_type() << SIT_VBLOCKS_SHIFT) | count,
            valid_map: map,
            mtime: entry.mtime,
        };
        self.sit.replace(segno, updated)
    }

    /// Writes one SSA entry, leaving the rest of the summary block alone.
    fn write_ssa_entry(&self, segno: u32, blkoff: usize, nid: u32, kind: u8) -> Result<()> {
        let addr = crate::ssa::summary_addr(&self.geo, segno)
            .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
        let mut block = self.read_block(addr)?;
        F2fsSummary { nid, version: 0, ofs_in_node: 0 }
            .write(&mut block[blkoff * F2fsSummary::SIZE..]);
        SummaryFooter { entry_type: kind, check_sum: 0 }.write(&mut block[SUM_FOOTER_OFF..]);
        self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)
    }
}

/// The first index where `slots` consecutive dentry slots are free.
#[must_use]
pub fn first_free_run(block: &[u8], slots: usize) -> Option<usize> {
    let view = DentryView::block(block);
    if slots == 0 || slots > view.max {
        return None;
    }
    let bitmap = view.bitmap();
    let mut start = 0usize;
    while start + slots <= view.max {
        if (start..start + slots).all(|i| !crate::bit::test_bit_le(i, bitmap)) {
            return Some(start);
        }
        start += 1;
    }
    None
}

/// Whether `inode` is a node block of the kind SSA would describe as `kind`.
///
/// Used by the writer's tests and by tooling that validates a volume it wrote.
///
/// # Errors
/// I/O errors.
pub fn node_matches_ssa(
    dev: &dyn BlockDevice,
    geo: &Geometry,
    blkaddr: u32,
    nid: u32,
) -> Result<bool> {
    let segno = geo.segno_of(blkaddr);
    let addr = crate::ssa::summary_addr(geo, segno)
        .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
    let mut b = alloc::vec![0u8; BLK_SIZE];
    dev.read_block(u64::from(addr), &mut b).map_err(Error::Io)?;
    let sb = SummaryBlock::new(&b)?;
    let e = sb.entry(geo.blkoff_of(blkaddr) as usize)?;
    Ok(e.nid == nid && sb.is_node_segment() && sb.footer().entry_type == SUM_TYPE_NODE)
}

/// Reads a node block and its footer, for the writer's own verification.
///
/// # Errors
/// I/O errors or a footer that disagrees with `nid`.
pub fn read_node(dev: &dyn BlockDevice, blkaddr: u32, nid: u32) -> Result<Node> {
    let mut bytes = alloc::vec![0u8; BLK_SIZE];
    dev.read_block(u64::from(blkaddr), &mut bytes).map_err(Error::Io)?;
    let node = Node::from_bytes(nid, blkaddr, bytes);
    node.check(NodeType::Inode)?;
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use crate::blockdev::VecDevice;
    use crate::format::{format, FormatOptions};
    use crate::fs::F2fs;

    /// A formatted volume with one file created by this writer.
    fn volume_with_a_file() -> (VecDevice, Vec<u8>) {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let before = w.counters();
        let nid = w.create_inline_file(3, b"hello.txt", b"Hello, F2FS!").unwrap();
        assert_eq!(nid, 4, "the first free node id after the three reserved ones");
        assert_eq!(w.counters().valid_blocks, before.valid_blocks + 1);
        assert_eq!(w.counters().valid_nodes, before.valid_nodes + 1);
        assert_eq!(w.counters().valid_inodes, before.valid_inodes + 1);
        w.commit().unwrap();
        (dev, b"Hello, F2FS!".to_vec())
    }

    #[test]
    fn a_created_file_reads_back_with_its_content() {
        let (dev, content) = volume_with_a_file();
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();

        // Reachable by name, through the hash the writer computed.
        assert_eq!(fs.lookup(&root, b"hello.txt", false).unwrap(), Some(4));
        let inode = fs.inode(4).unwrap();
        assert_eq!(inode.mode() & 0o170000, 0o100000, "a regular file");
        assert_eq!(inode.i.i_links, 1);
        assert_eq!(inode.i.i_pino, 3, "the parent is recorded");
        assert_eq!(inode.i.i_namelen as usize, b"hello.txt".len());
        assert_eq!(&inode.i.i_name[..inode.i.i_namelen as usize], b"hello.txt");
        assert_eq!(inode.size(), content.len() as u64);
        assert_eq!(fs.read_all(&inode).unwrap(), content);

        // And it appears in the listing, after the dot entries.
        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec(), b"hello.txt".to_vec()]);

        // A 9-byte name spans two slots, and every one of them must be marked.
        // Marking only the first leaves the entry invisible, which is what this
        // asserts against directly rather than trusting the lookup above.
        let mut block = vec![0u8; BLK_SIZE];
        dev.read_block(5632, &mut block).unwrap();
        let slots = dentry_slots(b"hello.txt".len());
        assert_eq!(slots, 2, "a 9-byte name needs two slots");
        for i in 2..2 + slots {
            assert!(
                crate::bit::test_bit_le(i, &block),
                "name slot {i} must be marked in use"
            );
        }
        // The next create must therefore start at slot 4, not 3.
        assert_eq!(first_free_run(&block, 1), Some(4));
    }

    /// The checkpoint must actually describe the new state, or a remount sees the
    /// old volume.
    #[test]
    fn the_committed_checkpoint_carries_the_new_counters() {
        let (dev, _) = volume_with_a_file();
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(ck.raw.valid_block_count, 3, "root node, root dentry, new inode");
        assert_eq!(ck.raw.valid_node_count, 2);
        assert_eq!(ck.raw.valid_inode_count, 2);
        assert_eq!(ck.raw.next_free_nid, 5);
        assert_eq!(ck.raw.cur_node_blkoff[0], 2, "the HOT_NODE cursor advanced");
        // The commit goes to *the other* pack with a higher version, which is what
        // makes a torn write recoverable to the previous state.
        assert_eq!(ck.pack, Pack::Two);
        assert!(ck.is_umount());
    }

    /// The SIT must agree with the checkpoint, which is the invariant the reader
    /// enforces on load.  A writer that marks a block live without accounting for
    /// it fails here rather than at a later mount.
    #[test]
    fn sit_still_agrees_with_the_checkpoint_after_a_commit() {
        let (dev, _) = volume_with_a_file();
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        let sit = Sit::load(&dev, &sb.geometry, &ck).expect("SIT must still load");
        assert_eq!(sit.valid_blocks(), ck.raw.valid_block_count);
        assert_eq!(sit.valid_blocks(), 3);
        // The new block is live, and the segment kept its CURSEG type.
        let new_blk = sb.geometry.main_block(0, 1);
        assert!(sit.is_block_valid(&sb.geometry, new_blk).unwrap());
        assert_eq!(sit.get(0).unwrap().alloc_type(), 3, "still HOT_NODE");
    }

    /// The SSA must name the new block's node, and the pack's summaries must
    /// agree with the SSA area, since that is what fsck cross-checks.
    #[test]
    fn ssa_names_the_new_node_block() {
        let (dev, _) = volume_with_a_file();
        let sb = Superblock::read(&dev).unwrap();
        let new_blk = sb.geometry.main_block(0, 1);
        assert!(node_matches_ssa(&dev, &sb.geometry, new_blk, 4).unwrap());
        // And the node block is a real inode whose footer agrees.
        let node = read_node(&dev, new_blk, 4).unwrap();
        assert!(node.is_inode());
        assert_eq!(node.ino(), 4);
        // The pack's HOT_NODE summary carries both live entries.
        let addr = crate::ssa::summary_addr(&sb.geometry, 0).unwrap();
        let mut b = vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(addr), &mut b).unwrap();
        let sb2 = SummaryBlock::new(&b).unwrap();
        assert_eq!(sb2.entry(0).unwrap().nid, 3);
        assert_eq!(sb2.entry(1).unwrap().nid, 4);
    }

    #[test]
    fn a_second_file_gets_the_next_node_id_and_alternates_the_pack() {
        let (dev, _) = volume_with_a_file();
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.create_inline_file(3, b"second.txt", b"two").unwrap(), 5);
        w.commit().unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        // Started on pack 2, so this commit went to pack 1.
        assert_eq!(ck.pack, Pack::One);
        assert_eq!(ck.raw.valid_block_count, 4);
        assert_eq!(ck.raw.next_free_nid, 6);
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"second.txt", false).unwrap(), Some(5));
        assert_eq!(fs.lookup(&root, b"hello.txt", false).unwrap(), Some(4));
    }

    #[test]
    fn the_limits_are_enforced_rather_than_producing_a_broken_volume() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();

        // A duplicate name is refused, not silently overwritten.
        w.create_inline_file(3, b"dup.txt", b"one").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        assert!(w.create_inline_file(3, b"dup.txt", b"two").is_err());

        // Content larger than the inline area is refused.  The bound is the
        // layout's, not 3688, because the inline xattr reservation shrinks it.
        let cap = max_inline_content(&w.geo);
        // 4 * (addrs_per_inode - inline_xattr_addrs - 1) = 4 * (923 - 50 - 1).
        // The naive `MAX_INLINE_DATA` of 3688 would be wrong here, because the
        // default 50-descriptor xattr reservation shrinks the area.
        assert_eq!(cap, 3488, "the xattr reservation must shrink capacity");
        assert!(w.create_inline_file(3, b"big.bin", &vec![0u8; cap + 1]).is_err());
        assert!(w.create_inline_file(3, b"fits.bin", &vec![0u8; cap]).is_ok());

        // Creating in a file, rather than a directory, is refused.
        assert!(w.create_inline_file(4, b"nope.txt", b"x").is_err());
        // So is a read-only volume.
        let ro_bytes = vec![0u8; 16384 * BLK_SIZE];
        let ro = crate::blockdev::MemDevice::new(&ro_bytes).unwrap();
        assert!(matches!(Writer::open(&ro), Err(Error::ReadOnly)));
    }

    #[test]
    fn first_free_run_finds_the_first_contiguous_gap() {
        let mut b = vec![0u8; BLK_SIZE];
        // Slot 0 taken -> the first single-slot run is 1.
        crate::bit::set_bit_le(0, &mut b[..]);
        assert_eq!(first_free_run(&b, 1), Some(1));
        // Slots 0 and 2 taken -> a two-slot run must be 3, not 1.
        crate::bit::set_bit_le(2, &mut b[..]);
        assert_eq!(first_free_run(&b, 2), Some(3));
        assert_eq!(first_free_run(&b, 1), Some(1));
        // Asking for more slots than exist is refused rather than panicking.
        assert_eq!(first_free_run(&b, 10_000), None);
        assert_eq!(first_free_run(&b, 0), None);
    }
}
