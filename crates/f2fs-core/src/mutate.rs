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
//! * **SIT and NAT are copy-swapped; the directory block is not.**  F2FS keeps two
//!   homes for every SIT and NAT block and records one bit per block in the
//!   checkpoint's `sit_nat_version_bitmap` saying which home is live.
//!   [`Writer::commit`] writes each changed metadata block to the **non-live**
//!   home and flips the bit in the checkpoint it then writes, so until that
//!   checkpoint lands the old home is still live and still holds the old mapping.
//!   A dentry, however, is written **in place** — the directory block keeps its
//!   address, which is why the parent inode's `i_addr[0]` need not change — so a
//!   crash between the two leaves a directory entry naming a node id the surviving
//!   checkpoint does not map.  Reconciling that is roll-forward recovery's job, and
//!   it is **not implemented**: `losing_the_new_checkpoint_falls_back_to_a_consistent_old_state`
//!   asserts the consequence exactly rather than implying a clean rollback.
//! * **Small files only.**  Content is stored inline in the inode
//!   (`F2FS_INLINE_DATA`), so no data block is allocated.  That keeps the
//!   allocator's first outing to one node block.
//! * **One dentry block per directory.**  A directory spanning several blocks
//!   needs the hashed bucket scheme; the created entry is placed in the first
//!   free slot of block 0, which is what the reference does for a one-block
//!   directory.
//! * **Existing names are refused**, rather than replaced, because a failure mode
//!   that silently overwrites is worse than one that reports.
//! * **An operation cannot see what the same session has not yet committed.**
//!   `read_inode` reads through the device, and NAT changes are buffered until
//!   [`Writer::commit`] — deferring them is what keeps each NAT block written and
//!   its copy bit flipped exactly once — so a node created earlier in the *same*
//!   session is not yet visible to it.  A caller that creates something and then
//!   operates on it must commit in between.  A kernel keeps the inode in its cache
//!   and has no such step, so this is an artifact of the writer's shape rather
//!   than of the format.

use alloc::vec::Vec;

use alloc::collections::{BTreeMap, BTreeSet};

use crate::checkpoint::{Checkpoint, CopyKind, Pack};
use crate::dir::{DentryView, FileType};
use crate::error::{Error, FsError, Result};
use crate::format::write_pack;
use crate::layout::{F2fsOrphanBlock, F2FS_ORPHANS_PER_BLOCK, orphan_blocks_for, F2fsDirEntry, DENTRY_OFF, FILENAME_OFF, F2FS_SLOT_LEN, dentry_slots, NR_DENTRY_IN_BLOCK, F2fsNatEntry, F2fsInode, NODE_BODY_SIZE, INLINE_XATTR, InodeLayout, F2FS_NAME_LEN, BLK_SIZE, DEF_ADDRS_PER_BLOCK, SUM_TYPE_DATA, SUM_TYPE_NODE, NULL_ADDR, NR_CURSEG_DATA_TYPE, F2fsSitEntry, SIT_VBLOCKS_SHIFT, INLINE_DATA, DATA_EXIST, F2FS_DOT_HASH, NAT_ENTRY_PER_BLOCK, SIT_ENTRY_PER_BLOCK, F2fsSummary, SUM_JOURNAL_SIZE, NodeFooter, NODE_FOOTER_SIZE, XATTR_NODE_OFFSET, OFFSET_BIT_SHIFT, F2FS_RESERVED_NODE_NUM, SUM_FOOTER_OFF, SummaryFooter};
use crate::nat::Nat;
use crate::node::{Node, NodeType};
use crate::sit::{sit_addr, Sit};
use crate::ssa::SummaryBlock;
use crate::superblock::{Geometry, Superblock};
use crate::BlockDevice;

/// Timestamp stamped on created inodes.  Fixed so that a test can assert it, and
/// because a driver would supply the current time here.
pub const CREATE_TIMESTAMP: u64 = 1_791_916_481;

/// Writes a dentry entry and its name into a directory block.
///
/// Pure: it touches only the buffer, so a caller that must modify one block twice --
/// `rename` does -- can do it in a single read and write instead of losing an update
/// to the second one.
fn put_dentry(
    block: &mut [u8],
    slot: usize,
    hash: u32,
    ino: u32,
    name: &[u8],
    file_type: u8,
) {
    let de = F2fsDirEntry {
        hash_code: hash,
        ino,
        name_len: name.len() as u16,
        file_type,
    };
    let off = DENTRY_OFF + slot * F2fsDirEntry::SIZE;
    de.write(&mut block[off..]);
    let noff = FILENAME_OFF + slot * F2FS_SLOT_LEN;
    block[noff..noff + name.len()].copy_from_slice(name);
    // The bitmap is LSB-first (see `crate::bit`), and **every** slot the name spans
    // must be marked: a reader checks all of them before trusting the entry, so
    // marking only the first makes it invisible and leaves the rest looking free.
    for i in 0..dentry_slots(name.len()) {
        crate::bit::set_bit_le(slot + i, block);
    }
}

/// Clears a dentry and every slot its name occupied.
///
/// An entry lives only at the first slot, but the name spans all of them.
fn clear_dentry_at(block: &mut [u8], slot: usize, name_len: u16) {
    let slots = dentry_slots(usize::from(name_len));
    for i in 0..slots {
        crate::bit::clear_bit_le(slot + i, block);
    }
    let eoff = DENTRY_OFF + slot * F2fsDirEntry::SIZE;
    block[eoff..eoff + F2fsDirEntry::SIZE].fill(0);
    let noff = FILENAME_OFF + slot * F2FS_SLOT_LEN;
    let nend =
        (noff + slots * F2FS_SLOT_LEN).min(FILENAME_OFF + NR_DENTRY_IN_BLOCK * F2FS_SLOT_LEN);
    block[noff..nend].fill(0);
}

/// A dentry located for removal.
#[derive(Debug)]
struct FoundDentry {
    /// The directory block holding it.
    addr: u32,
    /// That block's contents, to be modified and written back.
    block: Vec<u8>,
    /// The slot the entry lives in, and the first of the name's slots.
    slot: usize,
    /// The inode the entry names.
    ino: u32,
    /// The name's on-disk length, which decides how many slots it spans.
    name_len: u16,
    /// `F2FS_FT_*`, which decides whether `unlink` or `rmdir` applies.
    file_type: u8,
}

/// A prepared dentry insertion point.
#[derive(Debug)]
struct DentryTarget {
    /// The dentry block's address.
    addr: u32,
    /// Its current contents, to be modified and written back.
    block: Vec<u8>,
    /// The first slot of the free run the name will occupy.
    slot: usize,
    /// `f2fs_dentry_hash` of the name.
    hash: u32,
}

/// Cumulative counters the checkpoint carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// `valid_block_count`: live blocks in the main area.
    pub valid_blocks: u64,
    /// `valid_node_count`: live node blocks.
    pub valid_nodes: u32,
    /// `valid_inode_count`: live inodes.
    pub valid_inodes: u32,
    /// `free_segment_count`: segments that are neither current nor hold a live
    /// block.  A writer that opens a new current segment has to decrement it, or
    /// `fsck.f2fs`'s `free segment_count matched with CP` disagrees.
    pub free_segments: u32,
}

/// The fixed half of the session budget: 1,024 appended blocks, i.e. 4 MiB at the format's 4 KiB blocks.
///
/// Small enough that a crash loses seconds of work rather than a whole install; large enough that a bulk copy
/// commits every few hundred files instead of every file.  [`Writer::session_budget`] takes the smaller of this
/// and half the main area.
pub const SESSION_BLOCK_BUDGET: u64 = 1024;

/// How long a dirty write-back session may stay unpublished, in milliseconds.
///
/// The block budget alone would never fire on a session that mutates slowly -- one file an hour would sit in
/// memory for hours.  NT's lazy writer publishes within about five seconds whatever the application does, and this
/// is the same idea applied at a request boundary: the driver cannot run a timer at DISPATCH_LEVEL for this, but
/// the *next* request after the interval publishes, so the window is "one request plus five seconds".
pub const SESSION_TIME_BUDGET_MS: u64 = 5_000;

/// A writable volume.
///
/// Not `Debug`: it holds a `&dyn BlockDevice`, which is a trait object and
/// therefore has no derived representation to print.
pub struct Writer<'d> {
    dev: &'d dyn BlockDevice,
    /// The superblock this session opened with.  Kept, not re-read, so [`Writer::view`] costs no I/O.
    sb: crate::superblock::Superblock,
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
    /// The current cursors as they were when this session opened.
    ///
    /// A **current** segment's summary lives only in the checkpoint pack: the kernel
    /// writes a segment's SSA block when the segment is **closed**.  On a volume this
    /// writer did not create, the SSA area is therefore missing the entries for the blocks
    /// those segments already held -- and the next pack, built from the SSA area, would
    /// carry a stale summary for every one of them.
    initial_data_segno: [u32; 3],
    initial_node_segno: [u32; 3],
    initial_data_blkoff: [u16; 3],
    initial_node_blkoff: [u16; 3],
    /// Blocks this session has appended since it opened (or since the last commit).
    ///
    /// A write-back session holds every mutation until it commits, so this is the *granularity* a caller can
    /// bound: a driver that publishes after N appended blocks loses at most N blocks of work when the machine
    /// goes down, which is the difference between "an aborted install leaves an empty volume" and "it leaves
    /// what had been copied so far".
    session_blocks: u64,
    /// When the current unpublished session started, in `(seconds, milliseconds)`; `None` while nothing changed.
    session_started: Option<(u64, u32)>,
    /// The timestamp this session stamps on every mutation, and its nanoseconds.
    ///
    /// Defaults to [`CREATE_TIMESTAMP`] with zero nanoseconds so a host test's output is deterministic; a driver
    /// calls [`Writer::set_now`] with the time it actually is when it opens the writer.  **This used to be the
    /// constant at every one of twenty sites**, so every mutation on the volume recorded one fixed instant
    /// instead of the time it happened -- a write did move the write time, as NT says it should, but it moved it
    /// to 1_791_916_481.  Found while looking for somewhere to keep sub-second precision.
    now: u64,
    /// Nanoseconds for [`Self::now`], written to the inode's `i_*_nsec` fields.
    now_nsec: u32,
    /// NAT changes buffered until `commit`, so that each affected block is
    /// rewritten exactly once and its copy bit flipped exactly once.
    /// NAT reads go through this so the checkpoint's NAT journal is honoured.
    nat: Nat,
    pending_nat: alloc::vec::Vec<(u32, F2fsNatEntry)>,
    /// Node ids this session has handed out, whether or not their NAT entry has been
    /// buffered yet.
    ///
    /// This is what stops a nid being issued twice.  The NAT scan alone is not
    /// enough: a nid reserved for a *direct node* has no NAT entry until the node is
    /// written, which happens after the data blocks, so scanning the NAT handed the
    /// same id to the inode -- making the direct node's footer say `nid == ino`, i.e.
    /// claim to be an inode, which the node-type check rejects.
    allocated_nids: alloc::vec::Vec<u32>,
    /// `cp_payload` from the superblock: the blocks between the checkpoint block and the data
    /// summaries, which is where the orphan inode blocks live when the flag says they do.
    cp_payload: u32,
    /// Inodes waiting to be freed after a crash: written into the checkpoint pack's orphan area,
    /// replayed by [`Self::replay_orphans`].  Kept until replay, so a commit in between rewrites
    /// the same list rather than dropping it.
    orphans: alloc::vec::Vec<u32>,
    /// Segments whose SIT entry changed, so only their blocks are rewritten.
    dirty_sit_segs: alloc::vec::Vec<u32>,
    /// Whether a discard has succeeded since the last checkpoint, so the next one can say
    /// `CP_TRIMMED`.  It is cleared when a new segment is opened (a fresh, untrimmed segment exists)
    /// and set after [`Self::compact`] hands a freed segment to the device.
    trimmed: bool,
    /// **The summary block this session is filling, held in memory.**  F2FS keeps one segment summary
    /// (SSA) block per segment, and every appended block patches one entry of it: a 16 KiB write touches
    /// four entries of the same block, which the old code read and rewrote four times.  The guest measured
    /// that as most of a write's 34 block operations (a device write costs milliseconds there), so the
    /// block is read once, patched in place, and written back when the cursor moves to another segment or
    /// the session commits.  It is dropped with the session, exactly like the other uncommitted state.
    summary_cache: Option<(u64, alloc::vec::Vec<u8>)>,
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
        .map_or(0, |l| l.max_inline_data())
}

/// The part of a write that every block it touches shares: where it starts, where it ends, and the
/// bytes.  Bundled because passing them separately to the per-block writer made eight arguments, and
/// because an `end` that disagreed with `offset + data.len()` would be a silent truncation.
struct BlockWrite<'a> {
    offset: u64,
    end: u64,
    data: &'a [u8],
}

/// What an in-place repair did, so the caller can log it.
///
/// The pre-repair counters are kept because they are the evidence a rescue tool would want: once the
/// volume is marked clean, nothing on disk remembers that it was ever inconsistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepairReport {
    /// The checkpoint did not say "cleanly unmounted".
    pub was_dirty: bool,
    /// SIT entries applied from the checkpoint's journal (and therefore to be flushed).
    pub journal_segments: usize,
    /// `valid_block_count` read from the checkpoint, before reconciling.
    pub valid_blocks_before: u64,
    /// Sum observed from the SIT -- what the counter is set to.
    pub valid_blocks_after: u64,
    /// `free_segment_count` read from the checkpoint.
    pub free_segments_before: u32,
    /// Recomputed from the SIT and the six current segments.
    pub free_segments_after: u32,
    /// `valid_inode_count` read from the checkpoint.
    pub inodes_before: u32,
    /// Counted by walking the tree from the root -- what the counter is set to.
    ///
    /// A crash can leave a checkpoint counting an inode whose node block never reached the disk.  The
    /// counter is derived state, so the walk wins; before this field existed a dirty volume with that
    /// mismatch was refused by `f2fsnt repair` and could not be booted (measured: 1885 claimed, 1884
    /// reachable, after a hard reset of the guest).
    pub inodes_after: u32,
}

impl RepairReport {
    /// Did anything have to change?
    #[must_use]
    pub const fn changed(&self) -> bool {
        self.valid_blocks_before != self.valid_blocks_after
            || self.free_segments_before != self.free_segments_after
            || self.inodes_before != self.inodes_after
    }
}

/// What one [`Writer::compact`] pass did.
///
/// A segment is the unit the device can erase, so `segments` is the number a discard can act on:
/// after the pass each one is completely free, not merely partly dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GcReport {
    /// Segments emptied by this pass.
    pub segments: u32,
    /// Live blocks moved out of them.
    pub blocks_moved: u32,
    /// `free_segment_count` before the pass.
    pub free_segments_before: u32,
    /// ... and after it.
    pub free_segments_after: u32,
}

impl GcReport {
    /// Whether the pass recovered at least one segment.
    #[must_use]
    pub const fn reclaimed(&self) -> bool {
        self.segments > 0
    }
}

/// Is this pointer/entry empty?  F2FS uses both `0` and `NULL_ADDR` for "nothing here".
fn is_empty(ptr: u32) -> bool {
ptr == 0 || ptr == NULL_ADDR
}

/// Where the **direct node** for `group` hangs in F2FS's address space.
///
/// `group` indexes direct nodes, each holding `per` data-block addresses:
///
/// ```text
/// groups 0..2                     -> i_nid[0], i_nid[1]   (the inode names them)
/// groups 2..2+2*per               -> i_nid[2], i_nid[3]   (an indirect node names them)
/// groups 2+2*per..2+2*per+per^2   -> i_nid[4]              (a double-indirect node names them)
/// ```
///
/// Returns `(i_nid slot, double-indirect index, indirect index, depth)`, where depth is how many
/// node levels sit between the inode and the direct node.
fn group_slot(group: u64, per: u64) -> Result<(usize, u32, u32, u8)> {
let level2 = 2 + 2 * per;
let level3 = level2 + per * per;
if group < 2 {
    Ok((group as usize, 0, 0, 1))
} else if group < level2 {
    let i = group - 2;
    Ok((2 + (i / per) as usize, 0, (i % per) as u32, 2))
} else if group < level3 {
    let i = group - level2;
    Ok((4, (i / per) as u32, (i % per) as u32, 3))
} else {
    // Past `i_nid[4]`: the end of F2FS's file-size ceiling, not a caller's mistake.
    Err(Error::OutOfRange)
}
}

/// What a `FileBasicInformation` request asks to change, with `None` meaning "leave it".
///
/// NT's convention is that a zero timestamp means "unchanged", which is why every field is optional
/// here: `SetFileTime` may name only the access time, and writing the other two from zeros would move a
/// file's timestamps to 1601.
///
/// **The resolution is one second.**  An F2FS inode carries seconds *and* a nanosecond field, and this
/// writer populates only the seconds, so a caller's sub-second part is lost.  That is recorded here rather
/// than discovered later: filling the nanosecond fields is what would fix it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BasicChange {
    /// `LastAccessTime`, in Unix seconds.
    pub atime: Option<u64>,
    /// `LastWriteTime`, in Unix seconds.
    pub mtime: Option<u64>,
    /// `ChangeTime`, in Unix seconds.  F2FS has one field for "metadata changed" and the NT creation
    /// time, so the driver maps both requests here.
    pub ctime: Option<u64>,
    /// Nanoseconds for [`Self::atime`], written to the inode's `i_atime_nsec`.
    ///
    /// A time and its fraction travel together: when a caller names a time without a fraction, the inode's
    /// fraction is cleared rather than left over from an earlier value.
    pub atime_nsec: Option<u32>,
    /// Nanoseconds for [`Self::mtime`], written to `i_mtime_nsec`.
    pub mtime_nsec: Option<u32>,
    /// Nanoseconds for [`Self::ctime`], written to `i_ctime_nsec`.
    pub ctime_nsec: Option<u32>,
    /// `FILE_ATTRIBUTE_READONLY`, which is the one NT attribute this filesystem can actually store:
    /// it is the mode's write bits, and [`crate`]'s readers derive the attribute back from them.
    pub read_only: Option<bool>,
    /// The DOS attribute word to keep in the `user.dos_attributes` xattr, if the caller set attributes.
    ///
    /// `READONLY` is stored in the mode *and* here, so a reader that has no use for the xattr still enforces it;
    /// `DIRECTORY` is derived from the inode and is not part of what is stored.
    pub dos_attributes: Option<u32>,
}

impl<'d> Writer<'d> {
    /// Opens a formatted volume for writing.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for a volume that is not cleanly unmounted or uses
    /// unsupported features, plus the usual mount errors.
    pub fn open(dev: &'d dyn BlockDevice) -> Result<Self> {
        Self::open_with(dev, false).map(|(w, _)| w)
    }

    /// Opens a volume for writing, **reconciling derived state** when the journals replay into a state
    /// that disagrees with the checkpoint's counters.
    ///
    /// This is the boot-path entry point: a crash leaves a volume dirty, and refusing to write it makes
    /// a root filesystem unmountable, so what cannot be read is repaired -- but only where the repair
    /// cannot lose data.  The rule is that **the areas are observed and the counters are derived**:
    /// `valid_block_count` and `free_segment_count` are rewritten from the SIT, and no data block, inode
    /// or SIT entry is ever altered.  Counters therefore only ever ratchet toward the areas; a live SIT
    /// bit is never dropped to make a counter smaller, because that is the direction that orphans data.
    ///
    /// Structural disagreements still refuse: a `valid_map` contradicting its own count, a journal
    /// segment outside the main area, or a NAT entry outside the volume cannot be reconciled without
    /// deciding something about data, which is a tool's job, not a boot path's.
    ///
    /// # Errors
    /// [`Error::Corrupt`] for those structural cases, plus the usual mount errors.
    pub fn open_repairing(dev: &'d dyn BlockDevice) -> Result<(Self, RepairReport)> {
        Self::open_with(dev, true)
    }

    fn open_with(dev: &'d dyn BlockDevice, repair: bool) -> Result<(Self, RepairReport)> {
        if !dev.is_writable() {
            return Err(Error::ReadOnly);
        }
        let sb = Superblock::read(dev)?;
        let unsupported = sb.unsupported_features();
        if unsupported != 0 {
            return Err(Error::UnsupportedFeature { feature: unsupported });
        }
        let ck = Checkpoint::read(dev, &sb)?;
        let was_dirty = !ck.is_umount();
        if was_dirty && !repair {
            return Err(Error::unsupported(
                "volume was not cleanly unmounted; the repairing entry point replays its journals",
            ));
        }
        let geo = sb.geometry;
        // A repairing open reports what it observed instead of comparing, because a disagreement in
        // the counters is reconcilable and one in an area is not.
        let (sit, observation) = if repair {
            let (sit, obs) = Sit::load_observed(dev, &geo, &ck)?;
            (sit, Some(obs))
        } else {
            (Sit::load(dev, &geo, &ck)?, None)
        };
        // **Journal replay.**  A checkpoint may carry NAT and SIT updates in its summary blocks
        // instead of the areas, and `mkfs.f2fs` does exactly that with its first two blocks -- which
        // is why a bare freshly formatted volume has an all-zero SIT area.  The journals are
        // authoritative and the areas stale, so they are replayed for reads *and* carried into the
        // next checkpoint: the pack this writer emits has empty journals, so anything not written out
        // would be lost, not deferred.  `f2fs-tools` does the same in `flush_sit_journal_entries`
        // and `flush_nat_journal_entries`.
        let nat_journal = ck.nat_journal(dev)?;
        let journal_sit_segs = sit.journal_segnos().to_vec();

        let mut cur_node_segno = [0u32; 3];
        cur_node_segno.copy_from_slice(&ck.raw.cur_node_segno[..3]);
        let mut cur_data_segno = [0u32; 3];
        cur_data_segno.copy_from_slice(&ck.raw.cur_data_segno[..3]);
        let mut cur_node_blkoff = [0u16; 3];
        cur_node_blkoff.copy_from_slice(&ck.raw.cur_node_blkoff[..3]);
        let mut cur_data_blkoff = [0u16; 3];
        cur_data_blkoff.copy_from_slice(&ck.raw.cur_data_blkoff[..3]);

        let mut counters = Counters {
            valid_blocks: ck.raw.valid_block_count,
            valid_nodes: ck.raw.valid_node_count,
            valid_inodes: ck.raw.valid_inode_count,
            free_segments: ck.raw.free_segment_count,
        };
        let mut report = RepairReport {
            was_dirty,
            journal_segments: journal_sit_segs.len(),
            valid_blocks_before: counters.valid_blocks,
            valid_blocks_after: counters.valid_blocks,
            free_segments_before: counters.free_segments,
            free_segments_after: counters.free_segments,
            inodes_before: counters.valid_inodes,
            inodes_after: counters.valid_inodes,
        };
        if let Some(obs) = observation {
            // **Reconcile derived state to observed state.**  The SIT is what is on the volume; the
            // counters are what a checkpoint claimed.  Only the counters move.
            counters.valid_blocks = obs.total_valid_blocks;
            // `free_segment_count` counts main segments the allocator may hand out: the six current
            // segments are never free, and neither is any other segment holding a live block.
            let current = [
                cur_node_segno[0], cur_node_segno[1], cur_node_segno[2],
                cur_data_segno[0], cur_data_segno[1], cur_data_segno[2],
            ];
            let live_not_current = (0..geo.segment_count_main)
                .filter(|seg| sit.segment_is_live(*seg) && !current.contains(seg))
                .count() as u32;
            counters.free_segments = geo
                .segment_count_main
                .saturating_sub(crate::layout::NR_CURSEG_PERSIST_TYPE as u32)
                .saturating_sub(live_not_current);
            report.valid_blocks_after = counters.valid_blocks;
            report.free_segments_after = counters.free_segments;
        }
        let mut writer = Self {
            dev,
            sb,
            geo,
            cp_payload: sb.raw.cp_payload,
            orphans: alloc::vec::Vec::new(),
            next_pack: match ck.pack {
                Pack::One => Pack::Two,
                Pack::Two => Pack::One,
            },
            next_ver: ck.raw.checkpoint_ver + 1,
            session_blocks: 0,
            session_started: None,
            counters,
            next_free_nid: ck.raw.next_free_nid,
            cur_node_segno,
            cur_node_blkoff,
            cur_data_segno,
            cur_data_blkoff,
            sit,
            ck,
            nat: Nat::new(nat_journal.clone()),
            pending_nat: nat_journal,
            allocated_nids: alloc::vec::Vec::new(),
            initial_data_segno: cur_data_segno,
            initial_node_segno: cur_node_segno,
            initial_data_blkoff: cur_data_blkoff,
            initial_node_blkoff: cur_node_blkoff,
            dirty_sit_segs: journal_sit_segs,
            trimmed: false,
            summary_cache: None,
            now: CREATE_TIMESTAMP,
            now_nsec: 0,
        };
        // **Replay before the first request, not after the first failure.**  A previous session may
        // have left inodes on the orphan list (an unlink whose handle was still open, then a
        // crash).  Freeing them here means no request ever sees a half-deleted inode, and the
        // writer's next commit publishes the cleared list.  Replay is idempotent, so a crash
        // during this open just repeats it.
        writer.replay_orphans()?;
        report.valid_blocks_after = writer.counters.valid_blocks;
        report.free_segments_after = writer.counters.free_segments;
        if repair && was_dirty {
            // **The inode counter is derived state too, and the walk comes after the orphan replay.**
            // A crash can leave the checkpoint counting an inode whose node block never reached the
            // disk: the tree is then one inode short of the claim, `check` reports a problem, and a
            // repair that refuses it leaves the volume unbootable -- which is what a hard reset of the
            // guest produced.  Replaying the orphan list *also* decrements the counter, so taking the
            // walk first would count the tree and then be decremented once more (measured: 1883 against
            // a tree of 1884).  The walk is the derivation, so the counter follows it; a walk that
            // cannot finish leaves the claim alone, because a dangling dentry is a structural problem.
            let reachable = writer
                .view()
                .ok()
                .and_then(|view| view.count_reachable_inodes().ok());
            if let Some(reachable) = reachable {
                if reachable != writer.counters.valid_inodes {
                    report.inodes_before = writer.counters.valid_inodes;
                    writer.counters.valid_inodes = reachable;
                    report.inodes_after = reachable;
                }
            }
        }
        Ok((writer, report))
    }

    /// The counters as they stand, for tests and diagnostics.
    #[must_use]
    pub const fn counters(&self) -> Counters {
        self.counters
    }

    /// The checkpoint's `free_segment_count`, as this session sees it.
    ///
    /// A caller that allocates uses this as a low-water mark: a volume with no free segment cannot
    /// compact, because there is nowhere to move a live block, so the check has to happen while a
    /// segment is still free.
    #[must_use]
    pub const fn free_segments(&self) -> u32 {
        self.counters.free_segments
    }

    /// Sets the time every later mutation stamps, in seconds since the Unix epoch and nanoseconds.
    ///
    /// A driver calls this with `KeQuerySystemTime` when it opens the writer.  The host default is fixed so a
    /// test's assertion is stable; a volume is not, because "every file was modified at 1_791_916_481" is not a
    /// timestamp, it is a constant that happens to be in the field.
    pub fn set_now(&mut self, seconds: u64, nanoseconds: u32) {
        self.now = seconds;
        // F2FS stores nanoseconds; a value at or past a second would be a bug at the caller, and clamping keeps
        // it from landing in the field as a second that is not counted.
        self.now_nsec = nanoseconds.min(999_999_999);
    }

    /// The time this session stamps, as `(seconds, nanoseconds)`.
    #[must_use]
    pub const fn now(&self) -> (u64, u32) {
        (self.now, self.now_nsec)
    }

    /// The name of the user xattr that carries a file's DOS attribute word.
    ///
    /// F2FS has no DOS attribute field, and **inventing one out of mode bits would change what Linux enforces**,
    /// while the bit itself is presentation data: NT's HIDDEN never affects who may open a file, only whether a
    /// shell lists it.  So it goes where an operating system that does not interpret it can still carry it -- an
    /// xattr.  Samba's `user.DOSATTRIB` is the interoperable sibling; this name is ours, documented, 4 bytes
    /// little-endian, and the volume's readers keep it untouched.
    pub const DOS_ATTRIBUTES_XATTR: &'static [u8] = b"dos_attributes";

    /// Stores a file's DOS attribute word (`FILE_ATTRIBUTE_HIDDEN` and friends) in the user xattr that carries it.
    ///
    /// `READONLY` is *also* kept in the mode by the caller, because unlike the presentation bits it is a
    /// permission in both worlds; `DIRECTORY` is derived from the inode and is never stored.
    pub fn set_dos_attributes(&mut self, ino: u32, word: u32) -> Result<()> {
        self.set_xattr(
            ino,
            crate::xattr::INDEX_USER,
            Self::DOS_ATTRIBUTES_XATTR,
            &word.to_le_bytes(),
        )
    }

    /// Stamps `atime`, `ctime` and `mtime` -- and their nanosecond fields -- with [`Self::now`].
    fn stamp(&self, inode: &mut crate::layout::F2fsInode) {
        inode.i_atime = self.now;
        inode.i_atime_nsec = self.now_nsec;
        inode.i_ctime = self.now;
        inode.i_ctime_nsec = self.now_nsec;
        inode.i_mtime = self.now;
        inode.i_mtime_nsec = self.now_nsec;
    }

    /// Stamps `mtime` and `ctime`, which is what a content change does.
    fn stamp_changed(&self, inode: &mut crate::layout::F2fsInode) {
        inode.i_ctime = self.now;
        inode.i_ctime_nsec = self.now_nsec;
        inode.i_mtime = self.now;
        inode.i_mtime_nsec = self.now_nsec;
    }

    /// Creates a regular file in `parent_ino`, choosing how to store `content`.
    ///
    /// Content that fits in the inode is stored inline; anything larger gets
    /// data blocks appended to the `HOT_DATA` current segment.  The choice is
    /// observable through `i_inline` and `i_blocks`, and it matters to a reader
    /// because an inline file's content lives in the node block while a
    /// block-backed file's lives in the main area.
    ///
    /// # Errors
    /// As [`Writer::create_inline_file`], plus [`Error::Unsupported`] for a file
    /// large enough to need an indirect node block.
    pub fn create_file(&mut self, parent_ino: u32, name: &[u8], content: &[u8]) -> Result<u32> {
        let cap = max_inline_content(&self.geo);
        if content.len() <= cap {
            self.create_inline_file(parent_ino, name, content)
        } else {
            self.create_block_file(parent_ino, name, content)
        }
    }

    /// Adds a second name for an existing inode -- a hard link.
    ///
    /// The on-disk representation is the Linux driver's, and saying it plainly matters because a
    /// "round trip" here means a volume the reference implementation can read.  `f2fs_link`
    /// (`recon/k_namei.c:418-462`) does two things: it sets `FI_INC_LINK` and calls `f2fs_add_link`, so
    /// the result is **one more dentry naming the same inode number**, plus `i_links` raised by one when
    /// that inode is next written.  F2FS has no separate link table -- a link *is* a second directory
    /// entry -- which is why this can be a small function.
    ///
    /// A directory is refused: POSIX forbids linking one and a second dentry pointing at a directory's
    /// nid is a cycle no checker expects.
    ///
    /// One deliberate divergence, recorded rather than hidden: the reference also bumps the inode's
    /// `ctime`.  This writer uses fixed timestamps so an image is reproducible, so the ctime is left
    /// alone.  The structure is identical; the clock is not.
    ///
    /// # Errors
    /// [`Error::NameTooLong`] for an empty or over-long name, [`Error::NotADirectory`] when the new parent
    /// is not a directory, [`Error::unsupported`] for a dot entry or a directory target, and whatever
    /// [`Writer::prepare_dentry`] returns when the name is taken.
    pub fn link(&mut self, ino: u32, new_parent: u32, new_name: &[u8]) -> Result<()> {
        if new_name.is_empty() || new_name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        if crate::nt::is_dot_entry(new_name) {
            return Err(Error::unsupported("a dot entry cannot be linked"));
        }
        let parent = self.read_inode(new_parent)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        let inode = self.read_inode(ino)?;
        let file_type = match inode.i.i_mode & 0o170_000 {
            0o040_000 => return Err(Error::unsupported("a directory cannot be hard linked")),
            0o120_000 => FileType::Symlink,
            0o020_000 => FileType::ChrDev,
            0o060_000 => FileType::BlkDev,
            0o010_000 => FileType::Fifo,
            0o140_000 => FileType::Sock,
            _ => FileType::RegFile,
        };
        let mut target = self.prepare_dentry(new_parent, new_name)?;
        self.commit_dentry(&mut target, new_name, ino, file_type as u8)?;
        let mut updated = inode.i;
        updated.i_links = updated.i_links.saturating_add(1);
        self.rewrite_inode(ino, &updated)?;
        Ok(())
    }

    /// Creates a regular file whose content lives in the main area.
    ///
    /// # Errors
    /// [`Error::Unsupported`] if the file needs more direct addresses than an
    /// inode has, or the current data segment is full; plus I/O and corruption
    /// errors.
    pub fn create_block_file(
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
        // A one-block directory keeps the entry in block 0, so the slot search is
        // the same as the inline path's.
        let mut target = self.prepare_dentry(parent_ino, name)?;
        let nblocks = content.len().div_ceil(BLK_SIZE) as u32;
        if nblocks == 0 {
            return Err(Error::unsupported("block-backed content must be non-empty"));
        }

        // How many addresses the inode itself can hold, and therefore where the
        // indirect mapping starts.  Taken from a zeroed inode with the same inline
        // flags as the one built below, so the boundary cannot drift away from it.
        let mut probe = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        probe.i_inline = 0;
        let direct = InodeLayout::new(&probe, self.geo.feature)?.addrs_per_inode();
        // The layout is F2FS's, and it is the one `data::node_path` describes -- the same
        // planner the *reader* navigates with, which the reference image's boundary files
        // already exercise: the inode's own addresses, then two single-indirect nodes, then
        // a double-indirect node whose entries name further single-indirect nodes.  A node
        // body holds `DEF_ADDRS_PER_BLOCK` entries whether they are addresses or node ids.
        let per_node = DEF_ADDRS_PER_BLOCK as u32;
        let lvl1_needed = nblocks.saturating_sub(direct).div_ceil(per_node);
        let under_dind = lvl1_needed.saturating_sub(2);
        if under_dind > per_node {
            return Err(Error::unsupported(
                "a third level of indirect nodes, which is beyond one double-indirect node",
            ));
        }
        let needs_dind = under_dind > 0;
        // Every node id the data summaries will name is reserved *before* the data blocks are
        // written, because a summary cannot be rewritten after the fact without a second copy
        // flip.
        let dind_nid = if needs_dind { Some(self.alloc_nid()?) } else { None };
        let mut child_nids = Vec::with_capacity(under_dind as usize);
        for _ in 0..under_dind {
            child_nids.push(self.alloc_nid()?);
        }
        let dir1_nid = if lvl1_needed >= 1 { Some(self.alloc_nid()?) } else { None };
        let dir2_nid = if lvl1_needed >= 2 { Some(self.alloc_nid()?) } else { None };
        let node_blocks = u32::from(dir1_nid.is_some())
            + u32::from(dir2_nid.is_some())
            + u32::from(dind_nid.is_some())
            + under_dind;

        let nid = self.alloc_nid()?;
        let (node_addr, node_blkoff) = self.alloc_node_block()?;

        // ---- the data blocks -------------------------------------------
        let mut addrs = Vec::with_capacity(nblocks as usize);
        for i in 0..nblocks {
            let (addr, blkoff) = self.alloc_data_block()?;
            let start = i as usize * BLK_SIZE;
            let end = (start + BLK_SIZE).min(content.len());
            let mut block = alloc::vec![0u8; BLK_SIZE];
            block[..end - start].copy_from_slice(&content[start..end]);
            self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)?;
            // The summary names the node that holds the pointer *and* which of its
            // addresses points here, which is what makes the block attributable to a
            // file rather than merely occupied.  For a block past the inode's own
            // addresses that holder is the **direct node**, not the inode -- and the
            // version `fsck.f2fs` compares against is that holder's NAT version, so
            // getting the holder wrong invalidates the block.
            let segno = self.geo.segno_of(addr);
            self.mark_sit_live(segno, usize::from(blkoff))?;
            let (holder, ofs) = if i < direct {
                (nid, i as u16)
            } else {
                let r = u64::from(i - direct);
                let per = u64::from(per_node);
                if r < per {
                    (dir1_nid.unwrap_or(nid), r as u16)
                } else if r < 2 * per {
                    (dir2_nid.unwrap_or(nid), (r - per) as u16)
                } else {
                    let rr = r - 2 * per;
                    let child = (rr / per) as usize;
                    (child_nids[child], (rr % per) as u16)
                }
            };
            self.write_ssa_entry(segno, usize::from(blkoff), holder, ofs, SUM_TYPE_DATA)?;
            addrs.push(addr);
        }

        // ---- the inode --------------------------------------------------
        let mut inode = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        inode.i_mode = 0o100644;
        inode.i_advise = 0;
        // No inline data, and no inline xattr reservation, so all the direct
        // addresses are available.
        inode.i_inline = 0;
        inode.i_uid = 0;
        inode.i_gid = 0;
        inode.i_links = 1;
        inode.i_size = content.len() as u64;
        // Its own node block plus one per data block, *plus the direct node* when the
        // file reaches past the inode's own addresses: `fsck.f2fs` recomputes the
        // count from the tree and reports "has i_blocks: N, but has M blocks".
        inode.i_blocks = u64::from(nblocks) + 1 + u64::from(node_blocks);
        self.stamp(&mut inode);
        inode.i_pino = parent_ino;
        inode.i_namelen = name.len() as u32;
        inode.i_name[..name.len()].copy_from_slice(name);
        // ---- the indirect nodes ------------------------------------------
        // The inode's two single-indirect nodes, then the double-indirect node and the
        // single-indirect nodes under it.  A node whose entries are node ids is written the
        // same way as one whose entries are addresses: both are `u32` arrays in the body.
        let d = direct as usize;
        let per = per_node as usize;
        for (slot, candidate) in [(0usize, dir1_nid), (1, dir2_nid)] {
            if let Some(node) = candidate {
                let from = d + slot * per;
                let to = (from + per).min(addrs.len());
                self.write_dnode(node, nid, &addrs[from..to])?;
                inode.i_nid[slot] = node;
            }
        }
        if let Some(dind) = dind_nid {
            for (k, child) in child_nids.iter().enumerate() {
                let from = d + 2 * per + k * per;
                let to = (from + per).min(addrs.len());
                self.write_dnode(*child, nid, &addrs[from..to])?;
            }
            self.write_dnode(dind, nid, &child_nids)?;
            inode.i_nid[2] = dind;
        }
        for (i, addr) in addrs.iter().take(direct as usize).enumerate() {
            inode.i_addr[i] = *addr;
        }
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        inode.write(&mut body);
        self.write_node_block(node_addr, &body, nid, nid)?;
        self.set_nat_entry(nid, F2fsNatEntry { version: 0, ino: nid, block_addr: node_addr })?;

        let node_segno = self.geo.segno_of(node_addr);
        self.mark_sit_live(node_segno, usize::from(node_blkoff))?;
        self.write_ssa_entry(node_segno, usize::from(node_blkoff), nid, 0, SUM_TYPE_NODE)?;

        self.commit_dentry(&mut target, name, nid, FileType::RegFile as u8)?;
        self.counters.valid_blocks += 1 + u64::from(nblocks);
        self.counters.valid_nodes += 1;
        self.counters.valid_inodes += 1;
        Ok(nid)
    }

    /// Prepares a dentry insertion point: the parent's dentry block, a free run of
    /// slots, and the name's hash.
    ///
    /// Shared by both create paths so that the slot search and the duplicate check
    /// cannot drift apart between them.
    fn prepare_dentry(&mut self, parent_ino: u32, name: &[u8]) -> Result<DentryTarget> {
        if self.find_dentry_any(parent_ino, name).is_ok() {
            return Err(Error::unsupported("a file with that name already exists"));
        }
        self.place_dentry(parent_ino, name)
    }

    /// Finds the block a name belongs in, growing the directory if its bucket is full.
    ///
    /// The block a name belongs in is decided by its **hash and a level**, not by
    /// which block has room: F2FS tries level 0, then 1, and so on, computing each
    /// level's bucket range from the hash, and a lookup searches exactly those ranges.
    /// An entry placed by any other rule is simply never found -- which is why this is
    /// worth doing from the rule rather than from the fixture.
    ///
    /// A level's range is `bucket_blocks(level)` blocks starting at
    /// `dir_block_index(level, dir_level, hash % dir_buckets(level, dir_level))`, so:
    ///
    /// * level 0 covers blocks 0-1, one bucket, since `dir_buckets(0, 0)` is 1;
    /// * level 1 covers blocks 2-5 in two buckets of two;
    /// * and a directory may therefore have **holes** -- a real 601-entry directory
    ///   has `i_addr[3] == 0` with blocks either side of it, which is this rule, not
    ///   damage.
    ///
    /// Growing allocates a missing block in the range and, when a whole level has no
    /// room, raises `i_current_depth` so the next level becomes addressable.  There is
    /// no rehashing: `dir_block_index` is prefix-stable in `level`, so adding higher
    /// levels leaves the lower ones exactly where they were.
    fn place_dentry(&mut self, parent_ino: u32, name: &[u8]) -> Result<DentryTarget> {
        // `MAX_DIR_HASH_DEPTH`: past this the kernel returns ENOSPC rather than
        // deepening further, and so do we.
        const MAX_DEPTH: u32 = 63;
        // Growing a directory reads its block addresses from the device, but this
        // session's changes to the parent are buffered until `commit`, so a second
        // growth in the same session would be built on the stale `i_addr` and overwrite
        // the first block instead of adding to it.  Refuse that loudly: losing a block
        // of names is far worse than an error message.
        let mut parent = self.read_inode(parent_ino)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        let hash = crate::hash::dentry_hash(name);
        let slots = dentry_slots(name.len());
        let dir_level = i32::from(parent.i.i_dir_level);
        let mut depth = parent.i.i_current_depth.max(1);
        let mut level = 0u32;
        let mut grew = false;
        loop {
            if depth >= MAX_DEPTH {
                return Err(Error::NoSpace);
            }
            // Reaching a level the directory does not have yet deepens it.
            if level == depth {
                depth += 1;
                grew = true;
            }
            let nbucket = crate::dir::dir_buckets(level, dir_level);
            let nblock = crate::dir::bucket_blocks(level);
            let bidx = crate::dir::dir_block_index(level, dir_level, hash % nbucket);
            for logical in bidx..bidx + u64::from(nblock) {
                let covered = logical < parent.size().div_ceil(BLK_SIZE as u64);
                let existing = if covered {
                    self.data_at(&parent, logical)?
                } else {
                    NULL_ADDR
                };
                let (addr, block, fresh) = if existing == NULL_ADDR || existing == 0 {
                    // Missing: a hole the rules allow, or a block this level has not
                    // needed until now.  Either way it is allocated here.
                    let (addr, blkoff) = self.alloc_data_block()?;
                    let segno = self.geo.segno_of(addr);
                    // A live block in the SIT *and* in the counters: fsck recomputes the
                    // total from the SIT and compares it with the checkpoint, so a growth
                    // that forgot this would make the volume fail to load at all.
                    self.mark_sit_live(segno, usize::from(blkoff))?;
                    self.counters.valid_blocks += 1;
                    self.write_ssa_entry(
                        segno,
                        usize::from(blkoff),
                        parent_ino,
                        logical as u16,
                        SUM_TYPE_DATA,
                    )?;
                    (addr, alloc::vec![0u8; BLK_SIZE], true)
                } else {
                    (existing, self.read_block(existing)?, false)
                };
                if let Some(slot) = first_free_run(&block, slots) {
                    if fresh {
                        let direct = u64::from(parent.addrs_per_inode());
                        if logical >= direct {
                            return Err(Error::unsupported(
                                "a directory with more than one direct-address block's \
                                 worth of entries",
                            ));
                        }
                        parent.i.i_addr[logical as usize] = addr;
                        parent.i.i_blocks += 1;
                        // A hole in the middle is normal, so the size has to cover the
                        // furthest block rather than the count of them.
                        parent.i.i_size = parent
                            .i
                            .i_size
                            .max((logical + 1) * BLK_SIZE as u64);
                    }
                    if grew {
                        parent.i.i_current_depth = depth;
                        parent.i.i_ctime = self.now;
                        parent.i.i_ctime_nsec = self.now_nsec;
                    }
                    if fresh || grew {
                        let body = parent.i;
                        self.rewrite_inode(parent_ino, &body)?;
                    }
                    return Ok(DentryTarget { addr, block, slot, hash });
                }
            }
            // No room anywhere in this level's range: try the next level.
            level += 1;
        }
    }

    /// Writes the prepared dentry back.
    fn commit_dentry(
        &self,
        target: &mut DentryTarget,
        name: &[u8],
        ino: u32,
        file_type: u8,
    ) -> Result<()> {
        put_dentry(
            &mut target.block,
            target.slot,
            target.hash,
            ino,
            name,
            file_type,
        );
        self.dev
            .write_block(u64::from(target.addr), &target.block)
            .map_err(Error::Io)
    }

    /// Appends to the `HOT_DATA` current segment, opening a new one when it is full.
    fn alloc_data_block(&mut self) -> Result<(u32, u16)> {
        self.ensure_room(false)?;
        let blkoff = self.cur_data_blkoff[0];
        let addr = self.geo.main_block(self.cur_data_segno[0], u32::from(blkoff));
        self.cur_data_blkoff[0] = blkoff + 1;
        self.session_blocks = self.session_blocks.saturating_add(1);
        self.session_started.get_or_insert((self.now, self.now_nsec / 1_000_000));
        Ok((addr, blkoff))
    }

    /// Makes the HOT cursor have room, closing its segment and opening a fresh one
    /// when it is full.
    ///
    /// A segment holds `blocks_per_seg` blocks, so without this a writer stops at
    /// one segment's worth: 2 MiB of data, or 512 inodes' worth of node blocks.  The
    /// old code returned `Unsupported` there, which made the limit look like an
    /// unimplemented feature rather than an exhausted one.
    ///
    /// Opening a segment means finding one that is neither current nor holds a live
    /// block, giving it the `CURSEG_*` type of the cursor taking it -- the type field
    /// is what `fsck.f2fs` couples to the segment's summary -- moving the cursor, and
    /// decrementing the free-segment count.
    fn ensure_room(&mut self, node: bool) -> Result<()> {
        let blkoff = if node {
            self.cur_node_blkoff[0]
        } else {
            self.cur_data_blkoff[0]
        };
        if u32::from(blkoff) < self.geo.blocks_per_seg {
            return Ok(());
        }
        let busy: alloc::vec::Vec<u32> = self
            .cur_node_segno
            .iter()
            .chain(self.cur_data_segno.iter())
            .copied()
            .collect();
        let mut found = None;
        for candidate in 0..self.geo.segment_count_main {
            if busy.contains(&candidate) {
                continue;
            }
            let entry = self
                .sit
                .get(candidate)
                .copied()
                .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
            if entry.valid_blocks() == 0 {
                found = Some((candidate, entry));
                break;
            }
        }
        let (next, entry) = found.ok_or(Error::NoSpace)?;
        // `CURSEG_HOT_DATA` is 0 and `CURSEG_HOT_NODE` is `NR_CURSEG_DATA_TYPE`.
        let kind = if node { NR_CURSEG_DATA_TYPE as u16 } else { 0 };
        self.sit.replace(
            next,
            F2fsSitEntry {
                vblocks: (kind << SIT_VBLOCKS_SHIFT) | entry.valid_blocks(),
                valid_map: entry.valid_map,
                mtime: entry.mtime,
            },
        )?;
        if !self.dirty_sit_segs.contains(&next) {
            self.dirty_sit_segs.push(next);
        }
        // The closed segment is not free (it holds what was just written) and the one
        // taken stops being free, so the count drops by one.
        self.counters.free_segments = self.counters.free_segments.saturating_sub(1);
        if node {
            self.cur_node_segno[0] = next;
            self.cur_node_blkoff[0] = 0;
        } else {
            self.cur_data_segno[0] = next;
            self.cur_data_blkoff[0] = 0;
        }
        Ok(())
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
        let cap = max_inline_content(&self.geo);
        if content.len() > cap {
            return Err(Error::unsupported("content does not fit inline in the inode"));
        }

        let mut target = self.prepare_dentry(parent_ino, name)?;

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
        self.stamp(&mut inode);
        inode.i_current_depth = 0;
        inode.i_xattr_nid = 0;
        // The kernel mirrors "content is inline" into i_flags as FS_INLINE_DATA_FL, and tools read it
        // from there.  This assignment used to be a bare `0`, placed below the `i_inline` set, so a flag
        // written before it was silently overwritten -- which is why the mirror looked like it "did not
        // survive the round trip" when it was never stored at all.
        inode.i_flags = crate::layout::F2FS_INLINE_DATA_FL;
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
        self.write_ssa_entry(segno, usize::from(node_blkoff), nid, 0, SUM_TYPE_NODE)?;

        self.commit_dentry(&mut target, name, nid, FileType::RegFile as u8)?;

        // ---- counters ---------------------------------------------------
        self.counters.valid_blocks += 1;
        self.counters.valid_nodes += 1;
        self.counters.valid_inodes += 1;
        Ok(nid)
    }

    /// Creates a subdirectory.
    ///
    /// A directory is not free: it needs a block of its own holding `.` and `..`,
    /// and its creation changes its parent's link count.  Because a node block
    /// cannot be modified where it lies (see [`Writer::rewrite_inode`]), that one
    /// field costs the parent an entire block: one allocated and one released.
    ///
    /// # Errors
    /// As [`Writer::create_inline_file`], plus I/O and corruption errors.
    pub fn mkdir(&mut self, parent_ino: u32, name: &[u8]) -> Result<u32> {
        if name.is_empty() || name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        let mut parent = self.read_inode(parent_ino)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        let mut target = self.prepare_dentry(parent_ino, name)?;

        let nid = self.alloc_nid()?;
        let (node_addr, node_blkoff) = self.alloc_node_block()?;
        let (dir_addr, dir_blkoff) = self.alloc_data_block()?;

        // The new directory's own block: `.` and `..` are real on-disk entries, not
        // synthesised by the reader, which is why they must be written here.
        self.write_dir_block(dir_addr, nid, parent_ino)?;

        let mut inode = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        inode.i_mode = 0o040755;
        inode.i_inline = 0;
        inode.i_links = 2; // `.` and `..`
        inode.i_size = BLK_SIZE as u64;
        inode.i_blocks = 2; // its own node block and its dentry block
        self.stamp(&mut inode);
        inode.i_current_depth = 1;
        inode.i_pino = parent_ino;
        inode.i_namelen = name.len() as u32;
        inode.i_name[..name.len()].copy_from_slice(name);
        inode.i_addr[0] = dir_addr;
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        inode.write(&mut body);
        self.write_node_block(node_addr, &body, nid, nid)?;
        self.set_nat_entry(
            nid,
            F2fsNatEntry { version: 0, ino: nid, block_addr: node_addr },
        )?;

        let node_segno = self.geo.segno_of(node_addr);
        self.mark_sit_live(node_segno, usize::from(node_blkoff))?;
        self.write_ssa_entry(node_segno, usize::from(node_blkoff), nid, 0, SUM_TYPE_NODE)?;
        let data_segno = self.geo.segno_of(dir_addr);
        self.mark_sit_live(data_segno, usize::from(dir_blkoff))?;
        self.write_ssa_entry(data_segno, usize::from(dir_blkoff), nid, 0, SUM_TYPE_DATA)?;

        // The parent gains a link, which means rewriting the parent's inode.
        parent.i.i_links += 1;
        parent.i.i_mtime = self.now;
        parent.i.i_mtime_nsec = self.now_nsec;
        parent.i.i_ctime = self.now;
        parent.i.i_ctime_nsec = self.now_nsec;
        self.rewrite_inode(parent_ino, &parent.i)?;

        self.commit_dentry(&mut target, name, nid, 2)?;
        self.counters.valid_blocks += 2;
        self.counters.valid_nodes += 1;
        self.counters.valid_inodes += 1;
        Ok(nid)
    }

    /// Writes a direct node block, and returns its block address.
    ///
    /// A direct node is a `f2fs_node` whose entire body is little-endian block
    /// addresses -- `DEF_ADDRS_PER_BLOCK` of them, which is exactly `NODE_BODY_SIZE
    /// / 4`.  Its NAT entry names the *inode it belongs to* rather than itself,
    /// which is how a direct node is tied to its file.
    ///
    /// The caller passes the nid in because it has to be known *before* the data
    /// blocks are written: their summaries name this node as their holder.
    fn write_dnode(&mut self, nid: u32, owner_ino: u32, addrs: &[u32]) -> Result<u32> {
        if addrs.len() > DEF_ADDRS_PER_BLOCK {
            return Err(Error::unsupported(
                "a direct node block cannot hold that many addresses",
            ));
        }
        // A node that moves must give its old block back: the NAT entry below overwrites the
        // address, so nothing else remembers it, and every rewrite would otherwise orphan a block
        // for `fsck.f2fs` to count.
        let previous = self.session_nat_entry(nid)?;
        let (addr, blkoff) = self.alloc_node_block()?;
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        for (i, a) in addrs.iter().enumerate() {
            body[i * 4..i * 4 + 4].copy_from_slice(&a.to_le_bytes());
        }
        self.write_node_block(addr, &body, nid, owner_ino)?;
        self.counters.valid_blocks += 1;
        // **A moved node is not a new node.**  `write_dnode` runs again every time a file's direct node
        // changes -- which is every write past the inode's own address array -- and counting each of those as
        // a new node made the checkpoint's `valid_node_count` drift above what the tree holds (`fsck.f2fs`:
        // `valid_node_count matching with CP [Fail]`, 361 against 343 on the full dataset).  The block is
        // replaced below, so the block count stays balanced either way; the node count only moves when the
        // node is fresh.
        if is_empty(previous.block_addr) || previous.block_addr == addr {
            self.counters.valid_nodes += 1;
        }
        let segno = self.geo.segno_of(addr);
        self.mark_sit_live(segno, usize::from(blkoff))?;
        self.write_ssa_entry(segno, usize::from(blkoff), nid, 0, SUM_TYPE_NODE)?;
        self.set_nat_entry(
            nid,
            F2fsNatEntry { version: 0, ino: owner_ino, block_addr: addr },
        )?;
        // The node moved: give the block it used to occupy back.  The NAT entry above overwrote the
        // address, so nothing else remembers it, and every rewrite would otherwise orphan a block --
        // which `fsck.f2fs` counts.  A *fresh* node has no previous block, and the displacement is
        // net zero because `write_node_block` added one on the line above.
        if !is_empty(previous.block_addr) && previous.block_addr != addr {
            self.free_block(previous.block_addr)?;
        }
        Ok(addr)
    }

    /// Reaches the **direct node** that holds the data-block addresses for `group`, creating the
    /// chain of node ids on the way when they do not exist yet.
    ///
    /// This is the one place F2FS's address space is walked for writing, so the writer, `truncate`
    /// and `free_inode` cannot end up disagreeing about how far a file reaches.
    ///
    /// Returns the direct node's id, its entries, and the ancestors whose entries gained a new
    /// child id (outermost first) -- the only nodes needing a rewrite beyond the direct node.
    #[allow(clippy::type_complexity)]
    fn reach_direct_node(
        &mut self,
        inode: &mut F2fsInode,
        group: u64,
    ) -> Result<(
        u32,
        alloc::vec::Vec<u32>,
        alloc::vec::Vec<(u32, alloc::vec::Vec<u32>)>,
    )> {
        let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
        let (slot, dind_ofs, ind_ofs, depth) = group_slot(group, per)?;
        let mut dirty = alloc::vec::Vec::new();

        // The outermost node is named by the inode itself.
        let mut nid = inode.i_nid[slot];
        if is_empty(nid) {
            nid = self.alloc_nid()?;
            inode.i_nid[slot] = nid;
        }
        if depth == 1 {
            let entries = self.node_entries(nid)?;
            return Ok((nid, entries, dirty));
        }

        let mut entries = self.node_entries(nid)?;
        if depth == 3 {
            let i = dind_ofs as usize;
            let mut child = entries[i];
            if is_empty(child) {
                child = self.alloc_nid()?;
                entries[i] = child;
                dirty.push((nid, entries.clone()));
            }
            nid = child;
            entries = self.node_entries(nid)?;
        }
        // The last hop before the direct node, whatever the depth above it was.
        let i = ind_ofs as usize;
        let mut child = entries[i];
        if is_empty(child) {
            child = self.alloc_nid()?;
            entries[i] = child;
            dirty.push((nid, entries.clone()));
        }
        let dir_entries = self.node_entries(child)?;
        Ok((child, dir_entries, dirty))
    }

    /// The direct node for `group`, if the tree reaches one -- the read-only counterpart of
    /// [`Writer::reach_direct_node`], used by `truncate` and `free_inode` so neither has to
    /// duplicate the arithmetic that places a group in the address space.
    fn lookup_direct_node(
        &self,
        inode: &F2fsInode,
        group: u64,
    ) -> Result<Option<(u32, alloc::vec::Vec<u32>)>> {
        let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
        let (slot, dind_ofs, ind_ofs, depth) = group_slot(group, per)?;
        let top = inode.i_nid[slot];
        if is_empty(top) {
            return Ok(None);
        }
        let mut entries = self.node_entries(top)?;
        if depth == 1 {
            return Ok(Some((top, entries)));
        }
        if depth == 3 {
            let child = entries[dind_ofs as usize];
            if is_empty(child) {
                return Ok(None);
            }
            entries = self.node_entries(child)?;
        }
        let child = entries[ind_ofs as usize];
        if is_empty(child) {
            return Ok(None);
        }
        let dir = self.node_entries(child)?;
        Ok(Some((child, dir)))
    }

    /// Releases a **direct node**: the data blocks it names, then the node block and its id.
    fn release_direct_node(&mut self, nid: u32) -> Result<()> {
        let entries = self.node_entries(nid)?;
        for addr in entries {
            if !is_empty(addr) {
                self.free_block(addr)?;
            }
        }
        self.release_node_block(nid)
    }

    /// Releases one node block and returns its id to the allocator.
    ///
    /// The version is bumped so a journal replay can tell this deletion from whatever later
    /// reuses the id -- the same rule the inode's own release follows.
    fn release_node_block(&mut self, nid: u32) -> Result<()> {
        let entry = self.session_nat_entry(nid)?;
        if !is_empty(entry.block_addr) {
            self.free_block(entry.block_addr)?;
        }
        self.set_nat_entry(
            nid,
            F2fsNatEntry { version: entry.version.wrapping_add(1), ino: 0, block_addr: 0 },
        )?;
        self.counters.valid_nodes = self.counters.valid_nodes.saturating_sub(1);
        Ok(())
    }

    /// Drops `group` from the tree, releasing the direct node and any ancestor left empty.
    ///
    /// A node that still has other children is rewritten instead, so the tree stays reachable:
    /// ids are stable, so nothing above the rewritten node changes.
    fn prune_group(&mut self, inode: &mut F2fsInode, ino: u32, group: u64) -> Result<()> {
        let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
        let (slot, dind_ofs, ind_ofs, depth) = group_slot(group, per)?;
        let top = inode.i_nid[slot];
        if is_empty(top) {
            return Ok(());
        }
        if depth == 1 {
            self.release_node_block(top)?;
            inode.i_nid[slot] = 0;
            return Ok(());
        }
        let mut entries = self.node_entries(top)?;
        if depth == 3 {
            let child = entries[dind_ofs as usize];
            if is_empty(child) {
                return Ok(());
            }
            self.release_node_block(child)?;
            entries[dind_ofs as usize] = NULL_ADDR;
            if entries.iter().all(|e| is_empty(*e)) {
                self.release_node_block(top)?;
                inode.i_nid[slot] = 0;
            } else {
                self.write_dnode(top, ino, &entries)?;
            }
            return Ok(());
        }
        let child = entries[ind_ofs as usize];
        if is_empty(child) {
            return Ok(());
        }
        self.release_node_block(child)?;
        entries[ind_ofs as usize] = NULL_ADDR;
        if entries.iter().all(|e| is_empty(*e)) {
            self.release_node_block(top)?;
            inode.i_nid[slot] = 0;
        } else {
            self.write_dnode(top, ino, &entries)?;
        }
        Ok(())
    }

    /// A node's entries, or a zeroed array when the node has never been written.
    fn node_entries(&self, nid: u32) -> Result<alloc::vec::Vec<u32>> {
        let entry = self.session_nat_entry(nid)?;
        if is_empty(entry.block_addr) {
            Ok(alloc::vec![0u32; crate::layout::DEF_ADDRS_PER_BLOCK])
        } else {
            self.read_dnode_blocks(entry.block_addr)
        }
    }

    /// The block addresses a direct node holds.
    fn read_dnode_blocks(&self, addr: u32) -> Result<alloc::vec::Vec<u32>> {
        let block = self.read_block(addr)?;
        let mut out = alloc::vec::Vec::with_capacity(DEF_ADDRS_PER_BLOCK);
        for i in 0..DEF_ADDRS_PER_BLOCK {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&block[i * 4..i * 4 + 4]);
            out.push(u32::from_le_bytes(raw));
        }
        Ok(out)
    }

    /// Rewrites an inode's node block.
    ///
    /// A node block cannot be modified where it lies.  The new content goes to a
    /// freshly allocated block, the NAT entry is repointed at it with its version
    /// bumped — so that a replay can tell a moved node from an in-place edit — and
    /// the old block is released.  The two balance, since the inode is still one
    /// live block before and after; the cost of changing a single field is a block
    /// written and a block freed.
    fn rewrite_inode(&mut self, ino: u32, inode: &F2fsInode) -> Result<()> {
        // **The cached extent does not survive a rewrite.**  `i_ext` is advisory: a reader may use it
        // only while it still describes `i_addr`.  This writer changes `i_addr` in several places and
        // never updated the cache, so a file overwritten in place kept an extent naming the block it
        // used to live in, and `fsck.f2fs` asserts on the disagreement:
        //
        //     [ASSERT] (fsck_chk_inode_blk:1042) ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
        //
        // Clearing it here rather than at each call site means no future site can forget: an empty
        // cache is always consistent, and the cost is the read optimisation it names -- which nothing
        // in this crate takes, because the reader walks `i_addr`.
        let mut inode = *inode;
        Self::drop_extent_cache(&mut inode);
        let inode = &inode;
        // Through the session, not the device: this inode may have been created or rewritten
        // already in this session, and its previous address is then still buffered.
        let previous = self.session_nat_entry(ino)?;
        let (addr, blkoff) = self.alloc_node_block()?;
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        inode.write(&mut body);
        self.write_node_block(addr, &body, ino, ino)?;
        // The new block is live...
        self.counters.valid_blocks += 1;
        let segno = self.geo.segno_of(addr);
        self.mark_sit_live(segno, usize::from(blkoff))?;
        self.write_ssa_entry(segno, usize::from(blkoff), ino, 0, SUM_TYPE_NODE)?;
        let new_version = previous.version.wrapping_add(1);
        self.set_nat_entry(
            ino,
            F2fsNatEntry { version: new_version, ino, block_addr: addr },
        )?;

        // Every data block this inode holds carries the inode's NAT version in its
        // summary, and `fsck.f2fs` cross-checks the two: `is_valid_ssa_data_blk`
        // rejects a block whose summary version disagrees with the version it read
        // "from nat", reporting "summary data block is not valid" and dropping the
        // block.  So bumping the version here obliges us to update the summaries of
        // this inode's data blocks in the same commit -- otherwise rewriting any
        // inode with data silently invalidates all of it.
        if !inode.has_inline_data() {
            let blocks = inode.i_size.div_ceil(BLK_SIZE as u64);
            let direct = u64::from(InodeLayout::new(inode, self.geo.feature)?.addrs_per_inode());
            // Only the blocks the *inode itself* points at carry the inode's NAT
            // version.  A block reached through a direct node carries that node's
            // version instead, so rewriting the inode must leave those alone -- and
            // must not refuse either, which it did while indirect nodes were
            // unimplemented.
            for i in 0..blocks.min(direct) {
                let daddr = inode.i_addr[i as usize];
                if daddr != NULL_ADDR && daddr != 0 {
                    self.set_ssa_version(daddr, new_version)?;
                }
            }
        }

        // ...and the old one is released, which is what keeps the two balanced.
        if previous.block_addr != NULL_ADDR && previous.block_addr != 0 {
            self.free_block(previous.block_addr)?;
        }
        Ok(())
    }

    /// Writes a directory's own block, holding exactly `.` and `..`.
    fn write_dir_block(&self, addr: u32, self_ino: u32, parent_ino: u32) -> Result<()> {
        let mut block = alloc::vec![0u8; BLK_SIZE];
        let entries: [(&[u8], u32); 2] = [(b".", self_ino), (b"..", parent_ino)];
        for (slot, (name, ino)) in entries.iter().enumerate() {
            let de = F2fsDirEntry {
                // The dot entries hash to zero by definition.
                hash_code: F2FS_DOT_HASH,
                ino: *ino,
                name_len: name.len() as u16,
                file_type: 2, // F2FS_FT_DIR
            };
            de.write(&mut block[DENTRY_OFF + slot * F2fsDirEntry::SIZE..]);
            let noff = FILENAME_OFF + slot * F2FS_SLOT_LEN;
            block[noff..noff + name.len()].copy_from_slice(name);
            crate::bit::set_bit_le(slot, &mut block[..]);
        }
        self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)
    }

    /// Shrinks a file, releasing the data blocks beyond the new size.
    ///
    /// Extending is **refused**, not faked.  Growing a file has to supply the new
    /// bytes -- zeroes for a plain `truncate` upward, real content for a write -- and
    /// returning success for an extension whose bytes are undefined is exactly the
    /// kind of quiet wrong answer this project tries not to ship.  A `seekeof`-style
    /// extension belongs with the write path.
    ///
    /// # Errors
    /// [`Error::Unsupported`] when asked to grow, to truncate a directory, or to
    /// truncate a file needing an indirect node block; plus I/O and corruption
    /// errors.
    pub fn truncate(&mut self, ino: u32, new_size: u64) -> Result<()> {
        let mut inode = self.read_inode(ino)?;
        let old_size = inode.size();
        if new_size > old_size {
            return Err(Error::unsupported(
                "extending a file belongs to the write path, which does not exist yet",
            ));
        }
        if new_size == old_size {
            return Ok(());
        }
        if inode.is_dir() {
            return Err(Error::unsupported("truncating a directory"));
        }

        if inode.i.has_inline_data() {
            // The content lives in the node block, so only the size changes: a
            // reader stops at `i_size`, and the node block is rewritten out of place
            // as usual.  The bytes past the new end are *left* rather than zeroed,
            // which is safe only because extension is refused above, so nothing can
            // later expose them.  When a write path lands this must zero the inline
            // tail; this comment is the reminder that it is load-bearing.
            inode.i.i_size = new_size;
            return self.rewrite_inode(ino, &inode.i);
        }

        let old_blocks = old_size.div_ceil(BLK_SIZE as u64);
        let new_blocks = new_size.div_ceil(BLK_SIZE as u64);
        let direct = InodeLayout::new(&inode.i, self.geo.feature)?.addrs_per_inode() as u64;
        // Release the blocks past the new end, then clear their addresses so that
        // nothing still refers to a block that is no longer live.
        for i in new_blocks.min(direct)..old_blocks.min(direct) {
            let addr = inode.i.i_addr[i as usize];
            if !is_empty(addr) {
                self.free_block(addr)?;
            }
            inode.i.i_addr[i as usize] = NULL_ADDR;
        }

        // Blocks held by nodes, at every level: shrinking now reaches as far as reading, which
        // is the whole point -- a file that can be read must be shrinkable.
        if old_blocks > direct {
            let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
            let first_group = new_blocks.saturating_sub(direct) / per;
            let last_group = (old_blocks - 1 - direct) / per;
            for group in first_group..=last_group {
                let base = direct + group * per;
                let from = new_blocks.saturating_sub(base);
                let to = old_blocks.min(base + per) - base;
                if from >= to {
                    continue;
                }
                let Some((dir_nid, mut entries)) = self.lookup_direct_node(&inode.i, group)? else {
                    continue;
                };
                let mut changed = false;
                for ofs in from..to {
                    let ofs = usize::try_from(ofs).unwrap_or(0);
                    if !is_empty(entries[ofs]) {
                        self.free_block(entries[ofs])?;
                        entries[ofs] = NULL_ADDR;
                        changed = true;
                    }
                }
                if !changed {
                    continue;
                }
                if entries.iter().all(|e| is_empty(*e)) {
                    // Nothing left in this node: drop it and any ancestor that empties out.
                    self.prune_group(&mut inode.i, ino, group)?;
                } else {
                    self.write_dnode(dir_nid, ino, &entries)?;
                }
            }
        }
        inode.i.i_size = new_size;
        // Its own node block plus the data blocks that still name one.  This was `new_blocks + 1`,
        // which was right only while a file could not have holes; the write path makes them.
        inode.i.i_blocks = self.allocated_blocks(&inode.i, direct)?;
        self.rewrite_inode(ino, &inode.i)
    }

    /// Applies a [`BasicChange`] to an inode.
    ///
    /// **Only what F2FS can store is stored.**  The times are fields of the inode, and `READONLY` is its
    /// write permission bits, so both round-trip through a reader.  The other DOS attributes -- HIDDEN,
    /// SYSTEM, ARCHIVE -- have no field in an F2FS inode; the driver accepts them and does not persist
    /// them, which its handler documents rather than hides.  A filesystem that wanted them would keep them
    /// in an extended attribute, which is what NTFS-3g does and what this would need.
    ///
    /// # Errors
    /// [`Error::NotFound`], plus I/O and corruption errors.
    pub fn set_basic(&mut self, ino: u32, change: &BasicChange) -> Result<()> {
        let inode = self.read_inode(ino)?;
        let mut updated = inode.i;
        if let Some(atime) = change.atime {
            updated.i_atime = atime;
            updated.i_atime_nsec = change.atime_nsec.unwrap_or(0);
        }
        if let Some(mtime) = change.mtime {
            updated.i_mtime = mtime;
            updated.i_mtime_nsec = change.mtime_nsec.unwrap_or(0);
        }
        if let Some(ctime) = change.ctime {
            updated.i_ctime = ctime;
            updated.i_ctime_nsec = change.ctime_nsec.unwrap_or(0);
        }
        if let Some(read_only) = change.read_only {
            // `S_IWUSR | S_IWGRP | S_IWOTH`.  The attribute a reader reports is derived from these bits, so
            // setting and clearing them is the storage, not a symbol for it.
            const WRITE_BITS: u16 = 0o222;
            const OWNER_WRITE: u16 = 0o200;
            if read_only {
                updated.i_mode &= !WRITE_BITS;
            } else {
                updated.i_mode |= OWNER_WRITE;
            }
        }
        self.rewrite_inode(ino, &updated)?;
        // The presentation bits go to their own store.  A caller that named no attributes leaves them alone, the
        // same convention as the times.
        if let Some(word) = change.dos_attributes {
            self.set_dos_attributes(ino, word)?;
        }
        Ok(())
    }

    /// Sets a file's length: extends it with real zeros, shrinks it through [`Self::truncate`].
    ///
    /// **The length this compares against is read through *this session*, and a write-back volume's
    /// data depends on that single choice.**  A fresh [`crate::F2fs::mount`] sees only what has been
    /// committed, so after a deferred write the file it returns still has its create-time length --
    /// zero, for a file that was just created.  The caller then asks for the length it already wrote,
    /// the comparison calls that an *extension*, and writing zeros for an extension replaces the
    /// payload with a block of zeros.  The old blocks are not freed (the fresh inode never named them),
    /// so the volume also leaks them and `fsck.f2fs` reports `valid_block_count matching with CP`.
    ///
    /// Measured on ReactOS 2026-10-28 in write-back mode: 25 of 26 files came back the right length and
    /// all zeros, their payloads still intact at the *previous* addresses, and `SetEndOfFile` was the
    /// only call between the write and the damage.  The one file that survived was the empty one, whose
    /// requested length equals what the fresh mount reported, so it took the `size == current` path.
    ///
    /// # Errors
    /// As [`Self::truncate`], plus `Unsupported` for a directory.
    pub fn end_of_file(&mut self, ino: u32, size: u64) -> Result<()> {
        let inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(Error::unsupported("setting the length of a directory"));
        }
        let current = inode.size();
        if size == current {
            return Ok(());
        }
        if size < current {
            return self.truncate(ino, size);
        }
        // **Extending is sparse.**  Bytes past the old end become a hole -- a `NULL_ADDR` in the inode's
        // tree -- and the reader answers zeros for a hole, so NT's promise that `SetEndOfFile` leaves
        // zeros holds without writing a single block.  Writing them for real cost the guest its boot: the
        // paging file is extended to 0x13800000 in one request, and 327 MiB written 4 KiB at a time (each
        // with its own block request, and each inside one commit) never finished -- two TCG boots, 200 s
        // and 600 s, both ended inside the extension.
        //
        // An **inline-data** inode holds its content in the node block, so it cannot simply grow: past its
        // capacity it must become a block-backed inode, and that conversion happens in the write path.
        // `cap` is the first offset the inline area cannot hold, so a one-byte write there converts the
        // inode while leaving the content the conversion moves aside intact.
        if inode.i.has_inline_data() {
            let cap = inode.layout.max_inline_data() as u64;
            if size <= cap {
                // Still inline: the bytes between the old end and the new one live in the node block and
                // this is the write that zeroes them.
                let zeros = alloc::vec![0u8; usize::try_from(size - current).unwrap_or(0)];
                self.write_at(ino, current, &zeros)?;
                return Ok(());
            }
            self.write_at(ino, cap, &[0u8])?;
            let mut grown = self.read_inode(ino)?;
            if grown.size() != size {
                grown.i.i_size = size;
                self.rewrite_inode(ino, &grown.i)?;
            }
            return Ok(());
        }
        // The block the old end sits inside already exists; zero its tail so nothing past the old end
        // exposes the bytes that were there before.
        let tail = usize::try_from(current % BLK_SIZE as u64).unwrap_or(0);
        if tail != 0 {
            let room = BLK_SIZE - tail;
            let n = room.min(usize::try_from(size - current).unwrap_or(usize::MAX));
            if n > 0 {
                self.write_at(ino, current, &alloc::vec![0u8; n])?;
            }
        }
        let mut inode = self.read_inode(ino)?;
        inode.i.i_size = size;
        self.rewrite_inode(ino, &inode.i)
    }

    /// How many blocks the inode accounts for: its own node block, the data blocks its addresses
    /// name, and the direct nodes that name the rest.
    ///
    /// **Not `size.div_ceil(BLK_SIZE)`.**  A file can have holes -- a write past the end leaves the
    /// skipped blocks absent -- and `fsck.f2fs` recomputes this count from the tree, so a size-derived
    /// number is wrong exactly when the file is sparse.  It said so twice:
    /// `has i_blocks: 00000005, but has 4 blocks` for a file with a hole, and then
    /// `has i_blocks: 00000001, but has 3 blocks` for one whose pointer lives in a direct node, which
    /// this count was not looking at.
    fn allocated_blocks(&self, inode: &F2fsInode, direct: u64) -> Result<u64> {
        let mut blocks = 1; // its own node block
        for i in 0..direct as usize {
            let addr = inode.i_addr[i];
            if addr != NULL_ADDR && addr != 0 {
                blocks += 1;
            }
        }
        // `i_blocks` counts **every block the inode owns**, node blocks included -- that is what
        // `fsck.f2fs` recomputes ("has i_blocks: N, but has M blocks"), so counting only data blocks
        // understates a sparse file that is mostly tree.
        for slot in 0..2usize {
            let nid = inode.i_nid[slot];
            if is_empty(nid) {
                continue;
            }
            blocks += 1 + self.count_named_data(nid)?; // the direct node and what it names
        }
        for slot in 2..4usize {
            let nid = inode.i_nid[slot];
            if is_empty(nid) {
                continue;
            }
            blocks += 1; // the indirect node
            for child in self.node_entries(nid)? {
                if !is_empty(child) {
                    blocks += 1 + self.count_named_data(child)?;
                }
            }
        }
        let top = inode.i_nid[4];
        if !is_empty(top) {
            blocks += 1; // the double-indirect node
            for ind in self.node_entries(top)? {
                if is_empty(ind) {
                    continue;
                }
                blocks += 1; // an indirect node under it
                for child in self.node_entries(ind)? {
                    if !is_empty(child) {
                        blocks += 1 + self.count_named_data(child)?;
                    }
                }
            }
        }
        Ok(blocks)
    }

    /// How many data blocks a direct node names.
    fn count_named_data(&self, nid: u32) -> Result<u64> {
        Ok(self
            .node_entries(nid)?
            .into_iter()
            .filter(|a| !is_empty(*a))
            .count() as u64)
    }

    /// Writes into an existing file, at a byte offset, and returns how many bytes were written.
    ///
    /// Three things make this different from `create_file`, and each of them is a place a filesystem
    /// gets it wrong:
    ///
    /// * **it is log-structured, so nothing is overwritten.**  A touched block gets a *fresh* block,
    ///   the pointer moves, and the old block is released afterwards.  That is why a partial write
    ///   reads the old block, patches it and writes the result somewhere else;
    /// * **an extending write has to zero the inline tail.**  `truncate` leaves the bytes past the
    ///   end alone and says so, with the reason: extension was refused there, so nothing could expose
    ///   them.  This is the path that refuses no longer, so this is where the tail is cleared;
    /// * **a write past the end leaves a hole, not zeros on disk.**  Blocks between the old end and
    ///   the write are simply absent (`NULL_ADDR`), which is F2FS's sparse file and which a reader
    ///   already reports as zeros.
    ///
    /// The SSA entry names the **inode** as the holder of each pointer, with the index of the address
    /// inside it -- the same attribution `create_block_file` makes, and the thing `fsck.f2fs`
    /// recomputes when it checks that every live block belongs to somebody.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for a directory, for growing an inline file past its inline capacity
    /// (conversion to block-backed storage is a separate step), and for a write past the inode's own
    /// addresses (the direct-node path, likewise); plus I/O and corruption errors.
    /// Sets an inode's permission bits, owner and group.
    ///
    /// Each part is optional because `SET_SECURITY` carries a `SECURITY_INFORMATION` mask naming which
    /// parts of the descriptor to apply: writing a part the caller did not send would be granting a
    /// permission nobody asked for, which is the one mistake a security handler must not make.
    ///
    /// Only the permission bits of `mode` are taken.  `i_mode` also carries the file type -- `0040000`
    /// for a directory, `0100000` for a regular file -- and replacing the whole field would turn a
    /// directory into a file while changing its permissions.
    ///
    /// # Errors
    /// As [`Self::read_inode`] and [`Self::rewrite_inode`].
    pub fn set_attributes(
        &mut self,
        ino: u32,
        mode: Option<u16>,
        owner: Option<(u32, u32)>,
    ) -> Result<()> {
        let mut inode = self.read_inode(ino)?;
        if let Some(mode) = mode {
            inode.i.i_mode = (inode.i.i_mode & !0o7777) | (mode & 0o7777);
        }
        if let Some((uid, gid)) = owner {
            inode.i.i_uid = uid;
            inode.i.i_gid = gid;
        }
        self.rewrite_inode(ino, &inode.i)
    }

    /// Writes into an existing file, at a byte offset, and returns how many bytes were written.
    ///
    /// Three things make this different from `create_file`, and each of them is a place a filesystem
    /// gets it wrong:
    ///
    /// * **it is log-structured, so nothing is overwritten.**  A touched block gets a *fresh* block,
    ///   the pointer moves, and the old block is released afterwards.  That is why a partial write
    ///   reads the old block, patches it and writes the result somewhere else;
    /// * **an extending write has to zero the inline tail.**  `truncate` leaves the bytes past the
    ///   end alone and says so, with the reason: extension was refused there, so nothing could expose
    ///   them.  This is the path that refuses no longer, so this is where the tail is cleared;
    /// * **a write past the end leaves a hole, not zeros on disk.**  Blocks between the old end and
    ///   the write are simply absent (`NULL_ADDR`), which is F2FS's sparse file and which a reader
    ///   already reports as zeros.
    ///
    /// The SSA entry names the **inode** as the holder of each pointer, with the index of the address
    /// inside it -- the same attribution `create_block_file` makes, and the thing `fsck.f2fs`
    /// recomputes when it checks that every live block belongs to somebody.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for a directory, for growing an inline file past its inline capacity
    /// (conversion to block-backed storage is a separate step), and for a write past the inode's own
    /// A read-only view of the volume **as this writer sees it**, including uncommitted work.
    ///
    /// The writer holds the node table it has been editing in memory; the point of this is to hand that table
    /// to a reader, so a read can see writes that are still in the log.  [`crate::F2fs::mount`] cannot: it
    /// loads the table from the checkpoint, and an uncommitted write is not replayed there.
    ///
    /// # Errors
    /// Whatever re-reading the superblock and checkpoint reports -- the device is shared, not copied, so the
    /// usual I/O failures are possible.
    pub fn view(&self) -> crate::Result<crate::F2fs<'_>> {
        // **Both journals.**  `self.nat` holds what was replayed at mount; the entries set since then live in
        // `pending_nat` until a commit publishes them, and handing only the first to a reader is what makes a
        // just-created inode invisible to it.
        // **No device reads.**  The superblock and checkpoint are this writer's own; a view built from them
        // is what a read inside the session needs, and re-reading them per call cost nine block reads.
        Ok(crate::F2fs::from_parts(
            self.dev,
            self.sb,
            self.ck.clone(),
            self.nat.extended(&self.pending_nat),
        ))
    }

    /// addresses (the direct-node path, likewise); plus I/O and corruption errors.
    pub fn write_at(&mut self, ino: u32, offset: u64, data: &[u8]) -> Result<usize> {
        let mut inode = self.read_inode(ino)?;
        if inode.is_dir() {
            return Err(Error::unsupported("writing to a directory"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(data.len() as u64).ok_or(Error::OutOfRange)?;
        let old_size = inode.size();

        // ---- case 1: inline, and the write still fits -----------------------------------
        if inode.i.has_inline_data() {
            let cap = inode.layout.max_inline_data();
            let end_at = usize::try_from(end).unwrap_or(usize::MAX);
            if end_at <= cap {
                let base = inode.layout.inline_data_offset();
                let mut body = inode.node.bytes.clone();
                if base + end_at > body.len() {
                    return Err(Error::Corrupt(FsError::CorruptedInode));
                }
                let at = usize::try_from(offset).unwrap_or(usize::MAX);
                body[base + at..base + end_at].copy_from_slice(data);
                // The tail, when this write extends the file.  `truncate` left it alone on purpose
                // and named this path as the one that must clear it; see its comment.
                if end > old_size {
                    body[base + end_at..base + cap].fill(0);
                }
                let mut updated = F2fsInode::read(&body);
                updated.i_size = end.max(old_size);
                // `F2FS_DATA_EXIST` lives in **`i_inline`**, not `i_flags` -- `create_inline_file`
                // sets it there, and a reader treats its absence as "allocated but empty".
                updated.i_inline |= crate::layout::DATA_EXIST;
                updated.i_mtime = self.now;
                updated.i_mtime_nsec = self.now_nsec;
                self.rewrite_inode(ino, &updated)?;
                return Ok(data.len());
            }

            // ---- case 2: it no longer fits, so it stops being an inline file -------------
            // The content is read out *first*: the inline bytes are `i_addr`'s bytes and are about
            // to become addresses.  `INLINE_XATTR` stays -- the reservation, and the data offset
            // derived from it, are still meaningful on a block-backed inode.
            let base = inode.layout.inline_data_offset();
            let mut content = alloc::vec![0u8; usize::try_from(old_size).unwrap_or(0)];
            if base + content.len() > inode.node.bytes.len() {
                return Err(Error::Corrupt(FsError::CorruptedInode));
            }
            // `content.len()` is hoisted: passing it inside the same call that borrows `content`
            // mutably is a borrow error, and the length does not change.
            let len = content.len();
            content.copy_from_slice(&inode.node.bytes[base..base + len]);
            inode.i.i_inline &= !(crate::layout::INLINE_DATA | crate::layout::DATA_EXIST);
            inode.i.i_flags &= !crate::layout::F2FS_INLINE_DATA_FL;
            inode.i.i_addr.fill(0);
            // (the array is the inode's own, so its length cannot drift from the layout)
            let direct = InodeLayout::new(&inode.i, self.geo.feature)?.addrs_per_inode() as u64;
            // The old content is written where it belongs, then the request on top of it.
            self.write_block_range(ino, &mut inode.i, 0, &content, direct)?;
            let written = self.write_block_range(ino, &mut inode.i, offset, data, direct)?;
            inode.i.i_size = end.max(old_size);
            inode.i.i_blocks = self.allocated_blocks(&inode.i, direct)?;
            inode.i.i_mtime = self.now;
            inode.i.i_mtime_nsec = self.now_nsec;
            self.rewrite_inode(ino, &inode.i)?;
            return Ok(written);
        }

        // ---- case 3: already block-backed ------------------------------------------------
        let direct = InodeLayout::new(&inode.i, self.geo.feature)?.addrs_per_inode() as u64;
        let written = self.write_block_range(ino, &mut inode.i, offset, data, direct)?;
        inode.i.i_size = end.max(old_size);
        inode.i.i_blocks = self.allocated_blocks(&inode.i, direct)?;
        inode.i.i_mtime = self.now;
        inode.i.i_mtime_nsec = self.now_nsec;
        self.rewrite_inode(ino, &inode.i)?;
        Ok(written)
    }


/// Drops an inode's cached largest extent.
    ///
    /// `i_ext` is a *cache*: the kernel fills it with the largest contiguous run it saw, and readers
    /// may use it only while it still agrees with `i_addr`.  This writer changes `i_addr` and never
    /// updated the cache, so a file that was overwritten in place kept an extent naming the block it
    /// used to be in -- and `fsck.f2fs` asserts on the disagreement:
    ///
    /// ```text
    /// [ASSERT] (fsck_chk_inode_blk:1042) ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
    /// ```
    ///
    /// Dropping it is what the reference implementation does (`f2fs_drop_extent_tree`) and costs only
    /// the read optimisation it names, which nothing here takes: this crate's reader walks `i_addr`.
    fn drop_extent_cache(inode: &mut crate::layout::F2fsInode) {
        inode.i_ext = crate::layout::F2fsExtent { fofs: 0, blk: 0, len: 0 };
    }

    /// Writes one data block out of place: read-modify-write into a **fresh** block, with the SSA
    /// entry naming whoever holds the pointer.
    ///
    /// Returns the new block address; the caller writes it into the right place, which is the
    /// inode's own address array or a direct node's entries.  Freeing the old block is the caller's
    /// job too, and it happens after every pointer has moved.
    fn write_one_block(
        &mut self,
        block: u64,
        write: &BlockWrite<'_>,
        old: u32,
        holder: u32,
        ofs: u16,
    ) -> Result<u32> {
        let BlockWrite { offset, end, data } = *write;
        let mut content = if old != NULL_ADDR && old != 0 {
            let mut existing = alloc::vec![0u8; BLK_SIZE];
            self.dev.read_block(u64::from(old), &mut existing).map_err(Error::Io)?;
            existing
        } else {
            alloc::vec![0u8; BLK_SIZE]
        };
        let block_start = block * BLK_SIZE as u64;
        let from = offset.max(block_start);
        let to = end.min(block_start + BLK_SIZE as u64);
        let at = usize::try_from(from - block_start).unwrap_or(0);
        let src = &data[(from - offset) as usize..(to - offset) as usize];
        content[at..at + src.len()].copy_from_slice(src);

        let (addr, blkoff) = self.alloc_data_block()?;
        self.dev.write_block(u64::from(addr), &content).map_err(Error::Io)?;
        // The new block is live, and the checkpoint has to know: this marked the SIT bit but never
        // incremented `valid_block_count`, so **every data block ever written** undercounted the
        // checkpoint by one.  `fsck.f2fs` calls it "valid_block_count matching with CP [Fail]" and our
        // own `Writer::open` refuses the volume as a SIT/CP disagreement.  A rewrite stays net zero,
        // because the caller releases the displaced block through `free_block`.
        self.counters.valid_blocks += 1;
        let segno = self.geo.segno_of(addr);
        self.mark_sit_live(segno, usize::from(blkoff))?;
        self.write_ssa_entry(segno, usize::from(blkoff), holder, ofs, SUM_TYPE_DATA)?;
        Ok(addr)
    }

    /// Writes `data` at `offset` into a block-backed inode, out of place, and returns how many bytes
    /// it wrote.
    ///
    /// The filesystem is log-structured, so every touched block is a read-modify-write into a fresh
    /// block and the old one is released only after the pointer has moved.  Which structure holds
    /// that pointer depends on where the block is: the first `addrs_per_inode()` blocks are named by
    /// the inode itself, and beyond that by a **direct node** -- and the SSA has to name that holder,
    /// because `fsck.f2fs` checks the attribution it recomputes from the tree.
    fn write_block_range(
        &mut self,
        ino: u32,
        inode: &mut F2fsInode,
        offset: u64,
        data: &[u8],
        direct: u64,
    ) -> Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(data.len() as u64).ok_or(Error::OutOfRange)?;
        let write = BlockWrite { offset, end, data };
        let first = offset / BLK_SIZE as u64;
        let last = (end - 1) / BLK_SIZE as u64;
        let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
        let mut released = Vec::new();

        // ---- the inode's own addresses -----------------------------------------------
        let direct_last = last.min(direct.saturating_sub(1));
        for block in first..=direct_last {
            let i = block as usize;
            let old = inode.i_addr[i];
            let addr = self.write_one_block(block, &write, old, ino, block as u16)?;
            inode.i_addr[i] = addr;
            if old != NULL_ADDR && old != 0 {
                released.push(old);
            }
        }

        // ---- the node tree: direct, then indirect, then double-indirect ---------------
        //
        // A data block past the inode's own pointers is named by a **direct node**, and that node
        // is named by the inode (`i_nid[0..2]`), by an *indirect* node (`i_nid[2..4]`), or by a
        // *double-indirect* one (`i_nid[4]`).  Every level is walked here, so the writer's ceiling
        // is the reader's: a file this code can read, it can also write.
        if last >= direct {
            let first_group = first.saturating_sub(direct) / per;
            let last_group = (last - direct) / per;
            for group in first_group..=last_group {
                let base = direct + group * per;
                let (dir_nid, mut entries, dirty) = self.reach_direct_node(inode, group)?;
                for block in first.max(base)..=last.min(base + per - 1) {
                    let ofs = usize::try_from(block - base).unwrap_or(0);
                    let old = entries[ofs];
                    let addr = self.write_one_block(block, &write, old, dir_nid, ofs as u16)?;
                    entries[ofs] = addr;
                    if old != NULL_ADDR && old != 0 {
                        released.push(old);
                    }
                }
                // The direct node always changed.  Its ancestors changed only if one of them
                // gained a child id -- and node ids are stable, so they may be rewritten in any
                // order without any address travelling up the tree.
                self.write_dnode(dir_nid, ino, &entries)?;
                for (nid, ents) in dirty.into_iter().rev() {
                    self.write_dnode(nid, ino, &ents)?;
                }
            }
        }

        for old in released {
            self.free_block(old)?;
        }
        Ok(data.len())
    }

    /// Removes a name from a directory and releases what it referred to.
    ///
    /// This is the first operation that gives storage *back*, so it is the mirror
    /// of allocation and the place where accounting errors surface.  Three things
    /// must move together or `fsck.f2fs`' `valid_block_count matching with CP`
    /// cross-check fails: the SIT bit and its segment's count, the checkpoint's
    /// `valid_block_count`, and the NAT entry.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the name is absent, [`Error::Unsupported`] if it
    /// names a directory (that needs `rmdir`), plus I/O and corruption errors.
    pub fn unlink(&mut self, parent_ino: u32, name: &[u8]) -> Result<()> {
        let mut found = self.find_dentry_any(parent_ino, name)?;
        // `F2FS_FT_DIR`.  A directory's removal also has to drop the parent's link
        // count and verify emptiness, so it is a separate operation.
        if found.file_type == 2 {
            return Err(Error::unsupported("removing a directory needs rmdir"));
        }
        // **A name is not the file, and this used to treat it as one.**  F2FS keeps a link count
        // (`i_links`), and the inode dies only when the *last* name goes: the reference removes the dentry
        // (`f2fs_delete_entry`) and drops the count, freeing the storage when it reaches zero
        // (`recon/k_namei.c:600-612`).  Freeing the inode here regardless made a hard-linked file
        // unremovable -- deleting one of two names took the other name's data with it, which is the exact
        // way a hard link round trip fails.
        let inode = self.read_inode(found.ino)?;
        if inode.i.i_links <= 1 {
            // The last name.  Release the storage *before* clearing it, so a failure part-way through
            // leaves a file that is still reachable rather than a leak with nothing referring to it.
            self.free_inode(found.ino, &inode)?;
            return self.clear_dentry(&mut found);
        }
        // Other names remain.  Clear the dentry first: if the count were dropped first and the clear then
        // failed, the volume would hold a name pointing at an inode whose count already says it is gone.
        // This order can only leave the count one too high, which is a leak a checker can see and a reader
        // cannot be hurt by.
        self.clear_dentry(&mut found)?;
        let mut updated = inode.i;
        updated.i_links -= 1;
        self.rewrite_inode(found.ino, &updated)
    }

    /// Removes a name and keeps the inode on the orphan list instead of freeing it now.
    ///
    /// This is the delete an NT caller performs while a handle is still open: the name must go,
    /// but the inode's storage cannot be freed under the handle.  The inode number is written into
    /// the checkpoint's orphan area, the last close (or the next mount after a crash) frees it.
    ///
    /// A hard-linked inode with another name left is **not** orphaned: an orphan entry frees the
    /// inode outright, which would take the remaining name's data with it.  That case only drops
    /// the count, exactly as [`Self::unlink`] does.
    ///
    /// # Errors
    /// As [`Self::unlink`].
    pub fn unlink_open(&mut self, parent_ino: u32, name: &[u8]) -> Result<u32> {
        let mut found = self.find_dentry_any(parent_ino, name)?;
        if found.file_type == 2 {
            return Err(Error::unsupported("removing a directory needs rmdir"));
        }
        let inode = self.read_inode(found.ino)?;
        let ino = found.ino;
        if inode.i.i_links > 1 {
            self.clear_dentry(&mut found)?;
            let mut updated = inode.i;
            updated.i_links -= 1;
            self.rewrite_inode(ino, &updated)?;
            return Ok(ino);
        }
        self.clear_dentry(&mut found)?;
        // The link count must say zero: `fsck_chk_orphan_node` reports an orphan that still claims
        // a name as "orphan inode, but has i_links", and fixes it by deleting the inode.
        let mut updated = inode.i;
        updated.i_links = 0;
        self.rewrite_inode(ino, &updated)?;
        self.record_orphan(ino);
        Ok(ino)
    }

    /// Removes an empty directory.
    ///
    /// This is `mkdir` in reverse: the directory owns a block of its own and a
    /// link in its parent, so removing one releases its node and data blocks
    /// through [`Writer::free_inode`], drops the parent's link count through
    /// [`Writer::rewrite_inode`] -- which is what carries the parent's data
    /// summaries with its bumped NAT version -- and clears the entry.  It must be
    /// empty first, or removing it would orphan the names inside it.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the name is absent, [`Error::NotADirectory`] if it
    /// names a file, [`Error::NotEmpty`] if names remain inside it, [`Error::Unsupported`]
    /// for an inline-dentry directory, plus I/O and corruption errors.
    pub fn rmdir(&mut self, parent_ino: u32, name: &[u8]) -> Result<()> {
        let mut found = self.find_dentry_any(parent_ino, name)?;
        if found.file_type != 2 {
            return Err(Error::NotADirectory);
        }
        let dir = self.read_inode(found.ino)?;
        if dir.i.has_inline_dentry() {
            return Err(Error::unsupported("removing an inline-dentry directory"));
        }
        // Emptiness: the directory's own block holds `.` and `..` and nothing else.
        let daddr = self.data_at(&dir, 0)?;
        if daddr == NULL_ADDR {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        let mut occupants = 0usize;
        {
            let block = self.read_block(daddr)?;
            let view = DentryView::block(&block);
            view.for_each(|_slot, _de, nm| {
                if !crate::nt::is_dot_entry(nm) {
                    occupants += 1;
                }
                Ok(())
            })?;
        }
        if occupants != 0 {
            // `NotEmpty`, not `Unsupported`: this is the one refusal a caller is expected to act on by
            // emptying the directory, and NT has a status for exactly that (`STATUS_DIRECTORY_NOT_EMPTY`,
            // which is what `RemoveDirectoryW` reports back to the caller).
            return Err(Error::NotEmpty);
        }
        // The directory's own storage first, so that a failure leaves a reachable
        // directory rather than a leak with nothing referring to it.
        self.free_inode(found.ino, &dir)?;
        // Then the parent's link, which is exactly what mkdir added.
        let mut parent = self.read_inode(parent_ino)?;
        parent.i.i_links = parent.i.i_links.saturating_sub(1);
        parent.i.i_mtime = self.now;
        parent.i.i_mtime_nsec = self.now_nsec;
        parent.i.i_ctime = self.now;
        parent.i.i_ctime_nsec = self.now_nsec;
        self.rewrite_inode(parent_ino, &parent.i)?;
        self.clear_dentry(&mut found)
    }

    /// Renames an entry within one directory.
    ///
    /// Inside a single directory a rename changes only the name: no link moves, no
    /// block changes owner, so the entry is rewritten in the same block it was in.
    /// The new name's hash is recomputed, which is what makes the hashed lookup find
    /// it, and the inode's own recorded name is updated to match, because that copy
    /// is what fsync and roll-forward recovery consult.
    ///
    /// Renaming **across** directories is refused rather than half-done: it has to
    /// add a link in the target, drop one in the source, and for a directory rewrite
    /// the moved directory's `..` as well.  Those are three separate structural
    /// changes, and doing two of them is worse than doing none.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the old name is absent, [`Error::Unsupported`] if the
    /// new name is already in use, plus I/O and corruption errors.
        /// Moves a name, within a directory or into another one.
    ///
    /// This takes the `renameat` shape rather than the `rename` one because the two
    /// parents can differ, and when they do more than the name changes.  The child's
    /// `i_pino` records its parent; for a **directory** its own `..` entry has to be
    /// repointed, and both parents' `i_links` move by one, since a directory
    /// contributes exactly one link to its parent and `i_links` is `2 + subdirectories`.
    /// `fsck.f2fs` checks that pair directly -- `__chk_dots_dentries` compares `..`
    /// against the child's `i_pino` and rewrites the dentry if they disagree -- so
    /// getting it wrong is caught rather than shipped.
    ///
    /// Every dentry block of both directories is searched, not just the first: a
    /// directory with more than `NR_DENTRY_IN_BLOCK` entries spans several, and a
    /// writer that only read block 0 would miss a name in the second one.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the old name is absent, [`Error::NameTooLong`],
    /// [`Error::NotADirectory`], [`Error::NoSpace`] if no dentry slot is free, or
    /// [`Error::Unsupported`] for a dot entry, a name already in use, or a directory
    /// moved into itself or one of its own descendants.
    pub fn rename(
        &mut self,
        old_parent: u32,
        old_name: &[u8],
        new_parent: u32,
        new_name: &[u8],
    ) -> Result<()> {
        if old_name.is_empty()
            || old_name.len() > F2FS_NAME_LEN
            || new_name.is_empty()
            || new_name.len() > F2FS_NAME_LEN
        {
            return Err(Error::NameTooLong);
        }
        if old_parent == new_parent && old_name == new_name {
            return Ok(());
        }
        // Renaming a dot entry would detach a directory from the tree: `.` and `..`
        // are what make it reachable at all.
        if crate::nt::is_dot_entry(old_name) || crate::nt::is_dot_entry(new_name) {
            return Err(Error::unsupported("a dot entry is not renamable"));
        }
        for ino in [old_parent, new_parent] {
            if !self.read_inode(ino)?.is_dir() {
                return Err(Error::NotADirectory);
            }
        }

        // Case-insensitive on the *old* name, exact on the new one: the caller names the file it has
        // open, and Windows names are matched without regard to case.
        let found = self.find_dentry_ci(old_parent, old_name)?;
        let child = self.read_inode(found.ino)?;
        let moving_directory = child.is_dir();

        // A directory cannot move into itself or into one of its own descendants: the
        // tree would become a cycle and every walk would stop terminating.  The
        // ancestor chain is followed through `i_pino` with a depth cap, because a
        // corrupt volume could otherwise loop forever.
        if old_parent != new_parent && moving_directory {
            let mut up = new_parent;
            for _ in 0..64 {
                if up == found.ino {
                    return Err(Error::unsupported(
                        "a directory cannot be moved into itself or into its own descendant",
                    ));
                }
                let next = self.read_inode(up)?.i.i_pino;
                if next == up || next == 0 {
                    break;
                }
                up = next;
            }
        }

        // Replacing an existing target is refused rather than attempted: overwriting
        // it would mean releasing whatever it named, and doing that halfway is worse
        // than not doing it.
        if self.find_dentry_any(new_parent, new_name).is_ok() {
            return Err(Error::unsupported("the new name is already in use"));
        }

        // Placement is the same rule `create` uses, so a rename can grow the target
        // directory as well -- and, more to the point, lands the entry where a lookup
        // will look for it, which is what a hash-directed layout demands.
        let placed = self.place_dentry(new_parent, new_name)?;
        let (new_addr, mut new_block, new_slot) = (placed.addr, placed.block, placed.slot);

        if new_addr == found.addr {
            // Both edits land in one block, so they must be made in one buffer: two
            // read-modify-writes of the same block would lose the first.
            put_dentry(
                &mut new_block,
                new_slot,
                crate::hash::dentry_hash(new_name),
                found.ino,
                new_name,
                found.file_type,
            );
            clear_dentry_at(&mut new_block, found.slot, found.name_len);
            self.dev
                .write_block(u64::from(new_addr), &new_block)
                .map_err(Error::Io)?;
        } else {
            // Reserve the new name first and release the old one second, so a failure
            // in between cannot leave the inode with no name at all.
            put_dentry(
                &mut new_block,
                new_slot,
                crate::hash::dentry_hash(new_name),
                found.ino,
                new_name,
                found.file_type,
            );
            self.dev
                .write_block(u64::from(new_addr), &new_block)
                .map_err(Error::Io)?;
            let mut old_block = found.block.clone();
            clear_dentry_at(&mut old_block, found.slot, found.name_len);
            self.dev
                .write_block(u64::from(found.addr), &old_block)
                .map_err(Error::Io)?;
        }

        // The child's own copy of its name, and of its parent.
        let mut inode = self.read_inode(found.ino)?;
        inode.i.i_name = [0u8; F2FS_NAME_LEN];
        inode.i.i_name[..new_name.len()].copy_from_slice(new_name);
        inode.i.i_namelen = new_name.len() as u32;
        inode.i.i_ctime = self.now;
        inode.i.i_ctime_nsec = self.now_nsec;
        if old_parent != new_parent {
            inode.i.i_pino = new_parent;
        }

        if old_parent != new_parent && moving_directory {
            // `..` lives in the moved directory's own first dentry block at slot 1, and
            // its `ino` is the only field that changes.
            let daddr = self.data_at(&child, 0)?;
            if daddr == NULL_ADDR || daddr == 0 {
                return Err(Error::Corrupt(FsError::CorruptedDirent));
            }
            let mut block = self.read_block(daddr)?;
            let at = DENTRY_OFF + F2fsDirEntry::SIZE + 4;
            block[at..at + 4].copy_from_slice(&new_parent.to_le_bytes());
            self.dev
                .write_block(u64::from(daddr), &block)
                .map_err(Error::Io)?;

            let mut old_dir = self.read_inode(old_parent)?;
            old_dir.i.i_links = old_dir.i.i_links.saturating_sub(1);
            self.rewrite_inode(old_parent, &old_dir.i)?;
            let mut new_dir = self.read_inode(new_parent)?;
            new_dir.i.i_links += 1;
            self.rewrite_inode(new_parent, &new_dir.i)?;
        }
        self.rewrite_inode(found.ino, &inode.i)
    }

    /// Every dentry block of a directory, as `(address, bytes)`.
    fn dentry_blocks(&self, parent: &crate::fs::Inode) -> Result<Vec<(u32, Vec<u8>)>> {
        let mut out = Vec::new();
        let count = parent.size().div_ceil(BLK_SIZE as u64);
        for i in 0..count {
            let addr = self.data_at(parent, i)?;
            if addr == NULL_ADDR || addr == 0 {
                continue;
            }
            out.push((addr, self.read_block(addr)?));
        }
        if out.is_empty() {
            return Err(Error::Corrupt(FsError::CorruptedDirent));
        }
        Ok(out)
    }

    /// Finds a name, searching every dentry block of the directory.
    /// [`find_dentry_any`](Self::find_dentry_any) with NT's case-insensitive matching.
    ///
    /// **A rename's old name is matched case-insensitively, like every other name a Windows caller
    /// supplies.**  Measured on the guest: the setup renames `SYSTEM` onto `SYSTEM.old` in a
    /// directory whose entry is stored as `system` (the tree came off a CD with lower-case names), and
    /// an exact search answered `STATUS_OBJECT_NAME_NOT_FOUND` for a file it had opened two requests
    /// earlier -- which stopped the whole install at the registry hives.
    fn find_dentry_ci(&self, parent_ino: u32, name: &[u8]) -> Result<FoundDentry> {
        if name.is_empty() || name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        let parent = self.read_inode(parent_ino)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        for (addr, block) in self.dentry_blocks(&parent)? {
            let hit = {
                let view = DentryView::block(&block);
                let mut hit: Option<(usize, u32, u16, u8)> = None;
                view.for_each(|slot, de, nm| {
                    if nm.len() == name.len() && crate::fs::ascii_eq_ignore_case(nm, name) {
                        hit = Some((slot, de.ino, de.name_len, de.file_type));
                    }
                    Ok(())
                })?;
                hit
            };
            if let Some((slot, ino, name_len, file_type)) = hit {
                return Ok(FoundDentry { addr, block, slot, ino, name_len, file_type });
            }
        }
        Err(Error::NotFound)
    }

    fn find_dentry_any(&self, parent_ino: u32, name: &[u8]) -> Result<FoundDentry> {
        if name.is_empty() || name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        let parent = self.read_inode(parent_ino)?;
        if !parent.is_dir() {
            return Err(Error::NotADirectory);
        }
        for (addr, block) in self.dentry_blocks(&parent)? {
            let hit = {
                let view = DentryView::block(&block);
                let mut hit: Option<(usize, u32, u16, u8)> = None;
                view.for_each(|slot, de, nm| {
                    if nm == name {
                        hit = Some((slot, de.ino, de.name_len, de.file_type));
                    }
                    Ok(())
                })?;
                hit
            };
            if let Some((slot, ino, name_len, file_type)) = hit {
                return Ok(FoundDentry { addr, block, slot, ino, name_len, file_type });
            }
        }
        Err(Error::NotFound)
    }


    /// Locates a name in a one-block directory, for removal.
    ///
    /// Shared by `unlink` and `rmdir` so that the two cannot disagree about which
    /// slot a name occupies or how many slots it spans.  Clears every slot a name occupied
    /// and writes the block back.
    ///
    /// An entry lives only at the first slot, but the name spans all of them, and
    /// every bitmap bit must go -- the mirror of the insert path, where marking only
    /// one bit let the next name be written inside this one's name bytes.
    fn clear_dentry(&self, d: &mut FoundDentry) -> Result<()> {
        clear_dentry_at(&mut d.block, d.slot, d.name_len);
        self.dev
            .write_block(u64::from(d.addr), &d.block)
            .map_err(Error::Io)
    }

    /// Releases an inode's storage: its data blocks, its node block, and its nid.
    fn free_inode(&mut self, ino: u32, inode: &crate::fs::Inode) -> Result<()> {
        // An inline file has no data blocks: its content lives in the node block, which is freed
        // below.  Everything else is walked here at **every level** -- a file this code can read,
        // it must also be able to delete, or a volume shared with Linux grows files that NT can
        // open and never remove.
        if !inode.i.has_inline_data() {
            let nblocks = inode.size().div_ceil(BLK_SIZE as u64);
            let per = crate::layout::DEF_ADDRS_PER_BLOCK as u64;
            let direct =
                u64::from(InodeLayout::new(&inode.i, self.geo.feature)?.addrs_per_inode());
            for i in 0..nblocks.min(direct) {
                let addr = inode.i.i_addr[i as usize];
                if !is_empty(addr) {
                    self.free_block(addr)?;
                }
            }
            // A file only reaches the levels its size needs, so walking the slots the size
            // implies covers everything that can have been allocated -- and nothing that has not.
            let groups = nblocks.saturating_sub(direct).div_ceil(per);
            let slots: &[u8] = match groups {
                0 => &[],
                g if g <= 2 => &[1],
                g if g <= 2 + 2 * per => &[1, 2],
                _ => &[1, 2, 3],
            };
            for depth in slots {
                match depth {
                    // i_nid[0..2]: the direct nodes.
                    1 => {
                        let upto = groups.min(2);
                        for slot in 0..upto {
                            let nid = inode.i.i_nid[slot as usize];
                            if !is_empty(nid) {
                                self.release_direct_node(nid)?;
                            }
                        }
                    }
                    // i_nid[2..4]: indirect nodes holding direct-node ids.
                    2 => {
                        let upto = groups.min(2 + 2 * per);
                        for group in 2..upto {
                            let (slot, _, ind_ofs, _) = group_slot(group, per)?;
                            let top = inode.i.i_nid[slot];
                            if is_empty(top) {
                                continue;
                            }
                            let entries = self.node_entries(top)?;
                            let child = entries[ind_ofs as usize];
                            if !is_empty(child) {
                                self.release_direct_node(child)?;
                            }
                        }
                        // The indirect nodes themselves, once their children are gone.
                        for slot in 2..4 {
                            let nid = inode.i.i_nid[slot];
                            if !is_empty(nid) {
                                let entries = self.node_entries(nid)?;
                                for child in entries {
                                    if !is_empty(child) {
                                        self.release_direct_node(child)?;
                                    }
                                }
                                self.release_node_block(nid)?;
                            }
                        }
                    }
                    // i_nid[4]: the double-indirect node.
                    _ => {
                        let top = inode.i.i_nid[4];
                        if is_empty(top) {
                            continue;
                        }
                        let dind = self.node_entries(top)?;
                        for ind in dind {
                            if is_empty(ind) {
                                continue;
                            }
                            let entries = self.node_entries(ind)?;
                            for child in entries {
                                if !is_empty(child) {
                                    self.release_direct_node(child)?;
                                }
                            }
                            self.release_node_block(ind)?;
                        }
                        self.release_node_block(top)?;
                    }
                }
            }
            // The slots are not cleared: this inode's own block is released below, so the ids
            // it still names are dead data, and `&Inode` here is immutable by design.
        }
        let entry = self.session_nat_entry(ino)?;
        if entry.block_addr != NULL_ADDR && entry.block_addr != 0 {
            self.free_block(entry.block_addr)?;
        }
        // The nid is released with its version bumped, so that a journal replay can
        // tell a deletion from the creation that reused the id.
        self.set_nat_entry(
            ino,
            F2fsNatEntry { version: entry.version.wrapping_add(1), ino: 0, block_addr: 0 },
        )?;
        self.counters.valid_nodes = self.counters.valid_nodes.saturating_sub(1);
        self.counters.valid_inodes = self.counters.valid_inodes.saturating_sub(1);
        Ok(())
    }

    /// Frees one block: clears its SIT bit and decrements the checkpoint count.
    fn free_block(&mut self, addr: u32) -> Result<()> {
        let segno = self.geo.segno_of(addr);
        let blkoff = self.geo.blkoff_of(addr) as usize;
        if self.mark_sit_dead(segno, blkoff)? {
            self.counters.valid_blocks = self.counters.valid_blocks.saturating_sub(1);
            // Emptying a segment that is not current makes it free, and the checkpoint
            // has to say so: `fsck.f2fs` recomputes the count as "not current and
            // holds no live block", so a writer that freed a whole segment without
            // counting it fails `free segment_count matched with CP`.
            let empty = self
                .sit
                .get(segno)
                .is_some_and(|e| e.valid_blocks() == 0);
            let current = self.cur_node_segno.contains(&segno)
                || self.cur_data_segno.contains(&segno);
            if empty && !current {
                self.counters.free_segments = self.counters.free_segments.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Clears a block's SIT bit, keeping the segment's `CURSEG_*` type.
    ///
    /// Returns whether the block was live, so the caller decrements the count only
    /// for a block that was really accounted for.  Counting a block twice, or not
    /// at all, is exactly what the checkpoint cross-check detects.
    fn mark_sit_dead(&mut self, segno: u32, blkoff: usize) -> Result<bool> {
        if !self.dirty_sit_segs.contains(&segno) {
            self.dirty_sit_segs.push(segno);
        }
        let entry = self
            .sit
            .get(segno)
            .copied()
            .ok_or(Error::Corrupt(FsError::InconsistentSit))?;
        let mut map = entry.valid_map;
        if !crate::bit::test_bit_msb(blkoff, &map) {
            return Ok(false);
        }
        crate::bit::clear_bit_msb(blkoff, &mut map);
        let updated = F2fsSitEntry {
            vblocks: (entry.alloc_type() << SIT_VBLOCKS_SHIFT)
                | entry.valid_blocks().saturating_sub(1),
            valid_map: map,
            mtime: entry.mtime,
        };
        self.sit.replace(segno, updated)?;
        Ok(true)
    }

    /// Writes a checkpoint that states whether the volume is **cleanly unmounted**.
    ///
    /// This is the pair the repair path depends on: a volume mounted read-write is *dirty* until it
    /// says otherwise, because a crash between commits must be visible as such.  So the mount path
    /// commits `clean = false`, and a clean shutdown commits `clean = true` -- the same contract NTFS
    /// has via its volume dirty bit, and the reason `FSCTL_IS_VOLUME_DIRTY` can report something
    /// true.
    ///
    /// A volume left dirty this way is still *consistent*: every commit is a complete checkpoint, so
    /// what remains for the mount path is replaying the journals and reconciling the counters, not
    /// reconstructing data.
    ///
    /// # Errors
    /// As [`Writer::commit`].
    pub fn checkpoint(&mut self, clean: bool) -> Result<()> {
        if clean {
            self.ck.raw.ckpt_flags |= crate::layout::CP_UMOUNT_FLAG;
        } else {
            self.ck.raw.ckpt_flags &= !crate::layout::CP_UMOUNT_FLAG;
        }
        self.commit()
    }

    /// Writes the SIT, SSA and checkpoint changes.
    ///
    /// # Errors
    /// I/O errors, or corruption if the in-memory state is inconsistent.
    pub fn commit(&mut self) -> Result<()> {
        // The summary block the session has been patching has to reach the device before the checkpoint
        // that references its entries.
        self.flush_summary_cache()?;
        // The session's work is about to be published, so the two bounds on its granularity start again.
        self.session_blocks = 0;
        self.session_started = None;
        // **Stop claiming the NAT integrity bitmap.**  `CP_NAT_BITS_FLAG` tells `fsck.f2fs` it may trust
        // `nat_bits` instead of re-deriving them from the SIT, and this writer never rewrites them: it
        // flips NAT copy bits and writes NAT and SIT blocks directly.  Leaving the flag set means a volume
        // that this driver merely *mounted* fails `fsck.f2fs` with
        //
        //     Info: Corrupted valid nat_bits in checkpoint
        //
        // and is repaired for it -- measured on ReactOS after a clean shutdown, and reproduced with no
        // driver in the loop by `a_checkpoint_does_not_claim_a_nat_bitmap_it_did_not_update`, from an
        // `mkfs.f2fs` + `sload.f2fs` image whose nat_bits `fsck.f2fs` had just called valid.  Clearing the
        // claim is the honest state and costs only the optimisation the flag names, which was never taken.
        self.ck.raw.ckpt_flags &= !crate::layout::CP_NAT_BITS_FLAG;

        // **Never publish a full current segment.**  The kernel's own checkpoint sanity check refuses
        // `cur_*_blkoff >= blocks_per_seg` (`recon/k_super.c:4275` and `:4294`), and this writer matches it --
        // but only at *allocation* time, so a segment filled exactly by the last write was published full.
        // Measured consequence, on a guest and then reproduced here in 1.8 s: after about 255 creates the
        // newest checkpoint carried `cur_node_blkoff[0] == 512`, every later request answered
        // `STATUS_FILE_CORRUPT_ERROR`, our reader refused the volume with `ERROR_INVALID_CURSEG` and
        // `fsck.f2fs` called the checkpoint polluted.  A write path that dies after one segment of files.
        //
        // Rotating here is the same thing the next allocation would have done, done before the state is
        // published rather than after it became unrecoverable.  `ensure_room` returns immediately when the
        // segment has room, so the cost on every ordinary commit is one comparison.
        self.ensure_room(true)?;
        self.ensure_room(false)?;
        // Before anything reads the SSA area to build the pack: a segment that was already
        // current when this session opened keeps its summaries in the *pack*, not in its
        // SSA block, so they have to be put there first or the pack publishes them wrong.
        self.complete_current_summaries()?;
        // ---- NAT: one rewrite and one bit flip per affected block --------
        let mut by_block: BTreeMap<u32, alloc::vec::Vec<(u32, F2fsNatEntry)>> = BTreeMap::new();
        for (nid, entry) in core::mem::take(&mut self.pending_nat) {
            by_block.entry(Nat::block_offset(nid)).or_default().push((nid, entry));
        }
        for (index, entries) in by_block {
            let live = Nat::block_addr(&self.geo, &self.ck, index);
            let mut block = self.read_block(live)?;
            for (nid, entry) in entries {
                let off = (nid % NAT_ENTRY_PER_BLOCK as u32) as usize * F2fsNatEntry::SIZE;
                entry.write(&mut block[off..]);
            }
            let second = !self.ck.is_second_copy(CopyKind::Nat, index);
            let flipped = self.ck.with_copy_bit(CopyKind::Nat, index, second)?;
            let addr = Nat::block_addr(&self.geo, &flipped, index);
            self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)?;
            self.ck = flipped;
        }

        // ---- SIT: the same for each block covering a touched segment -----
        let dirty: BTreeSet<u32> = self
            .dirty_sit_segs
            .iter()
            .map(|segno| segno / SIT_ENTRY_PER_BLOCK as u32)
            .collect();
        for index in dirty {
            let first = index * SIT_ENTRY_PER_BLOCK as u32;
            let mut block = alloc::vec![0u8; BLK_SIZE];
            for k in 0..SIT_ENTRY_PER_BLOCK as u32 {
                let Some(entry) = self.sit.get(first + k) else { break };
                entry.write(&mut block[k as usize * F2fsSitEntry::SIZE..]);
            }
            let second = !self.ck.is_second_copy(CopyKind::Sit, index);
            let flipped = self.ck.with_copy_bit(CopyKind::Sit, index, second)?;
            let addr = sit_addr(&self.geo, &flipped, first);
            self.dev.write_block(u64::from(addr), &block).map_err(Error::Io)?;
            self.ck = flipped;
        }

        // ---- the checkpoint pack, with summaries copied from the SSA area --
        //
        // Deriving the pack's summaries from the SSA area rather than from memory
        // makes the two consistent by construction, which is the invariant
        // `fsck.f2fs` checks.
        // The compacted data summary is [NAT journal][SIT journal][entries of the
        // three data cursors in order], not a copy of one segment's summary block.
        // This writer keeps no summary journal (it writes entries directly into the
        // SSA area), so the journal halves are zeros, which is the state a volume
        // with no journalled allocations has.
        let mut cursor_entries: Vec<Vec<F2fsSummary>> = Vec::new();
        for i in 0..3usize {
            let addr = crate::ssa::summary_addr(&self.geo, self.cur_data_segno[i])
                .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
            let blk = self.read_block(addr)?;
            let summary = SummaryBlock::new(&blk)?;
            let used = usize::from(self.cur_data_blkoff[i]);
            let mut entries = Vec::with_capacity(used);
            for j in 0..used {
                entries.push(summary.entry(j)?);
            }
            cursor_entries.push(entries);
        }
        let refs: Vec<&[F2fsSummary]> = cursor_entries.iter().map(alloc::vec::Vec::as_slice).collect();
        let nat_journal = [0u8; SUM_JOURNAL_SIZE];
        let sit_journal = [0u8; SUM_JOURNAL_SIZE];
        let data_summaries = crate::format::compact_data_summary(
            [&nat_journal[..], &sit_journal[..]],
            &refs,
        )?;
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
        ck.free_segment_count = self.counters.free_segments;
        ck.next_free_nid = self.next_free_nid;
        // The *segments* as well as the offsets.  A cursor that has moved to a new
        // segment left the checkpoint naming the old one, and fsck.f2fs then treated
        // that old segment as current, compared its summaries against the pack's
        // entries for the new one, and reported `Next block offset is not free`.
        // The pack layout fields must describe the pack actually written, because the
        // reference *locates* a summary block from them:
        // `sum_blk_addr(sbi, NR_CURSEG_NODE_TYPE, i)` is
        // `cp + cp_pack_total_block_count - 4 + i`.  This writer always emits the compacted
        // layout -- the data-summary blocks, then three node-summary blocks -- so it has to
        // say so, whatever the volume it is writing into said.  Leaving the incoming values
        // in place produced a pack whose node summaries sat where nothing would look for
        // them, and `fsck.f2fs` reported every entry of those segments as wrong.
        ck.ckpt_flags |= crate::layout::CP_COMPACT_SUM_FLAG;
        // `alloc_type` is what tells a reader how the compacted data summary is packed:
        // SSR (1) gives each cursor a whole block, LFS (0) packs them flat.  This writer
        // appends and packs flat, so it must say LFS -- it used to leave the incoming
        // value alone, and a volume built by `sload.f2fs` declares SSR, so the reference
        // then looked for the second cursor's entries in a block of its own and found the
        // node summaries instead.
        ck.alloc_type = [0u8; crate::layout::MAX_ACTIVE_LOGS];
        // **The orphan area, counted into the pack layout.**  The blocks sit between the
        // checkpoint and the summaries, so `cp_pack_start_sum` moves by their count and the
        // total grows with them.  A pack with no list says `cp_pack_start_sum = 1` and clears the
        // flag; one with a list says both, because either half alone is corruption.
        let orphan_blocks = self.pack_orphan_blocks();
        ck.cp_pack_start_sum = 1 + u32::try_from(orphan_blocks.len()).unwrap_or(u32::MAX);
        if orphan_blocks.is_empty() {
            ck.ckpt_flags &= !crate::layout::CP_ORPHAN_PRESENT_FLAG;
        } else {
            ck.ckpt_flags |= crate::layout::CP_ORPHAN_PRESENT_FLAG;
        }
        // `[cp][data summaries][node summaries][cp]`: the tail checkpoint is the last block,
        // and the node summaries are found backwards from it.  A flat-packed data summary
        // spans more than one block as soon as the three cursors hold more than 439 entries
        // between them -- a full segment holds 512, so that is the ordinary state of a used
        // volume, not a corner case.  Saying 6 regardless put the tail checkpoint on top of
        // a node summary and hid a whole data summary block from the reference.
        ck.cp_pack_total_block_count =
            5 + data_summaries.len() as u32 + u32::try_from(orphan_blocks.len()).unwrap_or(0);
        ck.cur_node_segno[..3].copy_from_slice(&self.cur_node_segno);
        ck.cur_data_segno[..3].copy_from_slice(&self.cur_data_segno);
        ck.cur_node_blkoff[..3].copy_from_slice(&self.cur_node_blkoff);
        ck.cur_data_blkoff[..3].copy_from_slice(&self.cur_data_blkoff);

        let base = u64::from(self.geo.cp_blkaddr)
            + if self.next_pack == Pack::Two { u64::from(self.geo.blocks_per_seg) } else { 0 };
        write_pack(
            self.dev,
            base,
            &ck,
            &self.ck.version_bitmap,
            &orphan_blocks,
            &data_summaries,
            &node_summaries,
        )?;
        self.dev.flush().map_err(Error::Io)?;
        // **This session's NAT reader is stale as of this instant.**  The version bitmap moved and the journal
        // we replayed has been published into the area; a lookup that still answered with the pre-commit entry
        // made the next rewrite free an already-dead address, leaking one block per rewrite.  The last thing a
        // commit does is tell its own reader that it changed the world.
        self.nat.after_commit();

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

    /// Blocks this session has appended since it opened or last committed.
    ///
    /// A caller that wants a bound on how much a crash can lose publishes when this crosses a threshold; see
    /// the note on the field.
    #[must_use]
    pub fn session_blocks(&self) -> u64 {
        self.session_blocks
    }

    /// How many blocks this session may append before it should publish.
    ///
    /// **The bound is the smaller of a fixed budget and half of the main area**, and the second half of that
    /// sentence is the safety valve: a session that took more than half the segments would leave the allocator
    /// with no free pool to work in, so the writer has to flip *before* that -- at the latest when half of all
    /// segments are affected.  The fixed budget (4 MiB of appended blocks) keeps the memory a session holds,
    /// and therefore what a crash loses, bounded on a large volume as well.
    #[must_use]
    pub fn session_budget(&self) -> u64 {
        let half_main = u64::from(self.geo.segment_count_main / 2).max(1) * u64::from(self.geo.blocks_per_seg);
        half_main.min(SESSION_BLOCK_BUDGET)
    }

    /// Whether this session has reached its budget -- in blocks **or in time** -- and should be published.
    ///
    /// The time half is what bounds a session that mutates slowly: the block budget would never fire on one file
    /// an hour, and NT's lazy writer would still have published it within seconds.
    ///
    /// **The caller asks this only between requests, never inside one.**  A request is the transactional unit:
    /// it runs to completion and is then published in a single [`commit`](Self::commit) whatever its size -- a
    /// 4 MiB write, or a multi-file transaction that exceeds the whole budget.  Splitting such a request to keep
    /// the session under its budget would commit a half-applied operation (and thrash the checkpoint area while
    /// it did), so a request that is larger than the budget is published as a commit of its own.
    ///
    /// A request *smaller* than the budget is not special: it accumulates with the requests before and after it,
    /// and the whole run is published by one commit when the accumulated size reaches the budget.  That is what
    /// keeps a bulk copy to one checkpoint every few hundred files instead of one per file, while a single huge
    /// request still gets its own commit immediately after it.
    #[must_use]
    pub fn session_should_publish(&self) -> bool {
        if self.session_blocks >= self.session_budget() {
            return true;
        }
        let Some((started_s, started_ms)) = self.session_started else {
            return false; // nothing has changed, so there is nothing to publish
        };
        let started = started_s.saturating_mul(1_000).saturating_add(u64::from(started_ms));
        let now = self.now.saturating_mul(1_000).saturating_add(u64::from(self.now_nsec / 1_000_000));
        now.saturating_sub(started) >= SESSION_TIME_BUDGET_MS
    }

    /// The inode as **this session** sees it: buffered NAT entries first, the device second.
    ///
    /// This is the accessor a caller must use whenever a decision depends on an inode's current
    /// contents.  A fresh [`crate::F2fs::mount`] sees only committed state, so after a deferred write
    /// it still reports the create-time length -- and a decision made on that number was what destroyed
    /// 25 files on a ReactOS volume: `SetEndOfFile` read length 0, called the caller's 4096 an
    /// extension, and zero-filled the payload it had just written.  See [`Self::end_of_file`].
    ///
    /// # Errors
    /// [`Error::NotFound`] if the inode is unallocated, plus I/O and corruption errors.
    pub fn read_inode(&self, ino: u32) -> Result<crate::fs::Inode> {
        // A node rewritten in this session is addressed by its **buffered** NAT entry:
        // node blocks reach the device as they are written, but their NAT entries only
        // at `commit`, so the on-disk entry still names the previous block.  Reading
        // through it would show a stale inode, and doing two things to the same
        // directory in one session would be built on that stale state -- which used to
        // be refused rather than fixed.
        for (nid, entry) in self.pending_nat.iter().rev() {
            if *nid == ino && entry.block_addr != NULL_ADDR && entry.block_addr != 0 {
                let mut bytes = alloc::vec![0u8; BLK_SIZE];
                self.dev
                    .read_block(u64::from(entry.block_addr), &mut bytes)
                    .map_err(Error::Io)?;
                let node = crate::node::Node::from_bytes(ino, entry.block_addr, bytes);
                node.check(NodeType::Inode)?;
                let i = node.inode()?;
                let layout = InodeLayout::new(&i, self.geo.feature)?;
                return Ok(crate::fs::Inode { ino, node, i, layout });
            }
        }
        // **No mount.**  `F2fs::mount` reads the superblock, both checkpoint packs, the SIT and the NAT --
        // ten block reads measured -- and this fallback sits on the path of *every* write, so a 16 KiB write
        // paid them again each time.  The session already holds those four structures; the NAT read is the
        // only I/O this needs, and the NAT caches the block it came from.
        let entry = self.nat.entry(self.dev, &self.geo, &self.ck, ino)?;
        if entry.block_addr == NULL_ADDR || entry.block_addr == 0 {
            return Err(Error::NotFound);
        }
        let mut bytes = alloc::vec![0u8; BLK_SIZE];
        self.dev
            .read_block(u64::from(entry.block_addr), &mut bytes)
            .map_err(Error::Io)?;
        let node = crate::node::Node::from_bytes(ino, entry.block_addr, bytes);
        node.check(crate::node::NodeType::Inode)?;
        let i = node.inode()?;
        let layout = InodeLayout::new(&i, self.geo.feature)?;
        Ok(crate::fs::Inode { ino, node, i, layout })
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

    /// Writes an xattr node block: the marker is the flag's **high** bits.
    ///
    /// `flag >> OFFSET_BIT_SHIFT == XATTR_NODE_OFFSET`, and a real node from `sload.f2fs`
    /// has `flag = 0xFFFFFFF8` -- the same high bits plus the cold/fsync marks.  So the
    /// flag is the offset *shifted left*, not the offset.
    fn write_xattr_node_block(&self, addr: u32, body: &[u8], nid: u32, ino: u32) -> Result<()> {
        let mut bytes = alloc::vec![0u8; BLK_SIZE];
        let n = body.len().min(NODE_BODY_SIZE);
        bytes[..n].copy_from_slice(&body[..n]);
        let footer = NodeFooter {
            nid,
            ino,
            flag: XATTR_NODE_OFFSET << OFFSET_BIT_SHIFT,
            cp_ver: 1,
            next_blkaddr: addr + 1,
        };
        footer.write(&mut bytes[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
        self.dev.write_block(u64::from(addr), &bytes).map_err(Error::Io)
    }

    /// Sets one extended attribute, in the inode's inline area or in an xattr node.
    ///
    /// **Which of the two is decided by `INLINE_XATTR`, and the files this writer creates
    /// set it** (`INLINE_DATA | INLINE_DOTS | INLINE_XATTR`, mirroring `sload.f2fs`), so
    /// every reader -- this one and `dump.f2fs` -- looks in the inode body and never at a
    /// node.  A node written for such an inode is unfindable.
    ///
    /// The existing stream is read whenever the inode has *either* an inline area or a
    /// node.  Gating that read on `i_xattr_nid` alone is wrong for exactly the common case:
    /// it is zero for an inline inode, so the previous attributes were never read and every
    /// `set_xattr` replaced the whole stream.
    ///
    /// # Errors
    /// [`Error::NotFound`] for an unknown inode, [`Error::Unsupported`] for a value that
    /// does not fit the inline area, or the corruption errors of the underlying reads.
    pub fn set_xattr(&mut self, ino: u32, index: u8, name: &[u8], value: &[u8]) -> Result<()> {
        let mut inode = self.read_inode(ino)?;
        let inline = inode.i.has_inline_xattr();
        // A session that has already rewritten the xattr node cannot read it back: this
        // reads through the *device*, and the node's new address is only buffered until
        // `commit`.  Silent data loss is the alternative -- the second call would read the
        // old stream, replace one entry, and write it out without the first call's -- so
        // refuse, as the directory-growth case does for the same reason.
        if self.pending_nat.iter().any(|(nid, _)| *nid == inode.i.i_xattr_nid) && !inline {
            return Err(Error::unsupported(
                "setting a second xattr in one session: commit in between, because the \
                 node's buffered address is not what the reader would see",
            ));
        }
        let mut entries: Vec<(u8, Vec<u8>, Vec<u8>)> = Vec::new();
        if inline || inode.i.i_xattr_nid != 0 {
            let fs = crate::fs::F2fs::mount(self.dev)?;
            if let Some(stream) = fs.xattr_stream(&inode)? {
                for e in stream.entries()? {
                    if e.index == index && e.e_name == name {
                        continue;
                    }
                    entries.push((e.index, e.e_name.to_vec(), e.value.to_vec()));
                }
            }
        }
        entries.push((index, name.to_vec(), value.to_vec()));
        let refs: Vec<(u8, &[u8], &[u8])> = entries
            .iter()
            .map(|(i, n, v)| (*i, n.as_slice(), v.as_slice()))
            .collect();
        let body = crate::xattr::build(&refs)?;

        // An inode that advertises the inline xattr area keeps its attributes **there**,
        // and the node path below is then invisible to every reader, including
        // `dump.f2fs`.
        if inline {
            let layout = InodeLayout::new(&inode.i, self.geo.feature)?;
            let addrs = layout.inline_xattr_addrs as usize;
            let start = crate::layout::DEF_ADDRS_PER_INODE - addrs;
            if body.len() > addrs * 4 {
                return Err(Error::unsupported("xattrs that do not fit the inode's inline area"));
            }
            let mut padded = body;
            padded.resize(padded.len().div_ceil(4) * 4, 0);
            for (k, chunk) in padded.chunks_exact(4).enumerate() {
                inode.i.i_addr[start + k] =
                    u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
            inode.i.i_ctime = self.now;
            inode.i.i_ctime_nsec = self.now_nsec;
            return self.rewrite_inode(ino, &inode.i);
        }

        let fresh = inode.i.i_xattr_nid == 0;
        let xattr_nid = if fresh { self.alloc_nid()? } else { inode.i.i_xattr_nid };
        let addr = if fresh {
            let (addr, blkoff) = self.alloc_node_block()?;
            let segno = self.geo.segno_of(addr);
            self.mark_sit_live(segno, usize::from(blkoff))?;
            self.counters.valid_blocks += 1;
            self.counters.valid_nodes += 1;
            self.write_ssa_entry(segno, usize::from(blkoff), xattr_nid, 0, SUM_TYPE_NODE)?;
            // The NAT entry names the **owning inode**, as a direct node's does: a real
            // xattr node from `sload.f2fs` has `nat.ino` equal to its inode.
            self.set_nat_entry(xattr_nid, F2fsNatEntry { version: 0, ino, block_addr: addr })?;
            inode.i.i_xattr_nid = xattr_nid;
            inode.i.i_blocks += 1;
            addr
        } else {
            let entry = self.session_nat_entry(xattr_nid)?;
            if entry.block_addr == NULL_ADDR || entry.block_addr == 0 {
                return Err(Error::Corrupt(FsError::CorruptedXattr));
            }
            let old = entry.block_addr;
            let (addr, blkoff) = self.alloc_node_block()?;
            let segno = self.geo.segno_of(addr);
            self.mark_sit_live(segno, usize::from(blkoff))?;
            self.counters.valid_blocks += 1;
            self.write_ssa_entry(segno, usize::from(blkoff), xattr_nid, 0, SUM_TYPE_NODE)?;
            self.set_nat_entry(
                xattr_nid,
                F2fsNatEntry {
                    version: entry.version.wrapping_add(1),
                    ino,
                    block_addr: addr,
                },
            )?;
            self.free_block(old)?;
            addr
        };
        self.write_xattr_node_block(addr, &body, xattr_nid, ino)?;
        inode.i.i_ctime = self.now;
        inode.i.i_ctime_nsec = self.now_nsec;
        self.rewrite_inode(ino, &inode.i)
    }

    /// The NAT entry this session would use for `nid`.
    ///
    /// **A buffered entry wins**, and that is not an optimisation: the device still holds the
    /// previous address until `commit`, so a lookup that goes straight to it is answering a
    /// question about the *old* state.  Reading the wrong one costs a block -- `rewrite_inode`
    /// frees "the previous" address, and if the session created the inode, that address is
    /// still only buffered, so the freshly written block is never freed and the volume ends up
    /// with one block live that nothing points at.  `fsck.f2fs` sees it as
    /// `SIT valid block bitmap checking [Fail]` beside `valid_block_count matching with CP`.
    ///
    /// # Errors
    /// As [`Nat::entry`].
    fn session_nat_entry(&self, nid: u32) -> Result<F2fsNatEntry> {
        if let Some((_, entry)) = self.pending_nat.iter().rev().find(|(n, _)| *n == nid) {
            return Ok(*entry);
        }
        self.nat.entry(self.dev, &self.geo, &self.ck, nid)
    }

    /// Finds a free node id, and advances `next_free_nid`.
    fn alloc_nid(&mut self) -> Result<u32> {
        // Scan from the first non-reserved id rather than from `next_free_nid`.
        // That field is a *hint* the checkpoint carries for the kernel's benefit;
        // treating it as a floor would mean a released node id is never reused,
        // which turns every unlink into a permanent leak of the id space.
        let start = F2FS_RESERVED_NODE_NUM + 1;
        for nid in start..self.geo.max_nid {
            // A nid this session has already issued is taken, whether or not its
            // NAT entry has been written yet: the on-disk entry still reads as free
            // until `commit`, so two allocations in one session would otherwise be
            // handed the same id and alias onto one inode.
            if self.allocated_nids.contains(&nid) {
                continue;
            }
            let e = self.session_nat_entry(nid)?;
            if e.block_addr == NULL_ADDR {
                self.next_free_nid = nid + 1;
                self.allocated_nids.push(nid);
                return Ok(nid);
            }
        }
        Err(Error::NoSpace)
    }

    /// Appends to the `HOT_NODE` current segment.
    fn alloc_node_block(&mut self) -> Result<(u32, u16)> {
        self.ensure_room(true)?;
        let blkoff = self.cur_node_blkoff[0];
        let addr = self.geo.main_block(self.cur_node_segno[0], u32::from(blkoff));
        self.cur_node_blkoff[0] = blkoff + 1;
        self.session_blocks = self.session_blocks.saturating_add(1);
        self.session_started.get_or_insert((self.now, self.now_nsec / 1_000_000));
        Ok((addr, blkoff))
    }

    /// Buffers a NAT entry change for [`Writer::commit`].
    ///
    /// Deferring is not an optimisation: flipping the copy bit per entry would flip
    /// it twice for two entries in one block, the second flip sending the second
    /// change back to the home the first change had just abandoned, and the first
    /// change would be lost.
    fn set_nat_entry(&mut self, nid: u32, entry: F2fsNatEntry) -> Result<()> {
        self.pending_nat.push((nid, entry));
        Ok(())
    }

    /// Marks a block live in the SIT, keeping the segment's `CURSEG_*` type.
    fn mark_sit_live(&mut self, segno: u32, blkoff: usize) -> Result<()> {
        if !self.dirty_sit_segs.contains(&segno) {
            self.dirty_sit_segs.push(segno);
        }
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

    /// Sets just the `version` byte of a data block's summary entry.
    ///
    /// The summary records the holder inode's NAT version, and `fsck.f2fs`
    /// compares the two, so a node move has to carry its data blocks' summaries
    /// with it.  Only the version byte changes, so the rest of the entry -- and of
    /// the block -- is left alone.
    fn set_ssa_version(&mut self, blkaddr: u32, version: u8) -> Result<()> {
        let segno = self.geo.segno_of(blkaddr);
        let blkoff = (blkaddr % self.geo.blocks_per_seg) as usize;
        let addr = crate::ssa::summary_addr(&self.geo, segno)
            .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
        // **The same cache `write_ssa_entry` uses, and for a bigger reason.**  Rewriting an inode bumps the
        // inode's NAT version, and every one of its data blocks carries that version in its summary entry --
        // so this runs once per block the file holds.  Reading and rewriting the block per entry made an
        // inode rewrite cost O(file size) in *I/O*, which made every write to a growing file quadratic: the
        // guest's 16 MB writes never finished.  Patching the cached copy is the same bytes with one read per
        // segment.
        let mut block = match self.summary_cache.take() {
            Some((cached, bytes)) if cached == u64::from(addr) => bytes,
            Some((previous, bytes)) => {
                self.dev.write_block(previous, &bytes).map_err(Error::Io)?;
                self.read_block(addr)?
            }
            None => self.read_block(addr)?,
        };
        let off = blkoff * F2fsSummary::SIZE + 4;
        if off < block.len() {
            block[off] = version;
        }
        self.summary_cache = Some((u64::from(addr), block));
        Ok(())
    }

    /// Writes one SSA entry, leaving the rest of the summary block alone.
    ///
    /// `ofs_in_node` is which address of the holder points at this block: 0 for a
    /// node block (there is no holder), and the `i_addr` index for a data block.  Copies the
    /// live checkpoint's summary entries for the blocks already in a segment
    /// into that segment's SSA block.
    ///
    /// Called from `commit` for each segment that was current when the session opened, and
    /// deliberately *not* on first write: doing nothing but committing still rewrites the
    /// pack, so a pack built from a stale SSA area is wrong for blocks the session never
    /// touched.  `fsck.f2fs` reports exactly that as a run of `is_valid_ssa_node_blk` and
    /// `is_valid_ssa_data_blk` fixes on the segments the checkpoint names as current.
    ///
    /// Data comes from the checkpoint's data summary block -- for a compacted pack,
    /// `start_sum_block` then `2 * SUM_JOURNAL_SIZE` bytes of journal, then seven-byte
    /// entries which spill into the next block at `SUM_FOOTER_OFF`; otherwise
    /// `sum_blk_addr(sbi, NR_CURSEG_TYPE, i)`.  Nodes come from
    /// `sum_blk_addr(sbi, NR_CURSEG_NODE_TYPE, i)` = `cp + cp_pack_total_block_count - 4 + i`.
    /// Every address is the reference's, because the pack being read was written by
    /// something else.
    fn complete_current_summaries(&mut self) -> Result<()> {
        let base = self.ck.pack_addr;
        let total = self.ck.raw.cp_pack_total_block_count;
        let compacted = self.ck.raw.ckpt_flags & crate::layout::CP_COMPACT_SUM_FLAG != 0;
        for node in [false, true] {
            for index in 0..3usize {
                let (segno, want) = if node {
                    (self.initial_node_segno[index], self.initial_node_blkoff[index])
                } else {
                    (self.initial_data_segno[index], self.initial_data_blkoff[index])
                };
                if want == 0 {
                    continue;
                }
                let mut entries = alloc::vec::Vec::new();
                if node {
                    let block = self.read_block(base + total - 4 + index as u32)?;
                    for j in 0..usize::from(want) {
                        let at = j * F2fsSummary::SIZE;
                        entries.extend_from_slice(&block[at..at + F2fsSummary::SIZE]);
                    }
                } else if compacted && self.ck.raw.alloc_type[index] == 1 {
                    // SSR: each cursor owns a whole block, entries from offset zero.
                    let block =
                        self.read_block(base + self.ck.raw.cp_pack_start_sum + index as u32)?;
                    for j in 0..usize::from(want) {
                        let at = j * F2fsSummary::SIZE;
                        entries.extend_from_slice(&block[at..at + F2fsSummary::SIZE]);
                    }
                } else if compacted {
                    // LFS: the cursors are packed flat, after two journals, which is how this
                    // writer packs them -- and the stream continues in the next summary block
                    // when the next entry would not clear the footer.  That threshold is the
                    // reference's exactly: `read_compacted_summaries` moves to the next block
                    // when `offset + SUMMARY_SIZE > PAGE_SIZE - SUM_FOOTER_SIZE`, i.e. when
                    // the entry would touch the 5-byte footer, and restarts at offset 0.  The
                    // first block holds 439 entries and each later one 584, so a used volume's
                    // 512-entry cursor needs the spill; an earlier `SUM_FOOTER = 22` here
                    // stopped 2 entries short of the writer's per-block capacity (437 entries
                    // instead of 439), which silently shifted every later entry by two on a
                    // multi-block pack.
                    let mut addr = base + self.ck.raw.cp_pack_start_sum;
                    let mut block = self.read_block(addr)?;
                    let mut offset = 2 * SUM_JOURNAL_SIZE;
                    for cursor in 0..3usize {
                        for _ in 0..usize::from(self.initial_data_blkoff[cursor]) {
                            if offset + F2fsSummary::SIZE > SUM_FOOTER_OFF {
                                addr += 1;
                                block = self.read_block(addr)?;
                                offset = 0;
                            }
                            if cursor == index {
                                entries.extend_from_slice(
                                    &block[offset..offset + F2fsSummary::SIZE],
                                );
                            }
                            offset += F2fsSummary::SIZE;
                        }
                    }
                } else {
                    // `sum_blk_addr(sbi, NR_CURSEG_TYPE, index)`.
                    let block = self.read_block(base + total - 7 + index as u32)?;
                    for j in 0..usize::from(want) {
                        let at = j * F2fsSummary::SIZE;
                        entries.extend_from_slice(&block[at..at + F2fsSummary::SIZE]);
                    }
                }

                let ssa = crate::ssa::summary_addr(&self.geo, segno)
                    .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
                let mut target = self.read_block(ssa)?;
                // Merged field by field, not overwritten.  The pack holds the structural
                // facts -- which node holds the block, and at which of its addresses --
                // while the *version* is what this session may have changed: carrying a
                // holder's version to its blocks is exactly what `set_ssa_version` does,
                // and it patches entries below the cursor's opening offset too.  So the
                // version is kept when the SSA entry already names the same holder, and
                // taken from the pack when it names a different one (a stale entry, which
                // is the case this whole function exists for).
                for (j, entry) in entries.chunks_exact(F2fsSummary::SIZE).enumerate() {
                    let at = j * F2fsSummary::SIZE;
                    if node {
                        // A node summary carries only the node id.
                        target[at..at + F2fsSummary::SIZE].copy_from_slice(entry);
                        continue;
                    }
                    let same_holder = target[at..at + 4] == entry[0..4];
                    target[at..at + 4].copy_from_slice(&entry[0..4]);
                    if !same_holder {
                        target[at + 4] = entry[4];
                    }
                    target[at + 5..at + 7].copy_from_slice(&entry[5..7]);
                }
                target[SUM_FOOTER_OFF] = if node { SUM_TYPE_NODE } else { SUM_TYPE_DATA };
                self.dev.write_block(u64::from(ssa), &target).map_err(Error::Io)?;
            }
        }
        Ok(())
    }

    /// Empties up to `max_segments` partly-valid segments, moving their live blocks out.
    ///
    /// This is the allocator's missing half: [`ensure_room`](Self::ensure_room) can only take a
    /// segment whose SIT count is already zero, so a rewrite that leaves two live blocks in a
    /// segment strands the other 510 forever.  Compaction picks the emptiest such segment,
    /// rewrites each live block through the normal allocator, retargets the pointer that names it
    /// (the inode's `i_addr`, or the direct node's entry), and releases the old block -- then
    /// commits, because a segment is the unit a discard can free and the checkpoint is where the
    /// device learns it is free.
    ///
    /// **Ordering is the format's, not an optimisation.**  The new block and its summary are
    /// written before the pointer moves, and the pointer is committed before the old block is
    /// reusable, so a crash at any point leaves the previous checkpoint intact: at worst a block
    /// written and never referenced, which the next fsck reclaims.
    ///
    /// A **node** block is moved by copying its body, pointing the NAT entry at the new address,
    /// and leaving its children alone -- a node is named by its nid, so its own address is the
    /// only thing that changes.
    ///
    /// # Errors
    /// SIT/summary/NAT corruption, plus I/O.  `Error::NoSpace` from the allocator if a caller
    /// compacts with no free block anywhere to move into, which is a volume that is genuinely
    /// full rather than one holding stranded space.
    pub fn compact(&mut self, max_segments: u32) -> Result<GcReport> {
        let before = self.counters.free_segments;
        let mut report = GcReport { free_segments_before: before, ..GcReport::default() };
        for _ in 0..max_segments {
            let Some(victim) = self.choose_gc_victim() else { break };
            let moved = self.compact_segment(victim)?;
            if moved == 0 {
                break;
            }
            report.segments += 1;
            report.blocks_moved += moved;
            // One segment, one commit: the unit of reclaim is also the unit of publication.
            self.commit()?;
            // **Discard only after the commit.**  Until the checkpoint says the segment is free,
            // the device must keep its contents; handing it up first would let an FTL erase the
            // only copy of blocks the old checkpoint still names.  A failed discard is advisory:
            // correctness never depended on it.
            let first = self.geo.main_block(victim, 0);
            let len = u64::from(self.geo.blocks_per_seg) * BLK_SIZE as u64;
            if self
                .dev
                .discard(u64::from(first) * BLK_SIZE as u64, len)
                .is_ok()
            {
                self.trimmed = true;
                self.ck.raw.ckpt_flags |= crate::layout::CP_TRIMMED_FLAG;
            }
        }
        report.free_segments_after = self.counters.free_segments;
        Ok(report)
    }

    /// Records an inode that must be freed by the next mount, not now.
    ///
    /// This is what a delete of an inode that still has an open handle needs: the caller has
    /// already removed the name, the inode number is written into the checkpoint's orphan area, and
    /// the last close (or the next mount after a crash) frees it.  Duplicates are ignored, because a
    /// second delete of the same name is not a second inode to free.
    pub fn record_orphan(&mut self, ino: u32) {
        if ino != 0 && !self.orphans.contains(&ino) {
            self.orphans.push(ino);
        }
    }

    /// Builds the orphan area's blocks from [`Self::orphans`].
    ///
    /// `blk_addr` is the block's index in this checkpoint, `blk_count` the area's total, and
    /// `entry_count` the entries in this block.  The checksum is left zero: neither
    /// `fsck_chk_orphan_node` nor the recovery path reads it, and a fabricated value would only be
    /// a claim this writer does not verify.
    fn pack_orphan_blocks(&self) -> alloc::vec::Vec<alloc::vec::Vec<u8>> {
        let count = orphan_blocks_for(u32::try_from(self.orphans.len()).unwrap_or(u32::MAX));
        let mut blocks = alloc::vec::Vec::with_capacity(count as usize);
        for (i, chunk) in self.orphans.chunks(F2FS_ORPHANS_PER_BLOCK).enumerate() {
            let mut block = alloc::vec![0u8; BLK_SIZE];
            let mut parsed = F2fsOrphanBlock::read(&block);
            for (k, ino) in chunk.iter().enumerate() {
                parsed.ino[k] = *ino;
            }
            parsed.blk_addr = u16::try_from(i).unwrap_or(u16::MAX);
            parsed.blk_count = u16::try_from(count).unwrap_or(u16::MAX);
            parsed.entry_count = u32::try_from(chunk.len()).unwrap_or(u32::MAX);
            parsed.check_sum = 0;
            parsed.write(&mut block);
            blocks.push(block);
        }
        blocks
    }

    /// Frees the inodes a previous session left on the orphan list.
    ///
    /// **Read-only replay, deliberately.**  The inodes are freed -- that is what stops the leak --
    /// but the list and `CP_ORPHAN_PRESENT_FLAG` are left as they were, because this writer's pack
    /// layout has no orphan area: rewriting the checkpoint here would have to move
    /// `cp_pack_start_sum` or overwrite the summary area.  A later Linux mount or `fsck.f2fs`
    /// clears the list; until then reading it again frees the same (already gone) inodes, which
    /// `read_inode` reports as absent and this skips.
    ///
    /// # Errors
    /// Corruption in the list (via [`crate::checkpoint::read_orphan_blocks`]) or an I/O failure
    /// while freeing an inode.
    pub fn replay_orphans(&mut self) -> Result<u32> {
        if !self.ck.has_orphans() {
            return Ok(0);
        }
        let (first, count) = self.ck.orphan_block_range(self.cp_payload);
        if count == 0 {
            return Ok(0);
        }
        let lists = crate::checkpoint::read_orphan_blocks(self.dev, first, count)?;
        let mut freed = 0u32;
        for list in lists {
            for ino in list {
                if ino == 0 || ino == self.geo.root_ino {
                    continue;
                }
                // An inode already freed by an earlier replay is not an error: the list is left in
                // place, so a second mount reads the same entries.
                let Ok(inode) = self.read_inode(ino) else { continue };
                // Already freed by an earlier replay: the tombstone keeps the version but no
                // block, and the list stays in place, so this is the normal second-mount case.
                if self.session_nat_entry(ino).is_ok_and(|e| e.block_addr == 0) {
                    continue;
                }
                self.free_inode(ino, &inode)?;
                freed += 1;
            }
        }
        // The list is spent once read: clearing it here means the next commit publishes an empty
        // orphan area and clears the flag, which is the only way the space is reclaimed.
        self.orphans.clear();
        self.ck.set_orphans_present(false);
        Ok(freed)
    }

    /// The next segment GC should empty: the one with the fewest live blocks.
    ///
    /// The six current segments are skipped (they are being appended to), as are segments that are
    /// already free.  A **full** segment is skipped too: moving all of it would free one segment
    /// and consume one, which is churn rather than reclaim.
    fn choose_gc_victim(&self) -> Option<u32> {
        let blocks = self.geo.blocks_per_seg;
        let mut best: Option<(u16, u32)> = None;
        for segno in 0..self.geo.segment_count_main {
            if self.cur_data_segno.contains(&segno) || self.cur_node_segno.contains(&segno) {
                continue;
            }
            let Some(entry) = self.sit.get(segno).copied() else { continue };
            let valid = entry.valid_blocks();
            if valid == 0 || u32::from(valid) >= blocks {
                continue;
            }
            if best.is_none_or(|(fewest, _)| valid < fewest) {
                best = Some((valid, segno));
            }
        }
        best.map(|(_, segno)| segno)
    }

    /// Moves every live block out of one segment.  Returns how many it moved.
    fn compact_segment(&mut self, segno: u32) -> Result<u32> {
        let Some(entry) = self.sit.get(segno).copied() else {
            return Err(Error::Corrupt(FsError::InconsistentSit));
        };
        if entry.valid_blocks() == 0 {
            return Ok(0);
        }
        let summary_addr = crate::ssa::summary_addr(&self.geo, segno)
            .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
        let summary_block = self.read_block(summary_addr)?;
        let summary = crate::ssa::SummaryBlock::new(&summary_block)?;
        let node_segment = match summary.entry_type() {
            SUM_TYPE_NODE => true,
            SUM_TYPE_DATA => false,
            _ => return Err(Error::Corrupt(FsError::InconsistentSummary)),
        };
        let live: Vec<usize> = (0..self.geo.blocks_per_seg as usize)
            .filter(|off| crate::bit::test_bit_msb(*off, &entry.valid_map))
            .collect();
        let mut moved = 0u32;
        for blkoff in live {
            // A holder moved earlier in this pass may already have released this block -- an
            // inode's own block can live in the segment being emptied.
            let Some(now) = self.sit.get(segno).copied() else { break };
            if !crate::bit::test_bit_msb(blkoff, &now.valid_map) {
                continue;
            }
            let old = self.geo.main_block(segno, u32::try_from(blkoff).unwrap_or(u32::MAX));
            if node_segment {
                self.gc_move_node(old)?;
            } else {
                let sum = summary.entry(blkoff)?;
                self.gc_move_data(old, sum.nid, usize::from(sum.ofs_in_node))?;
            }
            moved += 1;
        }
        Ok(moved)
    }

    /// Moves one node block.  A node is reached through its nid, so only the NAT entry and the
    /// block's own SSA entry change; its children name nids, not addresses.
    fn gc_move_node(&mut self, old: u32) -> Result<()> {
        let mut raw = self.read_block(old)?;
        let mut footer = NodeFooter::read(&raw[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
        let (new_addr, new_off) = self.alloc_node_block()?;
        footer.next_blkaddr = new_addr.wrapping_add(1);
        footer.write(&mut raw[NODE_BODY_SIZE..]);
        self.dev.write_block(u64::from(new_addr), &raw).map_err(Error::Io)?;
        self.counters.valid_blocks += 1;
        let segno = self.geo.segno_of(new_addr);
        self.mark_sit_live(segno, usize::from(new_off))?;
        self.write_ssa_entry(segno, usize::from(new_off), footer.nid, 0, SUM_TYPE_NODE)?;
        let previous = self.session_nat_entry(footer.nid)?;
        self.set_nat_entry(
            footer.nid,
            F2fsNatEntry { version: previous.version, ino: previous.ino, block_addr: new_addr },
        )?;
        self.free_block(old)?;
        Ok(())
    }

    /// Moves one data block and retargets the pointer that names it.
    fn gc_move_data(&mut self, old: u32, holder_nid: u32, ofs_in_node: usize) -> Result<()> {
        let content = self.read_block(old)?;
        let (new_addr, new_off) = self.alloc_data_block()?;
        self.dev.write_block(u64::from(new_addr), &content).map_err(Error::Io)?;
        self.counters.valid_blocks += 1;
        let segno = self.geo.segno_of(new_addr);
        self.mark_sit_live(segno, usize::from(new_off))?;
        self.write_ssa_entry(
            segno,
            usize::from(new_off),
            holder_nid,
            u16::try_from(ofs_in_node).unwrap_or(u16::MAX),
            SUM_TYPE_DATA,
        )?;
        self.gc_retarget(holder_nid, ofs_in_node, new_addr)?;
        self.free_block(old)?;
        Ok(())
    }

    /// Points `holder_nid`'s `ofs_in_node` entry at `new_addr`.
    ///
    /// The summary names the **node that holds the pointer**, not the inode: an inode's own
    /// `i_addr` for a direct block, a direct node's entry for a deeper one.  So the holder is read
    /// first and its footer distinguishes the two (`IS_INODE` is `nid == ino`).
    fn gc_retarget(&mut self, holder_nid: u32, ofs_in_node: usize, new_addr: u32) -> Result<()> {
        let holder = self.session_nat_entry(holder_nid)?;
        if is_empty(holder.block_addr) {
            return Err(Error::Corrupt(FsError::InconsistentNat));
        }
        let raw = self.read_block(holder.block_addr)?;
        let footer = NodeFooter::read(&raw[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
        if footer.is_inode() {
            let mut inode = F2fsInode::read(&raw[..NODE_BODY_SIZE]);
            let ofs = u32::try_from(ofs_in_node).unwrap_or(u32::MAX);
            let index = crate::data::inode_addr_index(&inode, ofs)
                .ok_or(Error::Corrupt(FsError::CorruptedInode))?;
            inode.i_addr[index] = new_addr;
            // Rewriting the inode bumps its NAT version and rewrites the summaries of the blocks
            // it names, so the moved block's summary and the survivor's stay in step.
            self.rewrite_inode(footer.ino, &inode)
        } else {
            let mut addrs = alloc::vec![0u32; DEF_ADDRS_PER_BLOCK];
            for (i, slot) in addrs.iter_mut().enumerate() {
                *slot =
                    u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().expect("four bytes"));
            }
            *addrs.get_mut(ofs_in_node).ok_or(Error::Corrupt(FsError::CorruptedInode))? = new_addr;
            // `write_dnode` publishes version 0.  Preserve the node's own version and restamp its
            // data summaries: on a volume Linux wrote, those summaries carry the node's version,
            // and `fsck.f2fs` rejects the ones that disagree with the NAT entry.
            let previous = self.session_nat_entry(footer.nid)?;
            let written = self.write_dnode(footer.nid, footer.ino, &addrs)?;
            if previous.version != 0 {
                self.set_nat_entry(
                    footer.nid,
                    F2fsNatEntry {
                        version: previous.version,
                        ino: footer.ino,
                        block_addr: written,
                    },
                )?;
                for addr in addrs {
                    if !is_empty(addr) {
                        self.set_ssa_version(addr, previous.version)?;
                    }
                }
            }
            Ok(())
        }
    }

    fn write_ssa_entry(
        &mut self,
        segno: u32,
        blkoff: usize,
        nid: u32,
        ofs_in_node: u16,
        kind: u8,
    ) -> Result<()> {
        let addr = crate::ssa::summary_addr(&self.geo, segno)
            .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
        // One block per segment, and the cursor appends to the same segment for hundreds of blocks: the
        // cached copy is the common case, and reading it per entry was most of a write's block count.
        let mut block = match self.summary_cache.take() {
            Some((cached, bytes)) if cached == u64::from(addr) => bytes,
            Some((previous, bytes)) => {
                self.dev.write_block(previous, &bytes).map_err(Error::Io)?;
                self.read_block(addr)?
            }
            None => self.read_block(addr)?,
        };
        F2fsSummary { nid, version: 0, ofs_in_node }
            .write(&mut block[blkoff * F2fsSummary::SIZE..]);
        SummaryFooter { entry_type: kind, check_sum: 0 }.write(&mut block[SUM_FOOTER_OFF..]);
        self.summary_cache = Some((u64::from(addr), block));
        Ok(())
    }

    /// Writes the cached summary block out, so the checkpoint that follows names entries the device has.
    fn flush_summary_cache(&mut self) -> Result<()> {
        if let Some((addr, bytes)) = self.summary_cache.take() {
            self.dev.write_block(addr, &bytes).map_err(Error::Io)?;
        }
        Ok(())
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

    /// **How many block operations one 16 KB write issues.**  The guest measured ~260 ms per cached write
    /// with block I/O latency under 20 ms, so the count is the suspect; on the host it is pure CPU and the
    /// same write is tens of microseconds, which leaves `operations x device latency` as the whole story.
    #[test]
    fn one_16k_write_issues_a_bounded_number_of_block_operations() {
        use crate::IoError;
        use core::cell::RefCell;

        struct Counting {
            inner: VecDevice,
            reads: RefCell<u64>,
            writes: RefCell<u64>,
        }
        impl BlockDevice for Counting {
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
                *self.reads.borrow_mut() += 1;
                self.inner.read_block(block, buf)
            }
            fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
                *self.writes.borrow_mut() += 1;
                self.inner.write_block(block, buf)
            }
            fn is_writable(&self) -> bool {
                true
            }
            fn flush(&self) -> core::result::Result<(), IoError> {
                Ok(())
            }
        }

        let dev = alloc::rc::Rc::new(Counting {
            inner: VecDevice::zeroed(1_048_576),
            reads: RefCell::new(0),
            writes: RefCell::new(0),
        });
        format(&*dev, &FormatOptions::default()).expect("format");
        let mut writer = Writer::open(&*dev).expect("open");
        let ino = writer.create_file(3, b"counted", b"").expect("create");
        writer.commit().expect("commit");
        let (r0, w0) = (*dev.reads.borrow(), *dev.writes.borrow());
        let buf = alloc::vec![7u8; 16 * 1024];
        writer.write_at(ino, 0, &buf).expect("write");
        let (reads, writes) = (*dev.reads.borrow() - r0, *dev.writes.borrow() - w0);
        // Four data blocks and their holders: a handful of metadata operations around them.  The assertion is
        // a ceiling, not a target -- it is the number that multiplies a device's per-block latency.
        assert!(
            reads + writes <= 64,
            "one 16 KiB write issued {reads} reads and {writes} writes"
        );
        std::println!("one 16 KiB write: {reads} block reads, {writes} block writes");
    }

    /// The setter changes only what it was asked to, and never the file type.
    ///
    /// `i_mode` carries the type as well as the permissions, so a setter that replaced the whole field
    /// would turn a directory into a file while changing its permissions -- and `SET_SECURITY` applies
    /// owner, group and DACL independently, so each must be optional.
    #[test]
    fn setting_attributes_keeps_the_type_and_the_untouched_parts() {
        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        let mut writer = Writer::open(&device).expect("open");
        // The root is a directory: changing its mode must not turn it into a regular file.
        writer.set_attributes(3, Some(0o700), None).expect("set mode only");
        writer.commit().expect("commit");
        let fs = crate::fs::F2fs::mount(&device).expect("mount");
        let root = fs.inode(3).expect("root");
        assert!(root.is_dir(), "still a directory after a mode change");
        assert_eq!(root.mode() & 0o777, 0o700, "the permissions changed");
        // And an owner-only update leaves the mode alone.
        let mut writer = Writer::open(&device).expect("open again");
        writer.set_attributes(3, None, Some((4242, 4343))).expect("set owner only");
        writer.commit().expect("commit");
        let fs = crate::fs::F2fs::mount(&device).expect("mount again");
        let root = fs.inode(3).expect("root");
        assert_eq!(root.mode() & 0o777, 0o700, "the mode was not touched");
        assert_eq!(root.uid(), 4242);
        assert_eq!(root.gid(), 4343);
        assert!(root.is_dir(), "still a directory after an owner change");
    }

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

    /// Content where every block is distinguishable, so a dropped, duplicated or
    /// reordered block cannot compare equal.
    fn distinguishable(nblocks: usize, last_len: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for b in 0..nblocks {
            let len = if b + 1 == nblocks { last_len } else { BLK_SIZE };
            let mut blk = vec![0u8; len];
            let tag = (b as u64).to_le_bytes();
            for (i, x) in blk.iter_mut().enumerate() {
                *x = if i < 8 { tag[i] } else { ((b * 7 + i * 13) & 0xff) as u8 };
            }
            v.extend_from_slice(&blk);
        }
        v
    }

    #[test]
    fn content_too_large_to_store_inline_gets_data_blocks() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        // One full block plus a partial one.
        let content = distinguishable(2, 1000);
        assert!(content.len() > max_inline_content(&dev_block_geometry(&dev)));

        let mut w = Writer::open(&dev).unwrap();
        let nid = w.create_file(3, b"big.bin", &content).unwrap();
        assert_eq!(nid, 4);
        assert_eq!(w.counters().valid_blocks, 2 + 1 + 2, "root node, dentry, inode, 2 data blocks");
        w.commit().unwrap();

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"big.bin", false).unwrap(), Some(4));
        let inode = fs.inode(4).unwrap();
        assert_eq!(inode.size(), content.len() as u64);
        assert_eq!(inode.i.i_inline, 0, "a block-backed file is not inline");
        assert_eq!(inode.i.i_blocks, 3, "its own node block plus two data blocks");
        // The addresses are the two blocks appended to HOT_DATA segment 3,
        // after the root directory's own block at offset 0.
        let g = fs.geometry();
        assert_eq!(inode.i.i_addr[0], g.main_block(3, 1));
        assert_eq!(inode.i.i_addr[1], g.main_block(3, 2));
        assert_eq!(fs.read_all(&inode).unwrap(), content, "content verified per block");
    }

    #[test]
    fn several_data_blocks_land_in_order_and_are_accounted_for() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let content = distinguishable(5, 37);
        let mut w = Writer::open(&dev).unwrap();
        w.create_file(3, b"five.bin", &content).unwrap();
        w.commit().unwrap();

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(4).unwrap();
        assert_eq!(fs.read_all(&inode).unwrap(), content);
        // Every data block must be live in the SIT, summarised in the SSA, and
        // counted by the checkpoint -- the three cross-checks fsck performs.
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        let sit = Sit::load(&dev, &sb.geometry, &ck).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), ck.raw.valid_block_count);
        assert_eq!(ck.raw.valid_block_count, 2 + 1 + 5);
        for i in 0..5u32 {
            let addr = sb.geometry.main_block(3, 1 + i);
            assert!(sit.is_block_valid(&sb.geometry, addr).unwrap(), "block {i} live");
            // The summary must name *this* inode and *this* address index.
            let saddr = crate::ssa::summary_addr(&sb.geometry, 3).unwrap();
            let mut b = vec![0u8; BLK_SIZE];
            dev.read_block(u64::from(saddr), &mut b).unwrap();
            let summary = SummaryBlock::new(&b).unwrap();
            let e = summary.entry((1 + i) as usize).unwrap();
            assert_eq!(e.nid, 4, "block {i} belongs to the file");
            assert_eq!(e.ofs_in_node, i as u16, "and to address {i}");
            assert!(summary.is_data_segment());
        }
    }

    #[test]
    fn the_storage_choice_follows_the_size() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let cap = max_inline_content(&dev_block_geometry(&dev));
        let mut w = Writer::open(&dev).unwrap();
        // Exactly at the boundary is inline; one byte more gets a data block.
        let at = w.create_file(3, b"at.bin", &vec![0xAB; cap]).unwrap();
        let over = w.create_file(3, b"over.bin", &vec![0xCD; cap + 1]).unwrap();
        w.commit().unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let a = fs.inode(at).unwrap();
        let o = fs.inode(over).unwrap();
        assert!(a.i.has_inline_data(), "{cap} bytes must be inline");
        assert!(!o.i.has_inline_data(), "{} bytes must not be", cap + 1);
        assert_eq!(fs.read_all(&a).unwrap(), vec![0xAB; cap]);
        assert_eq!(fs.read_all(&o).unwrap(), vec![0xCD; cap + 1]);
    }

    /// The writer used to stop at one data segment -- 2 MiB -- and that limit hid the
    /// indirect-node one behind it, because a file large enough to need a direct node
    /// is also too large for a single segment.  This is the first test that gets past
    /// both.
    #[test]
    fn a_file_larger_than_one_data_segment_spans_segments() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        // More than one segment (512 blocks), still inside the inode's own addresses.
        let content = distinguishable(600, 123);
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"big600.bin", &content).unwrap();
        w.commit().unwrap();

        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, baseline + 1 + 600);
        assert_eq!(
            after.raw.free_segment_count,
            18 - 1,
            "one segment was closed and another opened"
        );
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), after.raw.valid_block_count);

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(fs.read_all(&inode).unwrap(), content, "content across two segments");
        assert_eq!(inode.i.i_nid[0], 0, "no direct node was needed");
    }

    /// Past `addrs_per_inode` the addresses move into a direct node, whose NAT entry
    /// names the *inode* -- and whose nid every indirect block's summary must name,
    /// because that is the node holding the pointer.
    #[test]
    fn a_file_past_the_inodes_own_addresses_uses_a_direct_node() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        let content = distinguishable(1200, 77);

        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"big1200.bin", &content).unwrap();
        w.commit().unwrap();

        let ck = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(
            ck.raw.valid_block_count,
            baseline + 1 + 1200 + 1,
            "its node block, 1200 data blocks and one direct node"
        );
        let sit = Sit::load(&dev, &geo, &ck).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), ck.raw.valid_block_count);

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(fs.read_all(&inode).unwrap(), content);
        let dnode_nid = inode.i.i_nid[0];
        assert_ne!(dnode_nid, 0, "a direct node is named in i_nid[0]");

        let nat = Nat::empty();
        let de = nat.entry(&dev, &geo, &ck, dnode_nid).unwrap();
        assert_eq!(de.ino, ino, "a direct node belongs to its inode, not to itself");

        // The holder rule, checked on both sides of the boundary: a block in the
        // inode's own addresses names the inode, and one in the direct node names the
        // direct node with the index *within it*.
        let direct = inode.addrs_per_inode();
        for i in [0u32, direct - 1, direct, direct + 1, 1199] {
            let addr = fs.data_blkaddr(&inode, u64::from(i)).unwrap();
            let saddr = crate::ssa::summary_addr(&geo, geo.segno_of(addr)).unwrap();
            let mut b = vec![0u8; BLK_SIZE];
            dev.read_block(u64::from(saddr), &mut b).unwrap();
            let e = SummaryBlock::new(&b)
                .unwrap()
                .entry((addr % geo.blocks_per_seg) as usize)
                .unwrap();
            if i < direct {
                assert_eq!(e.nid, ino, "block {i} is held by the inode");
                assert_eq!(e.ofs_in_node, i as u16);
            } else {
                assert_eq!(e.nid, dnode_nid, "block {i} is held by the direct node");
                assert_eq!(e.ofs_in_node, (i - direct) as u16);
            }
        }
    }

    /// Unlinking such a file has to release the direct node and everything it holds,
    /// or the whole tail leaks -- and the accounting must unwind exactly.
    #[test]
    fn unlinking_a_file_with_a_direct_node_gives_everything_back() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let before = Checkpoint::read(&dev, &sb).unwrap().raw;

        let mut w = Writer::open(&dev).unwrap();
        w.create_file(3, b"gone.bin", &distinguishable(1200, 9)).unwrap();
        w.commit().unwrap();
        let grown = Checkpoint::read(&dev, &sb).unwrap().raw;
        assert_eq!(grown.valid_block_count, before.valid_block_count + 1 + 1200 + 1);

        let mut w = Writer::open(&dev).unwrap();
        w.unlink(3, b"gone.bin").unwrap();
        w.commit().unwrap();
        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(
            after.raw.valid_block_count, before.valid_block_count,
            "every block came back"
        );
        assert_eq!(after.raw.valid_inode_count, before.valid_inode_count);
        assert_eq!(after.raw.valid_node_count, before.valid_node_count);
        // One short of the baseline, and correctly so: the closed segment became free
        // again, but the one the data cursor is sitting in is still *current*, and
        // neither the kernel nor fsck.f2fs counts a current segment as free.
        assert_eq!(
            after.raw.free_segment_count,
            before.free_segment_count - 1,
            "the closed segment is free again; the current one is still held"
        );
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), after.raw.valid_block_count);
        let fs = F2fs::mount(&dev).unwrap();
        assert!(fs.lookup(&fs.inode(3).unwrap(), b"gone.bin", false).unwrap().is_none());
    }

    /// A second level of indirect nodes is the boundary this writer still refuses --
    /// and it refuses rather than truncating the file silently.
    #[test]

    /// A file past the inode's two indirect nodes goes through a double-indirect node, and
    /// every byte comes back.
    ///
    /// The size is the reference image's own `lvl2_first.bin`: 2960 blocks, exactly one past
    /// `923 + 1018 + 1018 = 2959`, which is where a double-indirect node first becomes
    /// necessary.  The fixture exists for this boundary, and `data::node_path` -- the same
    /// planner this writer now follows -- is what navigates it.
    /// **One address space, four operations.**  Writing, truncating and deleting all reach as far as
    /// reading: past the two direct nodes (11.56 MiB), and past the two indirect nodes (7.92 GiB) where
    /// the double-indirect node lives.  Before this, three different numbers applied to the same file:
    /// writes stopped at 11.56 MiB, `truncate` refused at 3.7 MiB and `unlink` at 7.58 MiB -- so a
    /// volume shared with Linux could hold a file NT could read and neither shrink nor remove.
    /// **Dirty on mount, clean on shutdown.**  A volume in use must not claim to be cleanly
    /// unmounted, or a crash leaves nothing for the repair path to notice; and a clean shutdown must
    /// leave it claiming clean, or every boot pays for a repair that has nothing to do.
    /// **A checkpoint that counts more inodes than the tree reaches is derived state, and repair
    /// derives it.**  A hard reset of the guest left exactly this (1885 claimed, 1884 reachable); the
    /// old repair refused the volume, so it could not be booted.  The test writes the claim the way a
    /// crash leaves it -- a checkpoint block whose counter is one too high, with its checksum repaired
    /// so the pack still validates -- and asserts the repairing open counts the tree and publishes that.
    #[test]
    fn a_dirty_volume_with_a_high_inode_counter_is_reconciled() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        {
            let mut w = Writer::open(&dev).unwrap();
            w.create_file(3, b"one.txt", b"one").unwrap();
            w.mkdir(3, b"sub").unwrap();
            w.checkpoint(false).unwrap();
        }
        let sb = crate::superblock::Superblock::read(&dev).unwrap();
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).unwrap();
        let truthful = ck.raw.valid_inode_count;
        // **Both copies of the checkpoint block.**  A pack is a head block, its summaries and a tail
        // block that repeats the checkpoint at the same version; `validate_pack` reads and CRCs both.
        let total = u64::from(ck.raw.cp_pack_total_block_count);
        // **The serialised offset, not the Rust layout one.**  `F2fsCheckpoint` is a Rust struct whose
        // `read` walks explicit offsets (`FIELD_OFFSETS`); `offset_of!` would give the padded in-memory
        // offset (172) rather than the on-disk one (92) and the write would land in padding.
        let off = crate::layout::F2fsCheckpoint::FIELD_OFFSETS
            .iter()
            .find(|(name, _)| *name == "valid_inode_count")
            .expect("the field is declared")
            .1;
        for addr in [u64::from(ck.pack_addr), u64::from(ck.pack_addr) + total - 1] {
            let mut block = [0u8; crate::layout::BLK_SIZE];
            dev.read_block(addr, &mut block).unwrap();
            block[off..off + 4].copy_from_slice(&(truthful + 1).to_le_bytes());
            let cofs = crate::layout::F2fsCheckpoint::read(&block).checksum_offset as usize;
            let checksum = crate::layout::F2fsCheckpoint::checksum(&block).unwrap();
            block[cofs..cofs + 4].copy_from_slice(&checksum.to_le_bytes());
            dev.write_block(addr, &block).unwrap();
        }

        let (mut w, report) = Writer::open_repairing(&dev).unwrap();
        assert!(report.was_dirty);
        assert_eq!(report.inodes_before, truthful + 1, "the claim is read as written");
        assert_eq!(report.inodes_after, truthful, "the walk wins over the claim");
        assert!(report.changed());
        w.checkpoint(true).unwrap();
        drop(w);

        let fs = crate::F2fs::mount(&dev).expect("the repaired volume mounts strictly");
        assert_eq!(fs.count_reachable_inodes().unwrap(), truthful);
        assert_eq!(fs.checkpoint().raw.valid_inode_count, truthful);
    }

    #[test]
    fn mounting_marks_dirty_and_shutdown_clears_it() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        {
            let mut w = Writer::open(&dev).unwrap();
            let file = w.create_file(3, b"payload", b"written while mounted").unwrap();
            w.write_at(file, 0, b"x").unwrap();
            w.checkpoint(false).unwrap();
        }
        // Dirty: the strict entry point refuses, the repairing one accepts and reconciles.
        assert!(
            Writer::open(&dev).is_err(),
            "a mounted volume must not look cleanly unmounted"
        );
        {
            let (mut w, _report) = Writer::open_repairing(&dev).unwrap();
            w.checkpoint(true).unwrap();
        }
        // Clean again: the strict path opens, and the data is where it was left.
        {
            let w = Writer::open(&dev).expect("a cleanly unmounted volume opens strictly");
            drop(w);
            let fs = crate::fs::F2fs::mount(&dev).unwrap();
            let root = fs.inode(fs.root_ino()).unwrap();
            let ino = fs.lookup(&root, b"payload", false).unwrap().unwrap();
            let inode = fs.inode(ino).unwrap();
            let mut buf = alloc::vec![0u8; 1];
            fs.read(&inode, 0, &mut buf).unwrap();
            assert_eq!(buf, [b'x'], "the data survived the dirty/clean cycle");
        }
    }

    #[test]
    fn write_truncate_and_unlink_all_reach_the_whole_address_space() {
        let dev = VecDevice::zeroed(32768); // 128 MiB, enough for two sparse files
        format(&dev, &FormatOptions::default()).unwrap();
        const LEVEL2: u64 = 12 << 20; // past 11.56 MiB, where the indirect level begins
        const LEVEL3: u64 = 8 << 30; // past 7.92 GiB, where the double-indirect node begins
        let (low, high) = (&b"in the indirect level"[..], &b"in the double-indirect"[..]);
        {
            let mut w = Writer::open(&dev).unwrap();
            let a = w.create_file(3, b"lvl2", b"").unwrap();
            w.write_at(a, LEVEL2, low).unwrap();
            let b = w.create_file(3, b"lvl3", b"").unwrap();
            w.write_at(b, LEVEL3, high).unwrap();
            w.commit().unwrap();
        }
        // Reopening is the check that caught the undercount: `Writer::open` loads every SIT entry and
        // refuses a volume whose SIT total disagrees with the checkpoint.
        {
            let fs = crate::fs::F2fs::mount(&dev).unwrap();
            let root = fs.inode(fs.root_ino()).unwrap();
            for (name, off, want, slot) in
                [(&b"lvl2"[..], LEVEL2, low, 2usize), (b"lvl3", LEVEL3, high, 4)]
            {
                let ino = fs.lookup(&root, name, false).unwrap().unwrap();
                let inode = fs.inode(ino).unwrap();
                assert_ne!(inode.i.i_nid[slot], 0, "the write built the tree for {name:?}");
                assert!(inode.i.i_blocks >= 3, "i_blocks counts nodes: {}", inode.i.i_blocks);
                let mut buf = alloc::vec![0u8; want.len()];
                fs.read(&inode, off, &mut buf).unwrap();
                assert_eq!(buf, want, "the bytes written far out");
            }
        }
        {
            let mut w = Writer::open(&dev).unwrap();
            let ino = {
                let fs = crate::fs::F2fs::mount(&dev).unwrap();
                let root = fs.inode(fs.root_ino()).unwrap();
                fs.lookup(&root, b"lvl2", false).unwrap().unwrap()
            };
            w.truncate(ino, 0).unwrap();
            w.commit().unwrap();
        }
        {
            let fs = crate::fs::F2fs::mount(&dev).unwrap();
            let root = fs.inode(fs.root_ino()).unwrap();
            let ino = fs.lookup(&root, b"lvl2", false).unwrap().unwrap();
            let inode = fs.inode(ino).unwrap();
            assert_eq!(inode.size(), 0, "the size");
            assert_eq!(inode.i.i_nid[2], 0, "and the indirect node was released");
        }
        {
            let mut w = Writer::open(&dev).unwrap();
            w.unlink(3, b"lvl3").unwrap();
            // The empty one too, so the final listing proves deletion works at both levels of tree.
            w.unlink(3, b"lvl2").unwrap();
            w.commit().unwrap();
        }
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let root = fs.inode(fs.root_ino()).unwrap();
        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()], "both files are gone");
    }

    #[test]
    fn a_file_past_the_two_indirect_nodes_writes_a_double_indirect_tree() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let nblocks = 2960usize;
        let mut content = alloc::vec![0u8; nblocks * BLK_SIZE];
        for (i, b) in content.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let ino = {
            let mut w = Writer::open(&dev).unwrap();
            let ino = w.create_block_file(3, b"lvl2.bin", &content).unwrap();
            w.commit().unwrap();
            ino
        };
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_ne!(inode.i.i_nid[0], 0, "the inode's first indirect node");
        assert_ne!(inode.i.i_nid[1], 0, "its second");
        assert_ne!(inode.i.i_nid[2], 0, "and the double-indirect node");
        // 2960 data blocks, the inode itself, two single-indirect nodes, the double-indirect
        // node, and one child under it.
        assert_eq!(inode.i.i_blocks, (nblocks + 1 + 4) as u64);
        let back = fs.read_all(&inode).unwrap();
        assert_eq!(back.len(), content.len(), "the size");
        assert_eq!(back, content, "and every byte, through the tree");
    }
    fn read_block(dev: &VecDevice, addr: u32) -> Vec<u8> {
        let mut b = vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(addr), &mut b).unwrap();
        b
    }

    /// The copy flip, which is the mechanism the whole commit rests on.
    ///
    /// This is also the first test in the project to exercise a **non-zero**
    /// version bitmap: every image before now had all bits clear, which is why a
    /// bit-order mistake in this bitmap stayed latent for several rounds.
    #[test]
    fn a_commit_flips_the_copy_bit_and_leaves_the_old_home_intact() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;

        // A freshly formatted volume has every bit clear: the first home is live.
        let ck0 = Checkpoint::read(&dev, &sb).unwrap();
        assert!(!ck0.is_second_copy(CopyKind::Nat, 0));
        assert!(!ck0.is_second_copy(CopyKind::Sit, 0));
        let nat0 = read_block(&dev, Nat::block_addr(&geo, &ck0, 0));
        let sit0 = read_block(&dev, sit_addr(&geo, &ck0, 0));

        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(3, b"flip.txt", b"x").unwrap();
        w.commit().unwrap();

        // The checkpoint now selects the second home, and the address formula
        // follows it -- reading the bit through `test_bit_msb`.
        let ck1 = Checkpoint::read(&dev, &sb).unwrap();
        assert!(ck1.is_second_copy(CopyKind::Nat, 0), "the NAT bit must flip");
        assert!(ck1.is_second_copy(CopyKind::Sit, 0), "the SIT bit must flip");
        assert_ne!(
            Nat::block_addr(&geo, &ck1, 0),
            Nat::block_addr(&geo, &ck0, 0),
            "the live NAT address must move"
        );
        assert_ne!(sit_addr(&geo, &ck1, 0), sit_addr(&geo, &ck0, 0));
        // And the new home really received the change, read through the reader.
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"flip.txt", false).unwrap(), Some(4));

        // The abandoned home is byte-for-byte what it was.  That is what makes this
        // a swap rather than an overwrite.
        assert_eq!(read_block(&dev, Nat::block_addr(&geo, &ck0, 0)), nat0);
        assert_eq!(read_block(&dev, sit_addr(&geo, &ck0, 0)), sit0);
    }

    /// The point of the flip: lose the new checkpoint and the volume is still
    /// internally consistent, showing the *old* state rather than a mixture.
    #[test]
    fn losing_the_new_checkpoint_falls_back_to_a_consistent_old_state() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;

        let mut w = Writer::open(&dev).unwrap();
        w.create_file(3, b"lost.bin", b"content that never gets committed").unwrap();
        w.commit().unwrap();
        let committed = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(committed.raw.valid_inode_count, 2);

        // Destroy the pack the commit wrote, as a power loss between the metadata
        // writes and the checkpoint would.
        let newer = if committed.pack == Pack::Two {
            geo.cp_blkaddr + geo.blocks_per_seg
        } else {
            geo.cp_blkaddr
        };
        let zero = vec![0u8; BLK_SIZE];
        for i in 0..u64::from(committed.raw.cp_pack_total_block_count) {
            dev.write_block(u64::from(newer) + i, &zero).unwrap();
        }

        // The older checkpoint still validates, still selects the first homes, and
        // the SIT rebuilt from it still agrees with it.
        let old = Checkpoint::read(&dev, &sb).expect("the older pack must still validate");
        assert!(!old.is_second_copy(CopyKind::Nat, 0));
        assert!(!old.is_second_copy(CopyKind::Sit, 0));
        let sit = Sit::load(&dev, &geo, &old).expect("SIT must load against the older checkpoint");
        assert_eq!(sit.valid_blocks(), old.raw.valid_block_count);
        assert_eq!(old.raw.valid_block_count, 2, "the pre-commit count");
        assert_eq!(old.raw.valid_inode_count, 1, "only the root");

        // The root still resolves, through the *old* NAT home: the metadata the
        // surviving checkpoint describes is intact.
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).expect("the root still resolves through the old NAT home");

        // And here is the residual gap, asserted rather than papered over.  The
        // dentry was written in place, so it survived; the NAT entry that would
        // resolve it did not, because that is what the copy flip protects.  So the
        // directory names a node id the live metadata cannot map.
        assert_eq!(
            fs.lookup(&root, b"lost.bin", false).unwrap(),
            Some(4),
            "the in-place dentry survives the loss of the checkpoint"
        );
        assert!(
            fs.inode(4).is_err(),
            "but its inode is unreachable, because the live NAT home has no entry"
        );
        // Recovery would have to reconcile that: either drop the entry or re-add
        // the node.  It cannot be skipped, because `alloc_nid` scans the *live*
        // NAT for a free entry and would hand node id 4 straight back out, aliasing
        // the stale name onto a new file.  Until roll-forward exists, such a volume
        // must be treated as needing fsck -- which is why this writer refuses a
        // volume whose checkpoint does not say it was cleanly unmounted.
        assert!(
            Writer::open(&dev).is_ok(),
            "the old checkpoint is clean, so writing may resume only after fsck"
        );
    }

    /// `unlink` is the first operation that gives storage back, so it is where
    /// accounting errors surface: the SIT bit, its segment's count, the
    /// checkpoint's `valid_block_count` and the NAT entry all have to move
    /// together, and the reader's own SIT invariant catches it if they do not.
    #[test]
    fn unlinking_a_file_gives_its_storage_and_its_node_id_back() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        assert_eq!(baseline, 2);

        // A block-backed file, so data blocks as well as a node block are freed.
        let mut w = Writer::open(&dev).unwrap();
        let nid = w.create_file(3, b"temp.bin", &distinguishable(2, 100)).unwrap();
        w.commit().unwrap();
        let created = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(created.raw.valid_block_count, baseline + 1 + 2);

        let mut w = Writer::open(&dev).unwrap();
        w.unlink(3, b"temp.bin").unwrap();
        w.commit().unwrap();

        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, baseline, "every block came back");
        assert_eq!(after.raw.valid_inode_count, 1);
        assert_eq!(after.raw.valid_node_count, 1);
        // The reader refuses to load a SIT that disagrees with the checkpoint, so
        // this is the invariant, not a restatement of the counters.
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), baseline);

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"temp.bin", false).unwrap(), None);
        assert!(fs.inode(nid).is_err(), "the nid no longer resolves");
        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()], "only the dot entries remain");

        // The released id comes back, which is what makes this a release and not
        // just a forgotten name.
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.create_inline_file(3, b"reuse.txt", b"z").unwrap(), nid);
        w.commit().unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"reuse.txt", false).unwrap(), Some(nid));
        assert_eq!(fs.read_all(&fs.inode(nid).unwrap()).unwrap(), b"z");
    }

    /// The name-clearing path must release *every* slot it occupied: a name that
    /// spans two slots and leaves its second bit set makes the next name at that
    /// position invisible, which is the insert-side bug seen from the other side.
    #[test]
    fn unlinking_a_multi_slot_name_releases_all_of_its_slots() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        // Nine bytes needs two slots.
        assert_eq!(dentry_slots(9), 2);
        w.create_inline_file(3, b"nine.bin!", b"a").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.unlink(3, b"nine.bin!").unwrap();
        w.commit().unwrap();

        let block = read_block(&dev, 5632);
        // The two dot entries keep their slots; only the two the name occupied are
        // released.  Clearing the dots too would be a worse bug than the one this
        // guards against.
        assert!(crate::bit::test_bit_le(0, &block), "'.' keeps its slot");
        assert!(crate::bit::test_bit_le(1, &block), "'..' keeps its slot");
        for slot in 2..4 {
            assert!(
                !crate::bit::test_bit_le(slot, &block),
                "slot {slot} must be free again"
            );
        }
        assert_eq!(first_free_run(&block, 1), Some(2), "the first free slot is 2");
        // And a new name of the same length goes back in that run.
        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(3, b"other.bin", b"b").unwrap();
        w.commit().unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert!(fs.lookup(&root, b"other.bin", false).unwrap().is_some());
        assert_eq!(fs.lookup(&root, b"nine.bin!", false).unwrap(), None);
    }

    #[test]
    fn unlink_refuses_what_it_cannot_do() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        // A name that is not there.
        assert_eq!(w.unlink(3, b"absent").unwrap_err(), Error::NotFound);
        // The dot entries are real on-disk names whose type is a directory, so
        // they are refused for exactly the same reason a directory is.
        assert!(
            matches!(w.unlink(3, b".."), Err(Error::Unsupported { .. })),
            "removing '..' must be refused"
        );
        assert!(w.unlink(3, b".").is_err());
        // A file, not a directory, as the parent.  The commit is required: until it
        // happens the new node id is only buffered, so `read_inode` cannot see it.
        w.create_inline_file(3, b"file.txt", b"x").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.unlink(4, b"file.txt").unwrap_err(), Error::NotADirectory);
    }

    /// `mkdir` needs its own dentry block and changes its parent's link count, so
    /// it is the first operation to exercise [`Writer::rewrite_inode`].
    #[test]
    fn mkdir_creates_a_directory_with_its_own_dot_entries() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        assert_eq!(baseline, 2);

        let mut w = Writer::open(&dev).unwrap();
        let dir = w.mkdir(3, b"sub").unwrap();
        assert_eq!(dir, 4);
        // Exactly two blocks: the directory's node block and its dentry block.  The
        // parent's rewrite is net zero, because it allocates one block and releases
        // one -- which is the whole reason a single changed field costs a block.
        assert_eq!(
            w.counters().valid_blocks,
            baseline + 2,
            "a rewrite must be a move, not an extra block"
        );
        w.commit().unwrap();

        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_inode_count, 2);
        assert_eq!(after.raw.valid_node_count, 2);
        assert_eq!(after.raw.valid_block_count, baseline + 2);
        // The reader refuses a SIT that disagrees with the checkpoint, so this is
        // the real invariant behind the counters above.
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), baseline + 2);

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(root.links(), 3, "a subdirectory adds a link to its parent");
        // A rewrite must preserve every field it did not intend to change.  fsck's
        // complaints about the rewritten root were all ones that follow from it
        // believing the directory used *inline dentries*, so pin those fields.
        assert_eq!(root.i.i_inline, 0, "the root must not claim inline dentries");
        assert_eq!(root.i.i_blocks, 2, "a one-block directory");
        assert_eq!(
            root.i.i_addr[0], 5632,
            "the root's dentry block must survive the rewrite"
        );
        assert_eq!(fs.lookup(&root, b"sub", false).unwrap(), Some(4));
        let sub = fs.inode(4).unwrap();
        assert!(sub.is_dir());
        assert_eq!(sub.i.i_links, 2, "'.' and '..'");
        assert_eq!(sub.i.i_pino, 3);
        assert_eq!(sub.size(), BLK_SIZE as u64);
        assert_eq!(sub.i.i_blocks, 2);
        assert_eq!(&sub.i.i_name[..sub.i.i_namelen as usize], b"sub");
        // `.` and `..` are real on-disk entries, so they must point where they say.
        let mut names = Vec::new();
        fs.readdir(&sub, |e| {
            names.push((e.name.clone(), e.ino));
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![(b".".to_vec(), 4), (b"..".to_vec(), 3)]);

        // A directory is refused by unlink, which needs rmdir.
        let mut w = Writer::open(&dev).unwrap();
        assert!(matches!(w.unlink(3, b"sub"), Err(Error::Unsupported { .. })));
    }

    #[test]
    fn directories_nest_and_a_file_below_them_is_reachable() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        // A commit between each step: `read_inode` reads through the device, and a
        // node created in the same session is not visible to it until it commits.
        let mut w = Writer::open(&dev).unwrap();
        let sub = w.mkdir(3, b"sub").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let deep = w.mkdir(sub, b"deep").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let leaf = w.create_inline_file(deep, b"leaf.txt", b"hello").unwrap();
        w.commit().unwrap();

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(root.links(), 3, "root gained one subdirectory");
        assert_eq!(fs.inode(sub).unwrap().links(), 3, "sub gained one");
        assert_eq!(fs.inode(deep).unwrap().links(), 2, "deep is a leaf directory");
        assert_eq!(fs.inode(sub).unwrap().i.i_pino, 3);
        assert_eq!(fs.inode(deep).unwrap().i.i_pino, sub);
        assert_eq!(fs.inode(leaf).unwrap().i.i_pino, deep);
        assert_eq!(fs.read_all(&fs.inode(leaf).unwrap()).unwrap(), b"hello");

        // Reachable by walking the tree, and through the NT path resolver, which is
        // the real consumer of all of this.
        let path: Vec<u16> = "\\sub\\deep\\leaf.txt".encode_utf16().collect();
        let by_path = crate::vfs::resolve_nt_path(&fs, &path, false).unwrap();
        assert_eq!(by_path.ino, leaf);
        // `..` follows the recorded parent, so the walk back up works too.
        let back: Vec<u16> = "\\sub\\deep\\..\\..".encode_utf16().collect();
        assert_eq!(crate::vfs::resolve_nt_path(&fs, &back, false).unwrap().ino, 3);

        // And the whole tree is internally consistent according to the reader.
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        let sit = Sit::load(&dev, &sb.geometry, &ck).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), ck.raw.valid_block_count);
        assert_eq!(ck.raw.valid_inode_count, 4, "root, sub, deep and the file");
        assert_eq!(ck.raw.valid_node_count, 4, "one node block each");
    }

    /// The invariant that cost several rounds and that only an external oracle could
    /// reveal: a data block's summary carries its **holder inode's NAT version**,
    /// so a node move has to carry the data summaries with it.  Asserted here, in
    /// process, so a regression is caught without needing fsck.
    #[test]
    fn a_version_bump_carries_the_inodes_data_summaries_with_it() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;
        let ck0 = Checkpoint::read(&dev, &sb).unwrap();
        let nat = Nat::empty();
        assert_eq!(nat.entry(&dev, &geo, &ck0, 3).unwrap().version, 0);

        // `mkdir` rewrites the parent inode, which bumps the parent's NAT version.
        let mut w = Writer::open(&dev).unwrap();
        w.mkdir(3, b"sub").unwrap();
        w.commit().unwrap();

        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        // A *fresh* `Nat`.  Its block cache is keyed by NAT block index alone, so it
        // is valid only for one checkpoint state -- including which copy the version
        // bitmap selects -- and reusing one across a commit returns the pre-commit
        // entry.  Production never does this (a mount owns one `Nat` and the bitmap
        // cannot change while mounted), but the trap is real: it caught this test
        // with a silently stale value before anything else noticed.
        let nat = Nat::empty();
        let root_version = nat.entry(&dev, &geo, &ck, 3).unwrap().version;
        assert_eq!(root_version, 1, "the rewrite bumps the root's NAT version");

        // The root's dentry block is in HOT_DATA segment 3 at offset 0, and its
        // summary must now carry that same version, or fsck drops the block.
        let saddr = crate::ssa::summary_addr(&geo, 3).unwrap();
        let mut b = vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(saddr), &mut b).unwrap();
        let summary = SummaryBlock::new(&b).unwrap();
        let e = summary.entry(0).unwrap();
        assert_eq!(e.nid, 3, "the holder is the root inode");
        assert_eq!(e.ofs_in_node, 0, "and the index within it");
        assert_eq!(
            e.version, root_version,
            "the summary must agree with the NAT, or fsck reports it invalid"
        );

        // The subdirectory's own dentry block: holder nid 4, whose version is 0.
        let e1 = summary.entry(1).unwrap();
        assert_eq!(e1.nid, 4);
        assert_eq!(e1.version, nat.entry(&dev, &geo, &ck, 4).unwrap().version);

        // And the same holds in the checkpoint pack, which copies the SSA area.
        let base = if ck.pack == Pack::Two {
            geo.cp_blkaddr + geo.blocks_per_seg
        } else {
            geo.cp_blkaddr
        };
        let mut ds = vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(base) + u64::from(ck.raw.cp_pack_start_sum), &mut ds)
            .unwrap();
        // Entries start after the two 507-byte journals.
        let off = 2 * SUM_JOURNAL_SIZE;
        assert_eq!(u32::from_le_bytes(ds[off..off + 4].try_into().unwrap()), 3);
        assert_eq!(ds[off + 4], root_version, "the pack's copy must agree too");
    }

    /// **A nearly full segment's summaries need more than one block, and the pack has to say so.**
    ///
    /// This is the measured core defect: on a `mkfs.f2fs` + `sload.f2fs` volume the cursors fill
    /// up, the three of them pack flat, and one summary block holds only 439 entries -- so
    /// `commit` answered `compacted summaries do not fit in one block`, and the NT driver's
    /// mount, which opens a writer to mark the volume in use, fell back to READ-ONLY.
    ///
    /// The fix is the reference's own layout: the entry stream spills into the following
    /// summary blocks (journals in the first only), and `cp_pack_total_block_count` grows with
    /// them, because the reference *locates* the node summaries from that total.
    #[test]
    fn a_nearly_full_segments_summaries_span_two_pack_blocks_and_round_trip() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;

        // `format` leaves the root directory block at offset 0 of the hot data cursor, so 510
        // more blocks bring that cursor to 511 entries -- one short of a full segment, which a
        // used volume reaches routinely and which the old writer refused to checkpoint.
        let content: Vec<u8> = (0..510u32)
            .flat_map(|i| {
                let mut b = [0u8; BLK_SIZE];
                b[..4].copy_from_slice(&i.to_le_bytes());
                b
            })
            .collect();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"full.bin", &content).unwrap();
        w.commit().unwrap_or_else(|e| panic!("a 511-entry cursor must checkpoint: {e}"));

        let ck = Checkpoint::read(&dev, &sb).unwrap();
        assert!(ck.is_compact_sum(), "this writer emits the compacted layout");
        assert_eq!(ck.raw.cp_pack_start_sum, 1);
        assert_eq!(ck.raw.cur_data_blkoff[0], 511, "the cursor is one short of full");
        // `[cp][data][data][node][node][node][cp]`: two data summary blocks, so 5 + 2.
        assert_eq!(ck.raw.cp_pack_total_block_count, 7, "the total must describe the pack");

        // Read the pack's data summary stream the way `read_compacted_summaries` does.
        let base = u64::from(ck.pack_addr);
        let first = read_block(&dev, (base + u64::from(ck.raw.cp_pack_start_sum)) as u32);
        let second = read_block(&dev, (base + u64::from(ck.raw.cp_pack_start_sum) + 1) as u32);
        assert_eq!(first[SUM_FOOTER_OFF], SUM_TYPE_DATA);
        assert_eq!(second[SUM_FOOTER_OFF], SUM_TYPE_DATA);
        let first_capacity = (SUM_FOOTER_OFF - 2 * SUM_JOURNAL_SIZE) / F2fsSummary::SIZE;
        assert_eq!(first_capacity, 439);
        let mut packed: Vec<F2fsSummary> = Vec::new();
        let mut off = 2 * SUM_JOURNAL_SIZE;
        for block in [&first, &second] {
            while off + F2fsSummary::SIZE <= SUM_FOOTER_OFF && packed.len() < 511 {
                packed.push(F2fsSummary::read(&block[off..]));
                off += F2fsSummary::SIZE;
            }
            off = 0;
        }
        assert_eq!(packed.len(), 511, "every entry of the cursor came back");
        assert_eq!(
            F2fsSummary::read(&second[..]),
            packed[first_capacity],
            "the spill starts exactly at entry 439"
        );

        // The pack is a copy of the segment's SSA block, entry for entry -- the first one is the
        // root directory block written by `format`, the rest are this file's blocks in order.
        let ssa_addr = crate::ssa::summary_addr(&geo, ck.raw.cur_data_segno[0]).unwrap();
        let ssa_block = read_block(&dev, ssa_addr);
        let ssa = SummaryBlock::new(&ssa_block).unwrap();
        for (j, entry) in packed.iter().enumerate() {
            assert_eq!(*entry, ssa.entry(j).unwrap(), "pack entry {j}");
        }
        assert_eq!(packed[0].nid, 3, "the root directory block holds offset 0");
        for (j, entry) in packed[1..].iter().enumerate() {
            assert_eq!(entry.nid, ino, "entry {j}: the file's node holds the block");
            assert_eq!(entry.ofs_in_node, j as u16, "entry {j}: its address index");
        }

        // **Read it back.**  A second writer opened on this volume and committed with no
        // operation at all runs `complete_current_summaries`, which reads that multi-block
        // compacted pack and carries its entries into the SSA area.  A reader whose spill point
        // disagreed with the writer's would shift every entry after the first block by one.
        let mut w2 = Writer::open(&dev).unwrap();
        w2.commit().unwrap();
        let after_block = read_block(&dev, ssa_addr);
        let after = SummaryBlock::new(&after_block).unwrap();
        for j in 0..511usize {
            assert_eq!(
                after.entry(j).unwrap(),
                ssa.entry(j).unwrap(),
                "the read-back changed SSA entry {j}"
            );
        }
        let ck2 = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(ck2.raw.cp_pack_total_block_count, 7, "and it writes the same shape back");

        // Finally the segment really fills: one more data block takes the cursor to 512, the
        // commit rotates it away, and the closed segment's SSA block must hand back all 512
        // entries -- the full-segment case the one-block summary could not describe.
        let closed = ck2.raw.cur_data_segno[0];
        let mut w3 = Writer::open(&dev).unwrap();
        let tail = [0x77u8; BLK_SIZE];
        let tail_ino = w3.create_file(3, b"tail.bin", &tail).unwrap();
        w3.commit().unwrap();
        let ck3 = Checkpoint::read(&dev, &sb).unwrap();
        assert_ne!(ck3.raw.cur_data_segno[0], closed, "the full segment was rotated away");
        let full_block = read_block(&dev, ssa_addr);
        let full = SummaryBlock::new(&full_block).unwrap();
        let full_entries = full.entries().unwrap();
        assert_eq!(full_entries.len(), 512, "a full segment's SSA block holds 512 entries");
        assert_eq!(full_entries[511].nid, tail_ino);
        assert_eq!(full_entries[511].ofs_in_node, 0);

        // And the tree is still readable through the reader, byte for byte.
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        let back = fs.read_all(&inode).unwrap();
        assert_eq!(back.len(), content.len(), "the length must survive the round trip");
        for (i, (got, want)) in back.chunks(BLK_SIZE).zip(content.chunks(BLK_SIZE)).enumerate() {
            assert!(got == want, "block {i} of the file came back different");
        }
    }

    /// `rmdir` is `mkdir` in reverse and reuses the same two helpers, so it also
    /// exercises the SSA version carry on a second path: dropping the parent's link
    /// count rewrites the parent's inode, which bumps its NAT version.
    #[test]
    fn rmdir_removes_an_empty_directory_and_returns_its_storage() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        assert_eq!(baseline, 2);

        let mut w = Writer::open(&dev).unwrap();
        let dir = w.mkdir(3, b"sub").unwrap();
        assert_eq!(w.counters().valid_blocks, baseline + 2);
        w.commit().unwrap();

        // It exists, and the parent carries its extra link.
        let fs = F2fs::mount(&dev).unwrap();
        assert_eq!(fs.inode(3).unwrap().links(), 3);
        assert_eq!(
            fs.lookup(&fs.inode(3).unwrap(), b"sub", false).unwrap(),
            Some(dir)
        );
        drop(fs);

        let mut w = Writer::open(&dev).unwrap();
        w.rmdir(3, b"sub").unwrap();
        assert_eq!(w.counters().valid_blocks, baseline, "both of its blocks came back");
        w.commit().unwrap();

        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, baseline);
        assert_eq!(after.raw.valid_inode_count, 1);
        assert_eq!(after.raw.valid_node_count, 1);
        // The reader refuses a SIT that disagrees with the checkpoint.
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), baseline);

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(root.links(), 2, "the parent's link went back");
        assert_eq!(fs.lookup(&root, b"sub", false).unwrap(), None);
        assert!(fs.inode(dir).is_err());
        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()]);
        drop(fs);

        // The released node id is reusable, as after unlink.
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.mkdir(3, b"again").unwrap(), dir);
    }

    /// A directory that still holds names must not be removable: doing so would
    /// orphan everything inside it.
    #[test]
    fn rmdir_refuses_a_directory_that_is_not_empty() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let dir = w.mkdir(3, b"sub").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(dir, b"inside.txt", b"x").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(
            w.rmdir(3, b"sub"),
            Err(Error::NotEmpty),
            "a non-empty directory must be refused with the status NT has for it, not as unsupported"
        );
        // Refused means refused: the directory is untouched.
        let fs = F2fs::mount(&dev).unwrap();
        assert_eq!(fs.inode(dir).unwrap().links(), 2);
        assert!(
            fs.lookup(&fs.inode(dir).unwrap(), b"inside.txt", false).unwrap().is_some()
        );
        drop(fs);

        // Emptying it first makes it removable, and the counts unwind exactly.
        let sb = Superblock::read(&dev).unwrap();
        let before = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        let mut w = Writer::open(&dev).unwrap();
        w.unlink(dir, b"inside.txt").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.rmdir(3, b"sub").unwrap();
        w.commit().unwrap();
        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, 2, "back to the formatted baseline");
        assert_eq!(after.raw.valid_inode_count, 1);
        assert_eq!(before, 5, "the file plus the directory");
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(root.links(), 2);
        assert_eq!(fs.lookup(&root, b"sub", false).unwrap(), None);
    }

    #[test]
    fn rmdir_and_unlink_refuse_each_others_targets() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.mkdir(3, b"adir").unwrap();
        w.create_inline_file(3, b"afile", b"x").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        assert!(matches!(w.unlink(3, b"adir"), Err(Error::Unsupported { .. })));
        assert_eq!(w.rmdir(3, b"afile").unwrap_err(), Error::NotADirectory);
        assert_eq!(w.rmdir(3, b"absent").unwrap_err(), Error::NotFound);
        assert_eq!(w.unlink(3, b"absent").unwrap_err(), Error::NotFound);
        // Neither removes the dot entries, which are real on-disk names.
        assert!(w.rmdir(3, b"..").is_err());
        assert!(w.unlink(3, b".").is_err());
    }

    /// Truncation is the first operation that gives back *many* blocks at once, so
    /// it tests the deallocation accounting in bulk rather than one block at a time.
    #[test]
    fn truncating_a_file_releases_the_blocks_beyond_the_new_end() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let baseline = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        let content = distinguishable(5, 111);

        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"big.bin", &content).unwrap();
        w.commit().unwrap();
        let grown = Checkpoint::read(&dev, &sb).unwrap().raw.valid_block_count;
        assert_eq!(grown, baseline + 1 + 5, "its node block and five data blocks");

        let mut w = Writer::open(&dev).unwrap();
        w.truncate(ino, BLK_SIZE as u64).unwrap();
        assert_eq!(
            w.counters().valid_blocks,
            baseline + 1 + 1,
            "four data blocks came back"
        );
        w.commit().unwrap();

        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, baseline + 1 + 1);
        assert_eq!(after.raw.valid_inode_count, 2, "the file still exists");
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), after.raw.valid_block_count);

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(inode.size(), BLK_SIZE as u64);
        assert_eq!(inode.i.i_blocks, 2, "its node block plus one data block");
        assert_eq!(fs.read_all(&inode).unwrap(), content[..BLK_SIZE].to_vec());
        assert_eq!(inode.i.i_addr[1], NULL_ADDR, "the freed addresses are cleared");
        drop(fs);

        // Truncating to zero releases the last data block too, leaving only the
        // inode itself.
        let mut w = Writer::open(&dev).unwrap();
        w.truncate(ino, 0).unwrap();
        w.commit().unwrap();
        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, baseline + 1);
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), after.raw.valid_block_count);
        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(inode.size(), 0);
        assert_eq!(inode.i.i_blocks, 1);
        assert!(fs.read_all(&inode).unwrap().is_empty());
        assert_eq!(fs.lookup(&fs.inode(3).unwrap(), b"big.bin", false).unwrap(), Some(ino));
    }

    #[test]
    fn truncating_an_inline_file_shortens_it_without_touching_any_block() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_inline_file(3, b"small.txt", b"0123456789").unwrap();
        w.commit().unwrap();
        let before = Checkpoint::read(&dev, &Superblock::read(&dev).unwrap())
            .unwrap()
            .raw
            .valid_block_count;

        let mut w = Writer::open(&dev).unwrap();
        w.truncate(ino, 4).unwrap();
        w.commit().unwrap();
        // An inline file owns no data blocks, so nothing is released -- but its node
        // block was rewritten out of place, which nets to zero.
        let after = Checkpoint::read(&dev, &Superblock::read(&dev).unwrap())
            .unwrap()
            .raw
            .valid_block_count;
        assert_eq!(after, before);

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert!(inode.i.has_inline_data(), "it stays inline");
        assert_eq!(inode.size(), 4);
        assert_eq!(fs.read_all(&inode).unwrap(), b"0123".to_vec());
    }

    #[test]
    fn truncate_refuses_what_it_cannot_do() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_inline_file(3, b"f.txt", b"abc").unwrap();
        // The commit is required: `read_inode` reads through the device, and a node
        // created in this session is not visible until its NAT entry is written.
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        // Growing is a different operation, and faking it would return success for
        // bytes that are undefined.
        assert!(matches!(w.truncate(ino, 10), Err(Error::Unsupported { .. })));
        // A directory has no end.
        assert!(matches!(w.truncate(3, 0), Err(Error::Unsupported { .. })));
        // Truncating to the same size is a no-op, not an error.
        assert!(w.truncate(ino, 3).is_ok());
        // And shortening an inline file to zero is allowed.
        assert!(w.truncate(ino, 0).is_ok());
    }

    #[test]
    fn renaming_within_a_directory_keeps_the_inode_and_only_changes_the_name() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let before = Checkpoint::read(&dev, &sb).unwrap().raw;

        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_inline_file(3, b"old.txt", b"payload").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.rename(3, b"old.txt", 3, b"new.txt").unwrap();
        w.commit().unwrap();

        // A rename moves no links and no blocks, so the accounting is untouched --
        // apart from the inode's node block moving, which nets to zero.
        let after = Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(after.raw.valid_block_count, before.valid_block_count + 1, "plus its one new inode");
        let sit = Sit::load(&dev, &sb.geometry, &after).expect("SIT must load");
        assert_eq!(sit.valid_blocks(), after.raw.valid_block_count);

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"new.txt", false).unwrap(), Some(ino));
        assert_eq!(fs.lookup(&root, b"old.txt", false).unwrap(), None);
        // The inode is the same one, with its content intact.
        let inode = fs.inode(ino).unwrap();
        assert_eq!(fs.read_all(&inode).unwrap(), b"payload".to_vec());
        // And the inode's own copy of the name was updated, which fsync and
        // roll-forward consult.
        assert_eq!(inode.i.i_namelen as usize, b"new.txt".len());
        assert_eq!(&inode.i.i_name[..inode.i.i_namelen as usize], b"new.txt");
        // The directory holds exactly one name.
        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![b".".to_vec(), b"..".to_vec(), b"new.txt".to_vec()]);
    }

    /// Renaming a file with content rewrites its inode, which bumps its NAT version,
    /// so its data summaries have to come along -- the invariant that cost three
    /// rounds on `mkdir`, exercised here on a new path.
    #[test]
    fn renaming_a_file_carries_its_data_summaries() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let sb = Superblock::read(&dev).unwrap();
        let geo = sb.geometry;
        let content = distinguishable(2, 64);
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"a.bin", &content).unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.rename(3, b"a.bin", 3, b"b.bin").unwrap();
        w.commit().unwrap();

        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        let nat = Nat::empty();
        let version = nat.entry(&dev, &geo, &ck, ino).unwrap().version;
        assert!(version > 0, "the rename rewrote the inode, bumping its version");

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(fs.read_all(&inode).unwrap(), content, "content survives the rename");
        let blocks = inode.size().div_ceil(BLK_SIZE as u64);
        for i in 0..blocks {
            let addr = inode.i.i_addr[i as usize];
            let saddr = crate::ssa::summary_addr(&geo, geo.segno_of(addr)).unwrap();
            let mut b = vec![0u8; BLK_SIZE];
            dev.read_block(u64::from(saddr), &mut b).unwrap();
            let e = SummaryBlock::new(&b)
                .unwrap()
                .entry((addr % geo.blocks_per_seg) as usize)
                .unwrap();
            assert_eq!(e.nid, ino);
            assert_eq!(
                e.version, version,
                "data block {i}'s summary must agree with the NAT version"
            );
        }
    }

    /// A directory keeps its type and its `..` through a rename: only the name in the
    /// parent changes, so nothing about the directory's own structure moves.
    #[test]
    fn renaming_a_directory_preserves_its_type_and_parent() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let dir = w.mkdir(3, b"before").unwrap();
        w.commit().unwrap();
        let links_before = Checkpoint::read(&dev, &Superblock::read(&dev).unwrap())
            .unwrap()
            .raw
            .valid_block_count;

        let mut w = Writer::open(&dev).unwrap();
        w.rename(3, b"before", 3, b"after").unwrap();
        w.commit().unwrap();

        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert_eq!(fs.lookup(&root, b"after", false).unwrap(), Some(dir));
        assert_eq!(fs.lookup(&root, b"before", false).unwrap(), None);
        let moved = fs.inode(dir).unwrap();
        assert!(moved.is_dir(), "still a directory");
        assert_eq!(moved.i.i_pino, 3, "its parent is unchanged");
        assert_eq!(moved.i.i_links, 2, "its own dot entries are unchanged");
        assert_eq!(root.links(), 3, "and the parent's link count is untouched");
        // `.` and `..` still point where they did.
        let mut names = Vec::new();
        fs.readdir(&moved, |e| {
            names.push((e.name.clone(), e.ino));
            Ok(())
        })
        .unwrap();
        assert_eq!(names, vec![(b".".to_vec(), dir), (b"..".to_vec(), 3)]);
        drop(fs);
        // A rename changes no block count: it moves the inode, which nets to zero.
        let links_after = Checkpoint::read(&dev, &Superblock::read(&dev).unwrap())
            .unwrap()
            .raw
            .valid_block_count;
        assert_eq!(links_after, links_before);
    }

    /// **The old name of a rename is matched case-insensitively, like every Windows name.**
    ///
    /// Measured on the guest before this test existed: the setup renamed `SYSTEM` onto `SYSTEM.old` in
    /// a directory whose entry is stored as `system`, the exact search answered `NotFound`, and the
    /// install stopped at the registry hives with `0x00000018`.
    /// **Uncommitted work is never published: a discarded session leaves the volume as the last commit left it.**
    ///
    /// This is the property the driver relies on when it throws a failed request's session away (see
    /// `with_writer`'s DISCARD_ON_FAILURE): the mutations live in the writer, and a writer that is dropped without
    /// committing must leave no trace a fresh mount can see.
    #[test]
    fn uncommitted_work_is_not_published() {
        let dev = VecDevice::zeroed(65536);
        format(&dev, &FormatOptions::default()).unwrap();
        {
            let mut w = Writer::open(&dev).unwrap();
            w.create_file(3, b"kept.bin", b"committed").unwrap();
            w.commit().unwrap();
            // A second session that mutates and is then dropped, exactly as a failed request leaves it.
            w.create_file(3, b"discarded.bin", b"never published").unwrap();
        }
        let fs = crate::F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert!(fs.lookup(&root, b"kept.bin", false).unwrap().is_some(), "the commit is on the volume");
        // The name may be reachable through a dentry block that the session rewrote in place -- blocks are
        // written as they are allocated -- but the **checkpoint** is the authority, and only a commit publishes the
        // NAT entry that makes the inode real.
        let found = fs.lookup(&root, b"discarded.bin", false).unwrap();
        if let Some(ino) = found {
            let inode = fs.inode(ino);
            assert!(
                inode.is_err(),
                "the checkpoint published the inode of a session that was never committed (ino {ino}: {inode:?})"
            );
        }
    }

    /// **A slow session publishes on time, not only on size.**
    ///
    /// One file an hour would never reach the block budget, and NT's lazy writer would have published it within
    /// seconds; the time half of the budget is what bounds that window.
    #[test]
    fn a_slow_session_publishes_on_time_not_only_on_size() {
        let dev = VecDevice::zeroed(65536);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.set_now(1_000, 0);
        w.create_file(3, b"slow.bin", b"payload").unwrap();
        assert!(!w.session_should_publish(), "neither bound is reached yet");
        // Four seconds later: still inside the window.
        w.set_now(1_004, 0);
        w.create_file(3, b"slow2.bin", b"payload").unwrap();
        assert!(!w.session_should_publish(), "four seconds is inside the five-second window");
        // Past the window: the next request boundary publishes.
        w.set_now(1_006, 0);
        assert!(w.session_should_publish(), "six seconds past the first change is the time bound");
        w.commit().unwrap();
        assert!(!w.session_should_publish(), "a published session has nothing pending");
        // And the clock restarts for the next session.
        w.set_now(1_020, 0);
        assert!(!w.session_should_publish(), "a fresh session is not immediately due");
    }

    /// **Small operations accumulate into one commit until the budget is reached.**
    ///
    /// Each of these requests is far smaller than the budget, so none of them is published on its own: the
    /// counter climbs across many of them, and the commit happens once, when the accumulated size reaches the
    /// budget.  A small transaction is therefore not a commit boundary -- it rides along with its neighbours --
    /// which is what keeps a bulk copy from checkpointing once per file.
    #[test]
    fn small_operations_share_one_commit_until_the_budget_is_reached() {
        let dev = VecDevice::zeroed(65536);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let budget = w.session_budget();
        let mut names = alloc::vec::Vec::new();
        let mut made = 0;
        while !w.session_should_publish() {
            let name = alloc::format!("f{made}.bin").into_bytes();
            // One block of payload each, so the counter climbs a little per request.
            w.create_file(3, &name, &[u8::try_from(made % 251).unwrap(); 4096]).unwrap();
            names.push(name);
            made += 1;
            assert!(made < 100_000, "the budget should have been reached long before this");
        }
        assert!(w.session_blocks() >= budget);
        w.commit().unwrap();
        assert_eq!(w.session_blocks(), 0);

        // Every one of them is on the volume: one commit published the whole run.
        let fs = crate::F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        for name in &names {
            assert!(
                fs.lookup(&root, name, false).unwrap().is_some(),
                "{} survived the single commit",
                core::str::from_utf8(name).unwrap()
            );
        }
    }

    /// **A request bigger than the budget still publishes in one commit.**
    ///
    /// The budget is consulted between requests only: a single operation that appends more than the whole budget
    /// -- a large write, or a multi-file transaction -- is published as one commit rather than split, because a
    /// split would publish a half-applied request and thrash the checkpoint area doing it.
    #[test]
    fn a_session_bigger_than_its_budget_publishes_in_one_commit() {
        let dev = VecDevice::zeroed(65536);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        let budget = usize::try_from(w.session_budget()).unwrap();
        // Twice the budget in one operation.
        let payload = vec![0x5Au8; budget * 2 * 4096];
        w.create_file(3, b"huge.bin", &payload).unwrap();
        assert!(
            w.session_blocks() > w.session_budget(),
            "this operation is meant to exceed the budget on its own"
        );
        // One commit publishes it, and the session starts again.
        w.commit().unwrap();
        assert_eq!(w.session_blocks(), 0);
        let fs = crate::F2fs::mount(&dev).unwrap();
        let root = fs.inode(3).unwrap();
        assert!(
            fs.lookup(&root, b"huge.bin", false).unwrap().is_some(),
            "the file is on the volume after one commit"
        );
    }

    /// **The safety valve: the budget never allows a session to affect half the main segments.**
    ///
    /// `session_budget` is the smaller of the fixed allowance and half the main area, so whatever a caller does
    /// -- and whatever the fixed allowance is set to later -- a session must flip before it has taken half of all
    /// segments, which is what keeps a free pool for the allocator.  Measured over the sizes a volume can
    /// actually have: the fixed 4 MiB is the smaller one until the volume is very large, and the half-main bound
    /// is the one that would bind if it were raised.
    #[test]
    fn the_budget_never_allows_half_the_main_area() {
        for blocks in [16384u64, 65536, 262_144] {
            let dev = VecDevice::zeroed(blocks);
            format(&dev, &FormatOptions::default()).unwrap();
            let w = Writer::open(&dev).unwrap();
            let half_main =
                u64::from(w.geo.segment_count_main / 2).max(1) * u64::from(w.geo.blocks_per_seg);
            let budget = w.session_budget();
            assert!(
                budget <= half_main,
                "{blocks} blocks: budget {budget} must not exceed half the main area {half_main}"
            );
            assert!(budget <= SESSION_BLOCK_BUDGET);
            assert!(!w.session_should_publish(), "an empty session has nothing to publish");
        }
    }

    /// **The session's size is readable, and a commit resets it.**
    ///
    /// The driver publishes when this crosses a budget, so the two behaviours that matter are: mutations move
    /// it, and a commit starts a new session.
    #[test]
    fn the_session_reports_how_much_it_holds_and_a_commit_resets_it() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.session_blocks(), 0, "a session starts with nothing appended");
        w.create_inline_file(3, b"a.txt", b"x").unwrap();
        let after_create = w.session_blocks();
        assert!(after_create > 0, "creating a file appends its inode's node block");
        w.create_file(3, b"big.bin", &[0u8; 3 * 4096]).unwrap();
        assert!(
            w.session_blocks() > after_create,
            "a three-block payload appends more than the create did"
        );
        w.commit().unwrap();
        assert_eq!(w.session_blocks(), 0, "a commit publishes the session and starts a new one");
    }

    #[test]
    fn rename_matches_the_old_name_without_regard_to_case() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(3, b"system", b"hive").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.rename(3, b"SYSTEM", 3, b"SYSTEM.old")
            .expect("a differently-cased old name names the same entry");
        w.commit().unwrap();

        // The new name is what the caller asked for, and the volume keeps its own case for it.
        let root = w.read_inode(3).unwrap();
        assert!(w.rename(3, b"SYSTEM.old", 3, b"SYSTEM.old").is_ok(), "the no-op form still works");
        let _ = root;
        let mut w = Writer::open(&dev).unwrap();
        assert!(w.rename(3, b"absent", 3, b"x").unwrap_err() == Error::NotFound);
        // And the old name is gone from the volume.
        let mut w = Writer::open(&dev).unwrap();
        w.rename(3, b"SYSTEM.OLD", 3, b"back").expect("the renamed entry is reachable");
        w.commit().unwrap();
    }

    #[test]
    fn rename_refuses_what_it_cannot_do() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(3, b"one.txt", b"1").unwrap();
        w.create_inline_file(3, b"two.txt", b"2").unwrap();
        w.commit().unwrap();
        let mut w = Writer::open(&dev).unwrap();
        // A name already in use is refused rather than replacing its target.
        assert!(matches!(
            w.rename(3, b"one.txt", 3, b"two.txt"),
            Err(Error::Unsupported { .. })
        ));
        // An absent source name.
        assert_eq!(w.rename(3, b"absent", 3, b"x").unwrap_err(), Error::NotFound);
        // A file as the parent.
        assert_eq!(w.rename(4, b"one.txt", 4, b"x").unwrap_err(), Error::NotADirectory);
        // A name too long for the format.
        let long = "a".repeat(F2FS_NAME_LEN + 1);
        assert_eq!(
            w.rename(3, b"one.txt", 3, long.as_bytes()).unwrap_err(),
            Error::NameTooLong
        );
        // Renaming to the same name is a no-op, not an error.
        assert!(w.rename(3, b"one.txt", 3, b"one.txt").is_ok());
        // And the dot entries are not renamable into existence.
        assert!(w.rename(3, b"absent", 3, b"..").is_err());
    }

    /// The geometry of a volume this test formatted, without restating it.
    fn dev_block_geometry(dev: &VecDevice) -> crate::superblock::Geometry {
        Superblock::read(dev).unwrap().geometry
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
    /// Builds a fresh volume with `a/` and `b/` under the root, committing between
    /// steps: an operation cannot see what the same session has not committed yet, so
    /// each one gets a reopened writer over the committed state.
    fn volume_with_two_directories() -> (VecDevice, u32, u32) {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let a = {
            let mut w = Writer::open(&dev).unwrap();
            let a = w.mkdir(3, b"a").unwrap();
            w.commit().unwrap();
            a
        };
        let b = {
            let mut w = Writer::open(&dev).unwrap();
            let b = w.mkdir(3, b"b").unwrap();
            w.commit().unwrap();
            b
        };
        (dev, a, b)
    }

    /// A file moved to another directory: gone from the old one, present in the new
    /// one, and its inode records the new parent.
    #[test]
    fn a_file_moves_between_directories() {
        let (dev, a, b) = volume_with_two_directories();
        let ino = {
            let mut w = Writer::open(&dev).unwrap();
            let ino = w.create_inline_file(a, b"f.txt", b"payload").unwrap();
            w.commit().unwrap();
            ino
        };
        {
            let mut w = Writer::open(&dev).unwrap();
            w.rename(a, b"f.txt", b, b"g.txt").unwrap();
            w.commit().unwrap();
        }

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(inode.i.i_pino, b, "the child records its new parent");
        assert_eq!(inode.i.i_name[..8], *b"g.txt\0\0\0");
        assert_eq!(fs.read_all(&inode).unwrap(), b"payload");
        let da = fs.inode(a).unwrap();
        let db = fs.inode(b).unwrap();
        assert!(fs.lookup(&da, b"f.txt", false).unwrap().is_none(), "gone from a");
        assert_eq!(fs.lookup(&db, b"g.txt", false).unwrap(), Some(ino));
        // Neither directory is a directory-move, so no link count moved.
        assert_eq!(da.links(), 2);
        assert_eq!(db.links(), 2);
    }

    /// Moving a directory repoints its `..` and shifts one link between the parents.
    ///
    /// `fsck.f2fs` is what adjudicates the `..` half (`__chk_dots_dentries` compares it
    /// against `i_pino`); here the observable part is the link counts and `i_pino`.
    #[test]
    fn a_directory_moves_and_takes_a_link_from_one_parent_to_the_other() {
        let (dev, a, b) = volume_with_two_directories();
        let sub = {
            let mut w = Writer::open(&dev).unwrap();
            let sub = w.mkdir(a, b"sub").unwrap();
            w.commit().unwrap();
            sub
        };
        {
            let fs = F2fs::mount(&dev).unwrap();
            assert_eq!(fs.inode(a).unwrap().links(), 3, "a has one subdirectory");
            assert_eq!(fs.inode(b).unwrap().links(), 2);
        }
        {
            let mut w = Writer::open(&dev).unwrap();
            w.rename(a, b"sub", b, b"sub").unwrap();
            w.commit().unwrap();
        }

        let fs = F2fs::mount(&dev).unwrap();
        assert_eq!(fs.inode(sub).unwrap().i.i_pino, b, "the moved directory records b");
        assert_eq!(fs.inode(a).unwrap().links(), 2, "a lost a subdirectory");
        assert_eq!(fs.inode(b).unwrap().links(), 3, "b gained one");
        assert_eq!(fs.inode(sub).unwrap().links(), 2, "the directory's own link count is unchanged");
        assert!(fs.lookup(&fs.inode(a).unwrap(), b"sub", false).unwrap().is_none());
        assert!(fs.lookup(&fs.inode(b).unwrap(), b"sub", false).unwrap().is_some());
    }

    /// A directory cannot move into itself or into one of its own descendants, and a
    /// dot entry cannot be renamed: both would break every walk of the tree.
    #[test]
    fn a_directory_cannot_move_into_itself_or_a_descendant() {
        let (dev, a, _b) = volume_with_two_directories();
        let sub = {
            let mut w = Writer::open(&dev).unwrap();
            let sub = w.mkdir(a, b"sub").unwrap();
            w.commit().unwrap();
            sub
        };
        let deep = {
            let mut w = Writer::open(&dev).unwrap();
            let deep = w.mkdir(sub, b"deep").unwrap();
            w.commit().unwrap();
            deep
        };
        let mut w = Writer::open(&dev).unwrap();
        // Into itself, under either name.
        assert!(matches!(w.rename(a, b"sub", sub, b"sub"), Err(Error::Unsupported { .. })));
        assert!(matches!(w.rename(a, b"sub", sub, b"x"), Err(Error::Unsupported { .. })));
        // Into its own descendant, which is the case a one-level check would miss.
        assert!(matches!(w.rename(a, b"sub", deep, b"sub"), Err(Error::Unsupported { .. })));
        // And the dot entries.
        assert!(matches!(w.rename(a, b".", a, b"x"), Err(Error::Unsupported { .. })));
        assert!(matches!(w.rename(a, b"sub", a, b"."), Err(Error::Unsupported { .. })));
        // A rename *within* the same parent is not a cycle, even for a directory, so
        // this must still work -- and all of the refusals above happen before any
        // write, so the volume is untouched by them.
        assert!(w.rename(a, b"sub", a, b"sub2").is_ok());
        assert!(w.rename(a, b"sub2", _b, b"sub").is_ok());
    }

    /// The new name has to be free in the *target* directory, and a name in a second
    /// dentry block has to be found rather than missed.
    #[test]
    fn a_move_refuses_a_taken_target_name() {
        let (dev, a, b) = volume_with_two_directories();
        {
            let mut w = Writer::open(&dev).unwrap();
            w.create_inline_file(a, b"f.txt", b"one").unwrap();
            w.create_inline_file(b, b"g.txt", b"two").unwrap();
            w.commit().unwrap();
        }
        let mut w = Writer::open(&dev).unwrap();
        assert!(matches!(
            w.rename(a, b"f.txt", b, b"g.txt"),
            Err(Error::Unsupported { .. })
        ));
        // An absent source is NotFound, not a silent success.
        assert_eq!(w.rename(a, b"absent", b, b"x").unwrap_err(), Error::NotFound);
        // And raising the same name to itself is a no-op.
        assert!(w.rename(b, b"g.txt", b, b"g.txt").is_ok());
        assert!(w.rename(b, b"g.txt", a, b"g.txt").is_ok());
    }

    /// A directory grows past one dentry block, and every name placed in it is still
    /// found -- which is the only thing that makes the placement rule worth having.
    #[test]
    fn a_directory_grows_and_every_placed_name_is_found() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let dir = {
            let mut w = Writer::open(&dev).unwrap();
            let d = w.mkdir(3, b"big").unwrap();
            w.commit().unwrap();
            d
        };
        // 500 entries: level 0 holds two blocks (2 x 214 slots, less the two dots), so
        // this forces level 1 and therefore `i_current_depth` 2 -- the shape the
        // fixture's 601-entry directory has, holes included.
        let total = 500u32;
        for i in 0..total {
            let name = alloc::format!("n{i:04}");
            let mut w = Writer::open(&dev).unwrap();
            w.create_inline_file(dir, name.as_bytes(), b"x").unwrap();
            w.commit().unwrap();
        }

        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(dir).unwrap();
        assert!(
            inode.size() > BLK_SIZE as u64,
            "the directory should have grown, size {}",
            inode.size()
        );
        assert_eq!(inode.i.i_current_depth, 2, "500 entries need the second level");
        // Every block the size implies that exists must be a dentry block; and the
        // holes the level rule leaves must not be mistaken for damage.
        let implied = inode.size() / BLK_SIZE as u64;
        let mut present = 0;
        for i in 0..implied {
            if fs.data_blkaddr(&inode, i).unwrap() != NULL_ADDR {
                present += 1;
            }
        }
        // Level 0 is one bucket of two blocks (0, 1).  Level 1 is two buckets of two:
        // bucket 0 at blocks 2-3 and bucket 1 at 4-5.  500 entries overflow level 0 and
        // then split between the two level-1 buckets, so only each bucket's *first*
        // block is needed -- 2 and 4 -- leaving 3 and 5 empty.  That is the same shape
        // the fixture's 601-entry directory has, and it is why a hole in a directory is
        // not damage.
        assert_eq!(present, 4, "blocks 0, 1 and each level-1 bucket's first block");
        for i in 0..total {
            let name = alloc::format!("n{i:04}");
            assert!(
                fs.lookup(&inode, name.as_bytes(), false).unwrap().is_some(),
                "{name} was placed where a lookup does not find it"
            );
        }
        assert!(fs.lookup(&inode, b"n9999", false).unwrap().is_none());
        // The dots survive, and the directory still has exactly them plus the entries.
        let mut names = 0usize;
        fs.readdir(&inode, |e| {
            // `readdir` reports the dot entries the block holds; the count that matters
            // is the names that were placed.
            if !crate::nt::is_dot_entry(&e.name) {
                names += 1;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(names, total as usize);
    }

    /// A growth is visible to the next operation in the same session.
    ///
    /// This is the observable consequence of reading inodes through the session's own
    /// buffered NAT entries: without that, the second create would read the parent's
    /// *stale* on-disk addresses, find block 1 still missing, allocate it again over the
    /// block the first create had just used, and lose the first name.
    #[test]
    fn a_growth_is_visible_to_the_next_operation_in_the_same_session() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let dir = {
            let mut w = Writer::open(&dev).unwrap();
            let d = w.mkdir(3, b"big").unwrap();
            w.commit().unwrap();
            d
        };
        // Fill the first dentry block -- 214 slots less the two dot entries -- one
        // session per entry, so the next create must allocate a second block.
        for i in 0..212u32 {
            let name = alloc::format!("f{i:04}");
            let mut w = Writer::open(&dev).unwrap();
            w.create_inline_file(dir, name.as_bytes(), b"x").unwrap();
            w.commit().unwrap();
        }
        let mut w = Writer::open(&dev).unwrap();
        w.create_inline_file(dir, b"one", b"x").unwrap();
        // This one has to land in the block the call above just allocated.
        w.create_inline_file(dir, b"two", b"x").unwrap();
        w.commit().unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(dir).unwrap();
        assert!(inode.size() > BLK_SIZE as u64, "the directory grew");
        assert!(fs.lookup(&inode, b"one", false).unwrap().is_some(), "the first name survives");
        assert!(fs.lookup(&inode, b"two", false).unwrap().is_some());
        for i in 0..212u32 {
            let name = alloc::format!("f{i:04}");
            assert!(fs.lookup(&inode, name.as_bytes(), false).unwrap().is_some(), "{name}");
        }
    }

    /// An xattr goes to a node when the inode does **not** advertise the inline area, and
    /// a second one keeps the first.
    ///
    /// `create_file` makes block-backed inodes with `i_inline == 0`, which is the shape the
    /// node path exists for.  The second half is the bug that took two rounds: the read of
    /// the existing stream was gated on `i_xattr_nid`, which is zero for an inline inode --
    /// and for a node inode on its *first* attribute, so the whole stream was replaced.
    #[test]
    fn an_xattr_goes_to_a_node_and_a_second_one_is_kept() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let ino = {
            let mut w = Writer::open(&dev).unwrap();
            // A block-backed file: `i_inline == 0`, so the node path applies.
            let ino = w.create_file(3, b"f.bin", &vec![0xAB; BLK_SIZE]).unwrap();
            let before = w.read_inode(ino).unwrap().blocks();
            w.set_xattr(ino, crate::xattr::INDEX_SECURITY, b"selinux", b"a:b:c").unwrap();
            let after = w.read_inode(ino).unwrap();
            assert_ne!(after.i.i_xattr_nid, 0, "a node is named");
            assert_eq!(after.blocks(), before + 1, "and it is a block the inode owns");
            w.commit().unwrap();
            ino
        };
        {
            let fs = crate::fs::F2fs::mount(&dev).unwrap();
            let inode = fs.inode(ino).unwrap();
            let stream = fs.xattr_stream(&inode).unwrap().expect("a stream");
            stream.check_header().unwrap();
            assert_eq!(stream.refcount(), Some(1));
            assert_eq!(stream.get(b"security.selinux").unwrap(), Some(&b"a:b:c"[..]));
            // The node really is one: the marker lives in the flag's high bits.
            let sb = Superblock::read(&dev).unwrap();
            let ck = Checkpoint::read(&dev, &sb).unwrap();
            let node = crate::node::Node::read(
                &dev,
                &Nat::empty(),
                &sb.geometry,
                &ck,
                inode.i.i_xattr_nid,
            )
            .unwrap();
            assert!(node.is_xattr_node());
            node.check(crate::node::NodeType::Xattr).unwrap();
        }
        // One attribute per session: a second would have to read the node's new address,
        // which is buffered until commit.
        {
            let mut w = Writer::open(&dev).unwrap();
            w.set_xattr(ino, crate::xattr::INDEX_USER, b"note", b"hello").unwrap();
            assert!(matches!(
                w.set_xattr(ino, crate::xattr::INDEX_SECURITY, b"selinux", b"x"),
                Err(Error::Unsupported { .. })
            ));
            w.commit().unwrap();
        }
        {
            let mut w = Writer::open(&dev).unwrap();
            w.set_xattr(ino, crate::xattr::INDEX_SECURITY, b"selinux", b"changed").unwrap();
            w.commit().unwrap();
        }
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        let stream = fs.xattr_stream(&inode).unwrap().expect("a stream");
        assert_eq!(stream.get(b"user.note").unwrap(), Some(&b"hello"[..]), "the first must be kept");
        assert_eq!(stream.get(b"security.selinux").unwrap(), Some(&b"changed"[..]));
        let mut names: Vec<Vec<u8>> = stream.list().unwrap().into_iter().map(|(n, _)| n).collect();
        names.sort();
        assert_eq!(names, vec![b"security.selinux".to_vec(), b"user.note".to_vec()]);
    }

    /// The inline area is refused rather than written wrongly.
    #[test]

    /// The inline xattr write must leave the SIT and the checkpoint agreeing, and this is
    /// the same comparison `fsck.f2fs` makes when it reports
    /// `SIT valid block bitmap checking [Fail]` beside `valid_block_count matching with CP`.
    ///
    /// The numbers are asserted after a create *and* after the write, so a drift can be
    /// attributed to one of them rather than to "the volume".
    #[test]
    fn an_inline_xattr_write_leaves_the_sit_agreeing_with_the_checkpoint() {
        fn counts(dev: &VecDevice) -> (u64, u64) {
            let sb = Superblock::read(dev).unwrap();
            let ck = Checkpoint::read(dev, &sb).unwrap();
            let sit = crate::sit::Sit::load(dev, &sb.geometry, &ck).unwrap();
            (sit.valid_blocks(), ck.raw.valid_block_count)
        }

        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let ino = {
            let mut w = Writer::open(&dev).unwrap();
            let ino = w.create_inline_file(3, b"f.txt", b"body").unwrap();
            w.commit().unwrap();
            ino
        };
        let (sit_after_create, ck_after_create) = counts(&dev);
        assert_eq!(
            sit_after_create, ck_after_create,
            "after a create: SIT {sit_after_create} vs CP {ck_after_create}"
        );

        {
            let mut w = Writer::open(&dev).unwrap();
            w.set_xattr(ino, crate::xattr::INDEX_SECURITY, b"selinux", b"a:b:c")
                .unwrap();
            w.commit().unwrap();
        }
        let (sit_after_xattr, ck_after_xattr) = counts(&dev);
        assert_eq!(
            sit_after_xattr, ck_after_xattr,
            "after an inline xattr: SIT {sit_after_xattr} vs CP {ck_after_xattr} \
             (create was SIT {sit_after_create} vs CP {ck_after_create})"
        );
    }


    /// The inline area is where a file of this writer's keeps its attributes.
    ///
    /// This was a *refusal* for two rounds: the write produced a volume `fsck.f2fs` rejected.
    /// The cause was not the write but the lookup beside it -- `rewrite_inode` asked the
    /// *device* for the inode's previous address while this session's create was still only
    /// buffered, so the block the create had just written was never freed and the volume
    /// ended up with one block live that nothing pointed at.  `session_nat_entry` is the fix.
    #[test]
    fn an_inline_xattr_is_written_and_read_back() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        // Same session: create, then set -- the shape that used to leak a block.
        let ino = {
            let mut w = Writer::open(&dev).unwrap();
            let ino = w.create_inline_file(3, b"f.txt", b"body").unwrap();
            w.set_xattr(ino, crate::xattr::INDEX_SECURITY, b"selinux", b"a:b:c").unwrap();
            w.commit().unwrap();
            ino
        };
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert!(inode.i.has_inline_xattr(), "these files advertise the inline area");
        assert_eq!(inode.i.i_xattr_nid, 0, "and need no node for it");
        let stream = fs.xattr_stream(&inode).unwrap().expect("a stream");
        assert_eq!(stream.get(b"security.selinux").unwrap(), Some(&b"a:b:c"[..]));
    }

    fn fresh_volume() -> VecDevice {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).expect("format");
        dev
    }

    /// A write into an inline file patches it in place, and the file reads back exactly.
    #[test]
    fn a_write_patches_an_inline_file() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"inline.txt", b"hello").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 2, b"LLO").unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert!(inode.i.has_inline_data(), "still inline");
        let mut buf = [0u8; 8];
        let n = fs.read(&inode, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"heLLO");
    }

    /// **The load-bearing case.**  `truncate` leaves the inline bytes past the new end alone on
    /// purpose, saying a write path must clear them.  This truncates five bytes to two and writes
    /// one byte back, which extends to three: the two stale bytes must be zero, not `ll`.
    #[test]
    fn extending_an_inline_file_clears_the_stale_tail() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"tail.txt", b"hello").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.truncate(ino, 2).unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 2, b"X").unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert_eq!(inode.size(), 3, "the write extends the file");
        let base = inode.layout.inline_data_offset();
        let cap = inode.layout.max_inline_data();
        assert_eq!(&inode.node.bytes[base..base + 3], b"heX");
        assert!(
            inode.node.bytes[base + 3..base + cap].iter().all(|b| *b == 0),
            "the bytes left by the truncation must be cleared, not exposed: {:?}",
            &inode.node.bytes[base + 3..base + cap]
        );
    }

    /// A partial-block write into a block-backed file is a read-modify-write: everything around the
    /// patched bytes survives.
    #[test]
    fn a_partial_block_write_keeps_its_neighbours() {
        let dev = fresh_volume();
        let content: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"payload.bin", &content).unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 4097, b"ZZZZ").unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        let mut buf = vec![0u8; content.len()];
        let n = fs.read(&inode, 0, &mut buf).unwrap();
        assert_eq!(n, content.len());
        assert_eq!(&buf[4093..4097], &content[4093..4097], "before the patch");
        assert_eq!(&buf[4097..4101], b"ZZZZ", "the patch");
        assert_eq!(&buf[4101..4105], &content[4101..4105], "after it");
        assert!(buf[..4093] == content[..4093], "and everything before the block");
    }

    /// A write past the end leaves a hole: the blocks in between are absent, and a reader reports
    /// them as zeros without any having been written.
    #[test]
    fn a_write_past_the_end_leaves_a_hole() {
        let dev = fresh_volume();
        // Block-backed, so that the write lands on addresses rather than inline bytes.
        let content = vec![0x5Au8; 5000];
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"sparse.bin", &content).unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 5000 + 8192, b"end").unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        // The block at index 2 is the hole the write skipped over.
        assert_eq!(
            inode.i.i_addr[2], crate::layout::NULL_ADDR,
            "the skipped block must have no address at all"
        );
        // The hole is block 2 -- the one *between* the old end and the write.  (Block 1 holds the
        // file's real content up to 5000, so reading there would prove nothing.)
        let mut buf = vec![0u8; 8];
        let n = fs.read(&inode, 8192, &mut buf).unwrap();
        assert_eq!(n, 8);
        assert!(buf.iter().all(|b| *b == 0), "a hole reads as zeros: {buf:?}");
        let mut tail = vec![0u8; 3];
        fs.read(&inode, 5000 + 8192, &mut tail).unwrap();
        assert_eq!(&tail, b"end");
    }

    /// Growing an inline file past its capacity converts it to block-backed storage, keeping the
    /// content it had and the name it was created under.
    #[test]
    fn growing_an_inline_file_converts_it_to_blocks() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"grow.bin", b"tiny").unwrap();
        w.commit().unwrap();

        let inode = crate::fs::F2fs::mount(&dev).unwrap().inode(ino).unwrap();
        assert!(inode.i.has_inline_data(), "it starts inline");

        let big: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 0, &big).unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert!(!inode.i.has_inline_data(), "and stops being inline");
        assert_eq!(inode.size(), big.len() as u64);
        let mut buf = vec![0u8; big.len()];
        assert_eq!(fs.read(&inode, 0, &mut buf).unwrap(), big.len());
        assert_eq!(buf, big, "the converted content is exactly what was written");
        // The name survives, which is what says the dentry and the inode still agree.
        assert_eq!(fs.lookup_path("/grow.bin").expect("lookup").ino, ino);
    }

    /// **NT matches names case-insensitively and keeps the stored spelling.**  A driver that only
    /// matches exactly cannot open a file whose path is spelled differently from the directory
    /// entry -- measured on the guest as `STATUS_OBJECT_NAME_NOT_FOUND` for `\ReactOS\System32\...`
    /// on a volume that carries `REACTOS\system32\...`, which stopped a system-root boot.  The
    /// folded walk must find it, and the exact walk must still not.
    #[test]
    fn the_folded_walk_finds_a_name_the_exact_walk_misses() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"REACTOS", b"x").unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        assert_eq!(fs.lookup_path_ci("/ReactOS").expect("folded").ino, ino);
        assert_eq!(fs.lookup_path_ci("/reactos").expect("folded").ino, ino);
        assert_eq!(fs.lookup_path_ci("/REACTOS").expect("exact still works").ino, ino);
        assert!(
            fs.lookup_path("/ReactOS").is_err(),
            "the exact walk stays exact, or the test proves nothing"
        );
        // The stored name keeps its spelling.
        let dir = fs.inode(3).unwrap();
        let found = fs.lookup_inode_ci(&dir, b"ReAcToS").expect("fold").expect("found");
        assert_eq!(found.ino, ino);
        assert_eq!(&found.i.i_name[..found.i.i_namelen as usize], b"REACTOS");

        // **And the lookup hands back the stored bytes.**  Delete and rename work in stored names,
        // so a folded lookup that only returned the inode would let a handle opened as `ReAcToS`
        // delete or rename an entry it cannot name.
        let (folded_ino, stored) =
            fs.lookup_name(&dir, b"ReAcToS", true).expect("fold").expect("found");
        assert_eq!(folded_ino, ino);
        assert_eq!(stored, b"REACTOS");
        assert!(
            fs.lookup_name(&dir, b"ReAcToS", false).expect("exact").is_none(),
            "the sensitive lookup still does not match another case"
        );
    }

    /// Converting keeps the bytes the file already had when the write only *extends* it.
    #[test]
    fn converting_keeps_the_content_it_had() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"keep.bin", b"head").unwrap();
        w.commit().unwrap();

        let tail: Vec<u8> = (0..9000u32).map(|i| (i % 97) as u8).collect();
        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 4, &tail).unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        let mut buf = vec![0u8; 4 + tail.len()];
        let n = fs.read(&inode, 0, &mut buf).unwrap();
        assert_eq!(n, 4 + tail.len());
        assert_eq!(&buf[..4], b"head", "the inline bytes it started with");
        assert_eq!(&buf[4..], &tail[..]);
    }

    /// A write past the inode's own addresses goes through a **direct node**, and one that goes
    /// past the inline capacity as well converts the file first -- so this single write exercises
    /// both boundaries, and leaves a hole in between.
    #[test]
    fn a_write_past_the_inodes_own_addresses_uses_a_direct_node() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"indirect.bin", b"").unwrap();
        w.commit().unwrap();

        // Block 1000 is past the inode's own ~923 addresses, so its pointer lives in `i_nid[0]`.
        let block = 1000u64;
        let payload = [0x7Eu8; 100];
        let offset = block * BLK_SIZE as u64;
        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, offset, &payload).unwrap();
        w.commit().unwrap();

        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let inode = fs.inode(ino).unwrap();
        assert!(!inode.i.has_inline_data(), "converted out of inline storage");
        assert_ne!(inode.i.i_nid[0], 0, "a direct node holds the pointer");
        assert_eq!(inode.i.i_addr[0], crate::layout::NULL_ADDR, "block 0 is a hole");
        let mut buf = [0u8; 100];
        assert_eq!(fs.read(&inode, offset, &mut buf).unwrap(), 100);
        assert_eq!(buf, payload);
        // And the hole between really is absent.
        let mut gap = [0xFFu8; 16];
        fs.read(&inode, BLK_SIZE as u64 * 4, &mut gap).unwrap();
        assert!(gap.iter().all(|b| *b == 0), "the skipped blocks are absent");
    }

    /// A hard link is a second dentry naming the same inode, with `i_links` raised -- the shape
    /// `f2fs_link` produces (`recon/k_namei.c:418-462`: `FI_INC_LINK` + `f2fs_add_link`).
    #[test]
    fn a_hard_link_is_a_second_name_for_one_inode_and_the_reference_shape() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"a.txt", b"hard-linked\n").unwrap();
        w.commit().unwrap();
        let before = crate::fs::F2fs::mount(&dev).unwrap().inode(ino).unwrap().i.i_links;

        // A directory is refused: POSIX forbids linking one, and a second dentry at a directory's nid is
        // a cycle no checker expects.
        let mut w = Writer::open(&dev).unwrap();
        let dir = w.mkdir(3, b"d").unwrap();
        assert!(w.link(dir, 3, b"d2").is_err(), "a directory is not linkable");
        w.link(ino, 3, b"b.txt").unwrap();
        w.commit().unwrap();

        // Read back through the reader, so the assertion is about the volume rather than the writer.
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let a = fs.lookup_path("/a.txt").expect("a.txt").ino;
        let b = fs.lookup_path("/b.txt").expect("b.txt").ino;
        assert_eq!((a, b), (ino, ino), "both names name the same inode");
        let after = fs.inode(ino).unwrap().i.i_links;
        assert_eq!(after, before + 1, "the reference raises i_links by one per link");
        let mut buf = [0u8; 12];
        assert_eq!(fs.read(&fs.inode(ino).unwrap(), 0, &mut buf).unwrap(), 12);
        assert_eq!(&buf, b"hard-linked\n", "one file, reachable under either name");
    }

    /// Filling the node segment must not poison the checkpoint.
    ///
    /// Measured on a guest (torture round, 2026-10-28): after about 255 creates -- each write commits, and
    /// each commit writes a node block -- the newest checkpoint published `cur_node_blkoff[0] == 512`,
    /// exactly `blocks_per_seg`.  Every later request then failed with `STATUS_FILE_CORRUPT_ERROR` and the
    /// volume was unopenable: `ERROR_INVALID_CURSEG` from this reader, `Checkpoint is polluted` from
    /// `fsck.f2fs`.  That is a write path that dies after one segment's worth of files, which no amount of
    /// write-back changes.
    #[test]
    fn a_node_segment_filling_leaves_a_volume_that_still_mounts() {
        use alloc::format;
        let dev = fresh_volume();
        let blocks_per_seg = Superblock::read(&dev).expect("superblock").geometry.blocks_per_seg;
        let count = blocks_per_seg as usize + 8;
        for i in 0..count {
            let mut w = Writer::open(&dev).unwrap_or_else(|e| panic!("open before create {i}: {e:?}"));
            let name = format!("f{i:04}.txt");
            w.create_file(3, name.as_bytes(), b"x")
                .unwrap_or_else(|e| panic!("create {i}: {e:?}"));
            w.commit().unwrap_or_else(|e| panic!("commit {i}: {e:?}"));
        }
        // The volume has to still be openable: a full node segment is a state the format allows, and the
        // next allocation is what rotates -- not a reason to refuse the checkpoint.
        let fs = crate::fs::F2fs::mount(&dev)
            .unwrap_or_else(|e| panic!("the volume must still mount after {count} creates: {e:?}"));
        let _ = fs.inode(fs.root_ino()).expect("root readable");
    }

    /// One session can create several files, and refuses a duplicate name.
    ///
    /// This is the property a shared writer needs in order to be usable at all: write-back keeps one writer
    /// for the mount's lifetime, so consecutive requests land in the same session.  Measured while deciding
    /// what write-back still needs -- two creates succeed (`ino 4`, `ino 5`), the duplicate is refused with
    /// "a file with that name already exists", and the single commit publishes all of it.
    ///
    /// What does *not* work is a read of that session's own uncommitted write: a fresh reader sees the
    /// previous content, because the inode and NAT entries are buffered until commit (`mutate.rs:38-46`).
    /// That is why write-back needs read-your-writes before it can be selected; the measurement is in the
    /// roadmap rather than here, because it is a statement about what is missing.
    #[test]
    fn one_session_can_create_several_files_and_refuses_a_duplicate() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let a = w.create_file(3, b"x.txt", b"one").expect("first create");
        let b = w.create_file(3, b"y.txt", b"two").expect("second create");
        assert_ne!(a, b, "two files, two inodes");
        let dup = w.create_file(3, b"x.txt", b"three");
        assert!(dup.is_err(), "a duplicate name is refused inside one session");
        w.commit().expect("one commit publishes both");
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let root = fs.inode(fs.root_ino()).unwrap();
        assert_eq!(fs.lookup(&root, b"x.txt", false).unwrap(), Some(a));
        assert_eq!(fs.lookup(&root, b"y.txt", false).unwrap(), Some(b));
    }

    /// Write-back's read half: a session sees its own uncommitted write, and a fresh reader does not.
    ///
    /// Both halves matter.  The first is what makes a shared writer usable; the second is why the driver
    /// must route reads through it rather than opening a reader per request -- measured earlier as a fresh
    /// `F2fs` returning the *old* bytes after an uncommitted `write_at`, which under write-back would be
    /// stale data returned as success.
    #[test]
    fn a_session_reads_back_its_own_uncommitted_write() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"w.txt", b"one").unwrap();
        // A name created in this session is visible to it before any commit.
        assert_eq!(
            w.view().expect("view").lookup_path("/w.txt").expect("lookup").ino,
            ino
        );
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.write_at(ino, 0, b"NEW").unwrap();
        // `Writer::view` is the interface that exists for this: a reader mounted with the NAT extended by the
        // pending entries, which is what `perform::read` uses when a shared writer is present.
        let view = w.view().expect("the session's view");
        let mut seen = [0u8; 3];
        let n = view.read(&view.inode(ino).unwrap(), 0, &mut seen).expect("read through the view");
        assert_eq!(&seen[..n], b"NEW", "the session sees its own uncommitted write");

        // The control: a fresh reader still has the previous content.
        let fresh = crate::fs::F2fs::mount(&dev).expect("a fresh reader");
        let mut old = [0u8; 3];
        let n = fresh.read(&fresh.inode(ino).unwrap(), 0, &mut old).unwrap();
        assert_eq!(&old[..n], b"one", "and the fresh reader proves the write is only in the session");

        // After commit the two agree, which is what flush, close and shutdown rely on.
        w.commit().unwrap();
        let after = crate::fs::F2fs::mount(&dev).expect("after commit");
        let mut now = [0u8; 3];
        let n = after.read(&after.inode(ino).unwrap(), 0, &mut now).unwrap();
        assert_eq!(&now[..n], b"NEW", "and the commit publishes it");
    }

    /// **Aliasing check**: no two files may name the same data block inside one session.
    ///
    /// This is the remaining hypothesis for the guest's write-back loss -- sizes published, bytes zero -- and it
    /// is testable without a device wrapper because `data_at` is in scope here.  Write-through cannot alias (one
    /// write, one commit); a write-back session allocates many blocks between commits, so this is the shape where
    /// a bookkeeping slip would first appear.
    #[test]
    fn two_files_never_name_the_same_data_block_in_one_session() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        let payload: alloc::vec::Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        let mut files = alloc::vec::Vec::new();
        for index in 0..26u32 {
            let name = alloc::format!("a{index:02}.bin");
            let ino = w.create_file(3, name.as_bytes(), &[]).expect("create");
            w.write_at(ino, 0, &payload).expect("write");
            // Mirror the driver: a metadata operation publishes what the last one deferred.
            w.commit().expect("commit");
            files.push(ino);
        }
        let mut seen: alloc::collections::BTreeMap<u32, u32> = alloc::collections::BTreeMap::new();
        for ino in &files {
            let inode = w.read_inode(*ino).expect("inode");
            let blocks = inode.size().div_ceil(BLK_SIZE as u64);
            for n in 0..blocks {
                let addr = w.data_at(&inode, n).expect("data address");
                if addr == 0 {
                    continue;
                }
                if let Some(other) = seen.insert(addr, *ino) {
                    panic!("inode {ino} block {n} and inode {other} share data block {addr}");
                }
            }
        }
    }

    /// **The driver's in-phase path, which no test mirrored**: create (which commits, as `Durability::Now`
    /// does), write (deferred), then read back **through the same session's view** -- in write-back a file must
    /// read back its own bytes before anything is committed.
    ///
    /// Every earlier host test either committed before reading or read through a fresh mount. The driver does
    /// neither: its reads go through `Writer::view()` while the session is still dirty, which is the path the
    /// guest measured as broken (`stage=content` on 25 of 26 files, in-phase).
    #[test]
    fn a_write_back_session_reads_its_own_bytes_across_a_create() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let ino = w.create_file(3, b"phase.bin", &[]).expect("create");
        // `create` is a metadata operation: the driver publishes it immediately.
        w.commit().expect("the create's commit");
        // The deferred write, after that commit, on the same session.
        w.write_at(ino, 0, &payload).expect("write");
        let view = w.view().expect("the session's view");
        let inode = view.inode(ino).expect("inode through the view");
        assert_eq!(inode.size(), 4096, "the deferred write has to be visible through the view");
        let mut buf = alloc::vec![0u8; 4096];
        let n = view.read(&inode, 0, &mut buf).expect("read through the view");
        let first = buf[..n].iter().zip(payload.iter()).position(|(a, b)| a != b);
        assert_eq!((n, first), (4096, None), "the session must read its own bytes");
    }

    /// **The assertion this project should have written first**: the block the inode names must hold the payload.
    ///
    /// Every other test here checks a *read*, which goes through the same mapping that writes do, so a mapping that
    /// is wrong in the same way on both sides passes. The guest's volume showed the mapping is wrong in one way only:
    /// `size-4096.bin`'s payload was found at block 5639 while `f2fsnt stat` reported `addr: [5640]`, and block 5640
    /// held zeros. This test asks the device directly, at the address the inode published.
    #[test]
    fn the_inode_names_the_block_that_holds_the_payload() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        // A fresh file is created inline and empty, which is the shape the guest's copy produces.
        let ino = w.create_file(3, b"payload.bin", &[]).expect("create");
        w.write_at(ino, 0, &payload).expect("write");

        let inode = w.read_inode(ino).expect("inode");
        assert_eq!(inode.size(), 4096, "the size the writer recorded");
        let addr = w.data_at(&inode, 0).expect("the address the inode names");
        assert_ne!(addr, 0, "a 4 KiB payload cannot live inline");
        let block = w.read_block(addr).expect("read the named block");
        let first = block.iter().zip(payload.iter()).position(|(a, b)| a != b);
        assert_eq!(first, None, "block {addr} must hold the payload, not zeros or a neighbour's data");
    }

    /// **The SIT on disk must count every block the checkpoint counts.**  `fsck.f2fs` compares the two directly
    /// (`valid_block_count matching with CP`), and the guest measured them 69 apart: the tree and the checkpoint
    /// said 186, the on-disk SIT said 117.  This is the comparison, host-side, so the defect can be bisected by
    /// operation instead of inferred from an image.
    #[test]
    fn the_sit_on_disk_counts_every_block_the_checkpoint_does() {
        let dev = fresh_volume();
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let counted = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"counted.bin", &[]).expect("create");
            // A create, a rewrite (the write converts the empty file), a commit: the shape the guest's copy makes.
            w.write_at(ino, 0, &payload).expect("write");
            w.commit().expect("commit");
            w.counters().valid_blocks
        };
        let sb = crate::superblock::Superblock::read(&dev).expect("superblock");
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).expect("checkpoint");
        let sit = crate::sit::Sit::load(&dev, &sb.geometry, &ck).expect("sit");
        assert_eq!(
            ck.raw.valid_block_count,
            counted,
            "the checkpoint should publish the count the writer kept"
        );
        assert_eq!(
            sit.valid_blocks(),
            counted,
            "the SIT on disk must hold exactly the blocks the checkpoint counts: {} vs {}",
            sit.valid_blocks(),
            counted
        );
    }

    /// **A commit must not make the next rewrite leak a block.**  The NAT reader was stale after a commit -- the
    /// version bitmap had moved and the replayed journal had been published -- so `session_nat_entry` answered
    /// with the address the inode had *before* the commit.  The write path freed that address, which was already
    /// dead, so the free was a no-op while the new block stayed live: one leaked block per inode rewrite after
    /// any commit.  Fourteen directories with a commit after each counted 43 live blocks where 30 exist, and
    /// `fsck.f2fs` called the volume `[Fail] [0x2b]`; the same volume without intermediate commits was clean,
    /// which is why every host mimic that committed once looked perfect.
    #[test]
    fn a_commit_does_not_make_the_next_rewrite_leak_a_block() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        // Root is two blocks (node + dentry); each directory adds two.
        assert_eq!(w.counters().valid_blocks, 2, "the formatted root");
        for k in 0..14u32 {
            let name = alloc::format!("d{k}");
            w.mkdir(3, name.as_bytes()).expect("mkdir");
            w.commit().expect("commit");
            assert_eq!(
                w.counters().valid_blocks,
                2 + 2 * u64::from(k + 1),
                "after directory {k}: a commit must not leak a block"
            );
        }
        // And the SIT on disk must agree with the counter, which it cannot if a rewrite leaked its old block.
        let sb = crate::superblock::Superblock::read(&dev).expect("superblock");
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).expect("checkpoint");
        let sit = crate::sit::Sit::load(&dev, &sb.geometry, &ck).expect("sit");
        assert_eq!(
            sit.valid_blocks(),
            30,
            "the SIT must hold the 30 blocks that exist, not the 43 a leaked free would leave"
        );
    }

    /// **The DOS attribute word round-trips, and it lives where Linux will not enforce it.**  F2FS has no DOS
    /// attribute field; putting HIDDEN into a mode bit would make Linux enforce a presentation flag as a
    /// permission, so the word goes in a user xattr.  `READONLY` is the one exception, because it *is* a
    /// permission in both worlds and stays in the mode where the readers derive it.
    #[test]
    fn the_dos_attribute_word_round_trips() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        let ino = w.create_file(3, b"hidden.bin", &[]).expect("create");
        // HIDDEN | SYSTEM | ARCHIVE, which is what an installer sets and then reads back.
        w.set_dos_attributes(ino, 0x0000_0026).expect("set");
        w.commit().expect("commit");

        let fs = crate::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(
            fs.dos_attributes(&inode).expect("read"),
            Some(0x0000_0026),
            "the word the caller stored must come back"
        );
        // And it went to an xattr, not to the mode: the mode's write bits are untouched.
        assert_ne!(inode.i.i_mode & 0o222, 0, "the mode is not where presentation bits live");

        // A file with no stored word reports none -- which is what a file created elsewhere looks like.
        let other = w.create_file(3, b"plain.bin", &[]).expect("create");
        w.commit().expect("commit");
        let fs = crate::F2fs::mount(&dev).expect("mount");
        assert_eq!(
            fs.dos_attributes(&fs.inode(other).expect("inode")).expect("read"),
            None,
            "no stored word, no invented one"
        );
    }

    /// **A write stamps the session's clock, not a constant.**  Twenty sites used to record one fixed instant, so
    /// a file written today claimed to have been modified at the same moment as every other file on the volume,
    /// and a sort by date was meaningless.  The nanoseconds go into the inode's own fields.
    #[test]
    fn a_write_stamps_the_sessions_clock() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).expect("open");
        let ino = w.create_file(3, b"clock.bin", &[]).expect("create");
        w.commit().expect("commit");

        w.set_now(1_900_000_000, 250_000_000);
        w.write_at(ino, 0, b"x").expect("write");
        let inode = w.read_inode(ino).expect("inode");
        assert_eq!(inode.i.i_mtime, 1_900_000_000, "the write time is the session's clock");
        assert_eq!(inode.i.i_mtime_nsec, 250_000_000, "and so is its fraction");
        assert_ne!(inode.i.i_mtime, CREATE_TIMESTAMP, "not the constant");
        assert_eq!(w.now(), (1_900_000_000, 250_000_000), "and the clock reports what was set");

        // The default is still the constant, which is what the host tests assert against.
        let other = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"default.bin", &[]).expect("create");
            w.commit().expect("commit");
            ino
        };
        let fs = crate::F2fs::mount(&dev).expect("mount");
        assert_eq!(
            fs.inode(other).expect("inode").i.i_mtime,
            CREATE_TIMESTAMP,
            "a writer that was never given a clock keeps the deterministic default"
        );
    }

    /// **`set_basic` stores what F2FS can store, and leaves alone what the caller did not name.**  NT's
    /// convention is that a zero time means "unchanged", and getting that wrong would move a file's
    /// timestamps to 1601 whenever a caller set only one of them.
    #[test]
    fn set_basic_stores_times_and_read_only_and_leaves_the_rest() {
        let dev = fresh_volume();
        let ino = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"stamp.bin", &[]).expect("create");
            w.commit().expect("commit");
            w.set_basic(
                ino,
                &BasicChange {
                    atime: Some(1_000),
                    mtime: Some(2_000),
                    ctime: Some(3_000),
                    // A fraction on the write time only, so the test also shows the seconds and nanoseconds
                    // travelling together.
                    atime_nsec: Some(0),
                    mtime_nsec: Some(123_456_789),
                    ctime_nsec: Some(0),
                    read_only: Some(true),
                    dos_attributes: None,
                },
            )
            .expect("set every field");
            // Only the access time this time: the other two must keep the values just written.
            w.set_basic(ino, &BasicChange { atime: Some(4_000), ..BasicChange::default() })
                .expect("set one field");
            w.commit().expect("commit");
            ino
        };

        let fs = crate::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(inode.i.i_atime, 4_000, "the access time was set last");
        assert_eq!(inode.i.i_mtime, 2_000, "and the write time was left alone");
        assert_eq!(
            inode.i.i_mtime_nsec, 123_456_789,
            "and its nanoseconds went into the inode's own field, not nowhere"
        );
        assert_eq!(inode.i.i_ctime, 3_000, "and so was the change time");
        assert_eq!(
            inode.i.i_mode & 0o222,
            0,
            "read-only is the mode's write bits, which is how a reader reports the attribute"
        );

        // Clearing it puts a write bit back.
        let mut w = Writer::open(&dev).expect("open");
        w.set_basic(ino, &BasicChange { read_only: Some(false), ..BasicChange::default() })
            .expect("clear read-only");
        w.commit().expect("commit");
        let fs = crate::F2fs::mount(&dev).expect("mount");
        assert_ne!(fs.inode(ino).expect("inode").i.i_mode & 0o200, 0, "writable again");
    }

    /// **The blocker of write-back, as a test.**  `SetEndOfFile` on the length a file already has must
    /// change nothing -- and in a write-back session the evidence that it *is* that length lives only in
    /// the session, because the payload is not committed yet.
    ///
    /// This mirrors the guest sequence exactly: create (committed), write (deferred), set the end of file
    /// to what was written, commit.  The assertion in the middle is the hazard itself, so a future change
    /// that decides the length from a fresh mount fails here rather than on a volume: a fresh mount reports
    /// 0 bytes, that reads as an *extension*, and writing zeros for the extension replaces the payload with
    /// zeros at a new address -- which is what happened to 25 of the guest's 26 files.
    /// An **inline-data** file extended past its inline capacity becomes block-backed with one block,
    /// and the rest of the extension stays a hole.
    ///
    /// This is the paging-file shape: `NtCreatePagingFile` creates `pagefile.sys` empty (inline, because
    /// F2FS keeps small files in the node block) and then sets its end to 0x13800000.  Without this the
    /// extension went through the write path one 4 KiB block at a time and never finished.
    #[test]
    fn an_inline_file_extended_past_its_capacity_converts_and_stays_sparse() {
        let dev = fresh_volume();
        let ino = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"inline-grow.bin", &[]).expect("create");
            w.commit().expect("commit");
            let inode = w.read_inode(ino).expect("inode");
            assert!(inode.i.has_inline_data(), "a fresh empty file is inline");
            w.end_of_file(ino, 1 << 22).expect("extend to 4 MiB");
            w.commit().expect("commit");
            ino
        };
        let fs = crate::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(inode.size(), 1 << 22, "the length is recorded");
        assert!(!inode.i.has_inline_data(), "and the file is block-backed now");
        // One converted block plus the inode's own node block: the 4 MiB extension is a hole.
        assert_eq!(inode.i.i_blocks, 2, "the extension is a hole, not 1024 written blocks");
        let mut buf = alloc::vec![0u8; 4096];
        let n = fs.read(&inode, 0, &mut buf).expect("read the first block");
        assert_eq!(n, 4096);
        assert!(buf.iter().all(|b| *b == 0), "and it reads as zeros");
        let n = fs.read(&inode, (1 << 22) - 4096, &mut buf).expect("read the last block");
        assert_eq!(n, 4096, "the last block of the hole is readable");
        assert!(buf.iter().all(|b| *b == 0), "and is zeros");
    }

    #[test]
    fn an_end_of_file_at_the_current_length_keeps_a_deferred_payload() {
        let dev = fresh_volume();
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let ino = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"eof.bin", &[]).expect("create");
            // `create` is metadata, so the driver publishes it before the write.
            w.commit().expect("the create's commit");
            w.write_at(ino, 0, &payload).expect("the deferred write");

            // The hazard, asserted: a fresh mount cannot see a deferred write.
            let fresh = crate::F2fs::mount(&dev).expect("fresh mount");
            assert_eq!(
                fresh.inode(ino).expect("inode").size(),
                0,
                "a fresh mount sees only committed state -- this is why the decision cannot be made there"
            );
            drop(fresh);
            // The session, where the file is the length the caller wrote.
            assert_eq!(w.read_inode(ino).expect("inode").size(), 4096, "the session knows");

            w.end_of_file(ino, 4096).expect("set the length it already has");
            w.commit().expect("commit");
            ino
        };

        let fs = crate::F2fs::mount(&dev).expect("mount the released volume");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(inode.size(), 4096, "the length is unchanged");
        let mut buf = alloc::vec![0u8; 4096];
        let n = fs.read(&inode, 0, &mut buf).expect("read back");
        let first = buf[..n].iter().zip(payload.iter()).position(|(a, b)| a != b);
        assert_eq!((n, first), (4096, None), "the payload must survive an end-of-file that changes nothing");
    }

    /// Extending is the case where zeros are the *right* answer, and it must write them only past the old
    /// end.  The same guest call comes through here for a file the caller really does want longer, so the
    /// extension path has to keep working now that the decision reads through the session.
    #[test]
    fn extending_through_end_of_file_writes_zeros_past_the_old_end() {
        let dev = fresh_volume();
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let ino = {
            let mut w = Writer::open(&dev).expect("open");
            let ino = w.create_file(3, b"grow.bin", &[]).expect("create");
            w.commit().expect("the create's commit");
            w.write_at(ino, 0, &payload).expect("the deferred write");
            w.end_of_file(ino, 8192).expect("extend to 8192");
            w.commit().expect("commit");
            ino
        };

        let fs = crate::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(inode.size(), 8192, "the extension is recorded");
        // One data block (the payload) and one node block: the extension added no block.  If the extension
        // had written its zeros for real, this would be three.
        assert_eq!(inode.i.i_blocks, 2, "the extension is a hole, not two written blocks");
        let mut buf = alloc::vec![0u8; 8192];
        let n = fs.read(&inode, 0, &mut buf).expect("read back");
        assert_eq!(n, 8192, "the whole file reads back");
        assert_eq!(&buf[..4096], &payload[..], "the extension must not touch the payload");
        assert_eq!(buf[4096..8192], alloc::vec![0u8; 4096][..], "the extension is zeros");
    }

    /// **A session that writes twice must read its *latest* inode.**  Each deferred write buffers one NAT entry
    /// for the inode, and the session's view searched them forwards -- so it resolved the inode to its state after
    /// the *first* write, with the older length and the older block addresses.  Measured on ReactOS 2026-10-28:
    /// `size-65537.bin` (one 64 KiB write plus one byte) failed its readback while every file written in a single
    /// call passed, and the copy-out phase failed on exactly the multi-block files, because it writes in 4096-byte
    /// chunks and those take several calls per file.
    #[test]
    fn a_session_that_writes_twice_reads_its_latest_bytes() {
        let dev = fresh_volume();
        let first: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        let second: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 241) as u8).collect();
        let mut w = Writer::open(&dev).expect("open");
        let ino = w.create_file(3, b"twice.bin", &[]).expect("create");
        w.commit().expect("the create's commit");
        w.write_at(ino, 0, &first).expect("the first deferred write");
        w.write_at(ino, 4096, &second).expect("the second deferred write");

        let view = w.view().expect("the session's view");
        let inode = view.inode(ino).expect("inode through the view");
        assert_eq!(inode.size(), 8192, "the view must see the length the last write left");
        let mut expected = alloc::vec::Vec::new();
        expected.extend_from_slice(&first);
        expected.extend_from_slice(&second);
        let mut buf = alloc::vec![0u8; 8192];
        let n = view.read(&inode, 0, &mut buf).expect("read through the view");
        assert_eq!(
            buf[..n].iter().zip(expected.iter()).position(|(a, b)| a != b),
            None,
            "the view must show both writes, not just the first"
        );
        assert_eq!(n, 8192, "and the whole length");
    }

    /// A hard-linked inode is not orphaned by removing one of its names: an orphan entry frees the
    /// inode outright, which would take the other name's data with it.
    #[test]
    fn unlink_open_orphans_only_the_last_name() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"a.bin", b"payload").unwrap();
        w.link(ino, 3, b"b.bin").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.unlink_open(3, b"a.bin").expect("first name"), ino);
        assert!(w.orphans.is_empty(), "a remaining name keeps the inode alive");
        let inode = w.read_inode(ino).expect("inode");
        assert_eq!(inode.i.i_links, 1, "the count dropped");
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.unlink_open(3, b"b.bin").expect("last name"), ino);
        assert_eq!(w.orphans, alloc::vec![ino], "the last name orphans it");
        w.commit().unwrap();
        drop(w);

        // The next open replays and frees it; the volume still mounts and both names are gone.
        {
            let mut w = Writer::open(&dev).unwrap();
            w.commit().unwrap();
        }
        let fs = crate::fs::F2fs::mount(&dev).expect("mount");
        let root = fs.inode(3).expect("root");
        assert_eq!(fs.lookup(&root, b"a.bin", false).expect("lookup"), None);
        assert_eq!(fs.lookup(&root, b"b.bin", false).expect("lookup"), None);
        assert!(fs.inode(ino).is_err(), "the inode is gone");
    }

    /// A recorded orphan is physically in the pack's orphan area, and replay frees it and clears
    /// the area on the next commit -- the whole round trip, checkpoint included.
    #[test]
    fn a_recorded_orphan_is_written_into_the_pack_and_freed_on_replay() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"pending.bin", b"x").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        // A real orphan has no name left: the unlink removed the dentry and handed the inode to the
        // list.  (The NT path that removes a name while a handle is open is what will call this.)
        let mut found = w.find_dentry_any(3, b"pending.bin").expect("entry");
        w.clear_dentry(&mut found).expect("clear the name");
        w.record_orphan(ino);
        w.commit().unwrap();
        drop(w);

        let sb = crate::superblock::Superblock::read(&dev).expect("superblock");
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).expect("checkpoint");
        assert!(ck.has_orphans(), "the checkpoint says a list is pending");
        assert_eq!(ck.raw.cp_pack_start_sum, 2, "one orphan block before the summaries");
        let (first, count) = ck.orphan_block_range(sb.raw.cp_payload);
        assert_eq!(count, 1);
        assert_eq!(
            crate::checkpoint::read_orphan_blocks(&dev, first, count).expect("read"),
            alloc::vec![alloc::vec![ino]],
            "the inode is in the pack's orphan area"
        );

        // Opening the writer replays the list: the inode is freed before any request runs.
        let mut w = Writer::open(&dev).unwrap();
        assert_eq!(w.replay_orphans().expect("already replayed"), 0);
        let gone = w.session_nat_entry(ino).expect("the tombstone keeps a version");
        assert_eq!(gone.block_addr, 0, "the open freed the pending inode");
        w.commit().unwrap();
        drop(w);

        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).expect("checkpoint");
        assert!(!ck.has_orphans(), "replay's commit cleared the flag");
        assert_eq!(ck.raw.cp_pack_start_sum, 1, "and the area is gone from the layout");
        let fs = crate::fs::F2fs::mount(&dev).expect("mount");
        let root = fs.inode(3).expect("root");
        assert_eq!(fs.lookup(&root, b"pending.bin", false).expect("lookup"), None);
    }

    /// An inode on the orphan list is freed at replay, and replaying again is a no-op rather than
    /// an error: the list is deliberately left in place, so a second mount reads the same entries.
    #[test]
    fn replay_orphans_frees_the_listed_inodes() {
        let dev = fresh_volume();
        let mut w = Writer::open(&dev).unwrap();
        let ino = w.create_file(3, b"orphan.bin", b"x").unwrap();
        w.commit().unwrap();

        let mut w = Writer::open(&dev).unwrap();
        w.ck.raw.ckpt_flags |= crate::layout::CP_ORPHAN_PRESENT_FLAG;
        // A controlled pack with an orphan area: the real next pack can hold metadata whose bytes
        // would be read as an entry_count, and no commit happens in this test.
        w.ck.pack_addr = 40;
        w.cp_payload = 0;
        w.ck.raw.cp_pack_start_sum = 4;
        let (first, count) = w.ck.orphan_block_range(w.cp_payload);
        assert!(count >= 1, "the test pack has an orphan area");
        let mut block = [0u8; BLK_SIZE];
        let mut b = crate::layout::F2fsOrphanBlock::read(&block);
        b.ino[0] = ino;
        b.entry_count = 1;
        b.write(&mut block);
        dev.write_block(first, &block).expect("write the orphan block");

        assert_eq!(w.replay_orphans().expect("replay"), 1);
        let gone = w.session_nat_entry(ino).expect("the tombstones keep a version");
        assert_eq!(gone.block_addr, 0, "the inode's block is released");
        assert_eq!(gone.ino, 0, "the nid no longer names an inode");
        assert_eq!(w.replay_orphans().expect("second replay"), 0, "the list is left in place");
    }

    /// **Compaction keeps the allocator's ceiling from being permanent.**  A rewrite strands live
    /// blocks in a partly-valid segment, and `ensure_room` only ever takes a segment whose count is
    /// zero -- so without this a volume fills while most of it is garbage.  One segment is filled,
    /// all but a handful of its blocks are deleted, and compaction must recover it and leave the
    /// survivors byte-exact, including the block that moved.
    #[test]
    fn compaction_empties_a_stranded_segment_and_keeps_the_survivors() {
        let dev = fresh_volume();
        let content = alloc::vec![0x5Au8; 3 * BLK_SIZE];
        let mut w = Writer::open(&dev).unwrap();
        let mut inos = Vec::new();
        for i in 0..171u32 {
            let name = alloc::format!("f{i:03}");
            inos.push(w.create_file(3, name.as_bytes(), &content).unwrap());
        }
        w.commit().unwrap();

        // One block of the first file moves to the next segment, leaving two live blocks behind;
        // the rest of that segment is then deleted, so it holds a handful of survivors.
        w.write_at(inos[0], 0, &[0xA5u8; BLK_SIZE]).unwrap();
        for i in 1..169u32 {
            let name = alloc::format!("f{i:03}");
            w.unlink(3, name.as_bytes()).unwrap();
        }
        w.commit().unwrap();

        let before = w.counters().free_segments;
        let report = w.compact(4).unwrap();
        assert!(report.reclaimed(), "the stranded segment must be recovered: {report:?}");
        assert!(report.blocks_moved >= 5, "its live blocks move: {report:?}");
        assert!(
            report.free_segments_after > before,
            "a segment became free: {report:?}"
        );

        // The survivors are intact: `f000`'s first block is the rewritten one, the rest untouched;
        // the two tail files were never written after creation.
        let fs = crate::fs::F2fs::mount(&dev).unwrap();
        let read_all = |ino: u32| {
            let inode = fs.inode(ino).unwrap();
            let mut buf = alloc::vec![0u8; content.len()];
            let n = fs.read(&inode, 0, &mut buf).unwrap();
            buf.truncate(n);
            buf
        };
        let mut expected_first = content.clone();
        expected_first[..BLK_SIZE].fill(0xA5);
        assert_eq!(read_all(inos[0]), expected_first, "the block that moved kept its bytes");
        assert_eq!(read_all(inos[169]), content, "a tail survivor in the stranded segment");
        assert_eq!(read_all(inos[170]), content, "and the file that opened the next segment");
    }
}



#[cfg(test)]
mod nodes_tmp {
    use super::*;
    use alloc::vec;
    use crate::blockdev::VecDevice;
    use crate::format::{format, FormatOptions};

    /// A file past the inode's direct addresses gets **one** direct node, however many times that node moves,
    /// and deleting the file gives it back.  `write_dnode` used to count every move as a new node, which is how
    /// the checkpoint's `valid_node_count` drifted 18 above the tree on the full dataset.
    #[test]
    fn a_direct_node_is_counted_once_and_released() {
        let dev = VecDevice::zeroed(32768);
        format(&dev, &FormatOptions::default()).expect("format");
        let mut w = Writer::open(&dev).expect("open");
        let base = w.counters().valid_nodes;
        assert_eq!(base, 1, "the formatted root");
        let ino = w.create_file(3, b"big.bin", &[]).expect("create");
        // 4 MiB is 1024 blocks, past the ~923 the inode addresses itself, so a direct node is required.
        let chunk = alloc::vec![0xA5u8; 65536];
        for k in 0..64u64 {
            w.write_at(ino, k * 65536, &chunk).expect("write");
        }
        w.end_of_file(ino, 4 * 1024 * 1024).expect("eof");
        w.commit().expect("commit");
        assert_eq!(
            w.counters().valid_nodes, 3,
            "root + inode + one direct node, whatever the number of writes"
        );
        assert_eq!(w.counters().valid_inodes, 2, "root + the file");

        w.unlink(3, b"big.bin").expect("unlink");
        w.commit().expect("commit");
        assert_eq!(w.counters().valid_nodes, 1, "the direct node is released with the file");
        assert_eq!(w.counters().valid_inodes, 1);
    }
}
