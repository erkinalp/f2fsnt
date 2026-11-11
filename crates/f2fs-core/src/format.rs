// SPDX-License-Identifier: GPL-2.0-only
//! Formatting a volume — the `f2format` half of the pair with `f2chk`.
//!
//! # What "formatted" means, and what `mkfs.f2fs` actually leaves behind
//!
//! Reading a freshly formatted volume is instructive, because it is *not* the
//! fully-consistent state a working filesystem settles into:
//!
//! * the **SIT area is entirely zero**, even for the segments that hold the root
//!   inode and the root directory block;
//! * the **SSA area is entirely zero**, likewise;
//! * the live blocks are accounted for *only* by the checkpoint's curseg cursors
//!   (`cur_*_segno` / `cur_*_blkoff`) plus the summary blocks carried inside the
//!   checkpoint pack.
//!
//! That is a legitimate state — the kernel reconstructs the segments from the
//! checkpoint on mount, and `fsck.f2fs` accepts it — and it makes formatting much
//! smaller than it first appears.  This implementation reproduces that state
//! deliberately rather than inventing a more "complete" one.
//!
//! # Layout written
//!
//! ```text
//! [0 .. 1024)            reserved
//! block 0 + 1024         superblock copy 0
//! block 1 + 1024         superblock copy 1
//! [cp_blkaddr ..)        checkpoint pack 1: cp, data sum, 3 node sums, cp
//! [cp_blkaddr + 512 ..)  checkpoint pack 2 (same contents)
//! [sit_blkaddr ..)       SIT area (zero)
//! [nat_blkaddr ..)       NAT area: the three reserved nids plus the root inode
//! [ssa_blkaddr ..)       SSA area (zero)
//! [main_blkaddr ..)      root inode node in HOT_NODE, root dentry in HOT_DATA
//! ```
//!
//! # Versioning contract
//!
//! Parity with `f2fs-tools`: `major_ver`/`minor_ver` are the *format* version
//! (1 and 16 for f2fs-tools 1.16.0) and are not a compatibility gate — the kernel
//! never reads them.  `feature` is the gate, and it is set to 0 here because a
//! freshly formatted volume earns no feature bits.  `version[]` is written
//! without a timestamp, and `init_version[]` records the same string; unlike
//! `fsck.f2fs`, formatting has no "last writer" to preserve.  See
//! `docs/nt-integration.md`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::checkpoint::Pack;
use crate::error::{Error, FsError, Result};
use crate::layout::{BLK_SIZE, F2fsSuperBlock, SUPER_OFFSET, NR_CURSEG_PERSIST_TYPE, SIT_ENTRY_PER_BLOCK, NAT_ENTRY_PER_BLOCK, SUPER_MAGIC, BLK_BITS, MAX_VOLUME_NAME, FEATURE_SB_CHKSUM, VERSION_LEN, VERSION_NAME_LEN, F2fsInode, NODE_BODY_SIZE, NodeFooter, NODE_FOOTER_SIZE, F2fsDirEntry, F2FS_DOT_HASH, DENTRY_OFF, FILENAME_OFF, F2FS_SLOT_LEN, F2fsNatEntry, F2fsCheckpoint, CP_UMOUNT_FLAG, CP_TRIMMED_FLAG, CP_COMPACT_SUM_FLAG, NR_CURSEG_NODE_TYPE, CP_CHKSUM_OFFSET, F2fsSitEntry, SIT_VBLOCK_MAP_SIZE, SIT_VBLOCKS_SHIFT, NR_CURSEG_DATA_TYPE, SUM_TYPE_NODE, SUM_TYPE_DATA, F2fsSummary, SummaryFooter, SUM_FOOTER_OFF, SUM_JOURNAL_SIZE};
use crate::superblock::Geometry;
use crate::BlockDevice;

/// Options for [`format`].
#[derive(Debug, Clone)]
pub struct FormatOptions {
    /// Volume label, at most [`MAX_VOLUME_NAME`] UTF-16 units.
    pub label: String,
    /// Volume UUID.
    pub uuid: [u8; 16],
    /// Version string recorded in `version[]` and `init_version[]`.
    pub version: String,
    /// Segments held back for garbage collection (`rsvd_segment_count`).
    pub reserved_segments: Option<u32>,
    /// Overprovision segments (`overprov_segment_count`).
    pub overprovision_segments: Option<u32>,
    /// Segments per section: the `mkfs.f2fs -s N` option, stored as the superblock's
    /// `segs_per_sec`.
    ///
    /// A section is `segs_per_sec` segments of 2 MiB, so this is the layout knob that
    /// trades allocation locality against GC flexibility.  It is **not** free: the
    /// reference zone-aligns the whole volume to a zone of `segs_per_sec` segments, so
    /// raising it also moves `segment0_blkaddr` and every metadata address after it.
    /// [`plan`] derives all of that, and its comment states the measurements.
    pub segs_per_sec: u32,
    /// The `FEATURE_*` bits to set in the superblock.  Only the bits in
    /// [`ALLOWED_WRITE_FEATURES`] are accepted; anything else is refused rather than
    /// written, because a volume that claims a feature its writer does not implement
    /// is corrupt from the moment it is created.
    pub features: u32,
    /// Whether to zero every block before laying out the volume.
    ///
    /// This is what makes a formatted image byte-for-byte reproducible, and it is what the tests check, so it
    /// defaults to true.  An installer formatting a real volume must set it to false: zeroing 1.5 GiB through
    /// the storage stack is hours of work (measured on ReactOS under TCG: the setup sat in "Formatting volume
    /// C: ... in F2FS" with nothing on the disk but zeros), and none of it is needed -- the format writes the
    /// superblock, the checkpoint packs, the SIT/NAT/SSA areas and the root inode itself, and the remaining
    /// blocks carry no information until something allocates them.
    pub zero_whole_device: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            label: String::new(),
            uuid: [0u8; 16],
            version: String::from("f2fsnt"),
            reserved_segments: None,
            overprovision_segments: None,
            // One segment per section: what `mkfs.f2fs` writes when `-s` is absent, and
            // therefore the value every volume this project has ever produced carries.
            segs_per_sec: 1,
            features: 0,
            zero_whole_device: true,
        }
    }
}

/// The feature bits [`format`] can actually honour.
///
/// Deliberately near-empty, and for the same reason [`crate::vfs::volume_flags`]
/// withholds capabilities: claiming a feature without implementing it produces a
/// volume that is wrong from birth.  `FEATURE_INODE_CHKSUM`, for instance, requires
/// every inode to carry a valid checksum and this writer computes none;
/// `FEATURE_FLEXIBLE_INLINE_XATTR` changes where inline content starts, which the
/// writer does not account for.
///
/// `extra_attr` is allowed because it only *permits* extra attributes: every inode
/// this writer creates has `i_extra_isize == 0`, which is a consistent state under
/// that feature.
pub const ALLOWED_WRITE_FEATURES: u32 = crate::layout::FEATURE_EXTRA_ATTR;

/// What [`format`] wrote, for reporting and for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatReport {
    /// Validated geometry of the created volume.
    pub geometry: Geometry,
    /// `segment0_blkaddr`, the first block after the reserved 2 MiB.
    pub segment0_blkaddr: u32,
    /// The checkpoint version stamped into both packs.
    pub checkpoint_ver: u64,
    /// Blocks written (excluding the initial zeroing).
    pub blocks_written: u64,
}

/// `SEG_ALIGN`: round a block count up to a whole segment.
const fn seg_align(blocks: u32, log_blocks_per_seg: u32) -> u32 {
    (blocks + (1 << log_blocks_per_seg) - 1) >> log_blocks_per_seg
}

/// Formats `dev` as an empty F2FS volume.
///
/// The volume has a root directory containing only `.` and `..`, exactly as
/// `mkfs.f2fs` leaves one.
///
/// # Errors
/// * [`Error::unsupported`] if the device is too small to hold the metadata
///   areas plus the six current segments.
/// * [`Error::ReadOnly`] if the device cannot be written.
/// * [`Error::Io`] on a device failure.
pub fn format(dev: &dyn BlockDevice, opts: &FormatOptions) -> Result<FormatReport> {
    let unsupported = opts.features & !ALLOWED_WRITE_FEATURES;
    if unsupported != 0 {
        return Err(Error::UnsupportedFeature { feature: unsupported });
    }
    if !dev.is_writable() {
        return Err(Error::ReadOnly);
    }
    let geo = plan(dev.block_count(), opts)?;
    let mut written = 0u64;

    // ---- 1. Zero the whole device, matching `mkfs.f2fs`'s discard of it. ----
    //
    // Skipped for a quick format (see `FormatOptions::zero_whole_device`); the metadata written below is
    // complete either way, so a quick-formatted volume mounts and passes `fsck.f2fs` exactly like a zeroed one
    // once its free space is actually free -- which it is, because nothing has allocated from it yet.
    if opts.zero_whole_device {
        let zero = alloc::vec![0u8; BLK_SIZE];
        for blk in 0..dev.block_count() {
            dev.write_block(blk, &zero).map_err(Error::Io)?;
            written += 1;
        }
    }

    // ---- 2. Superblock, both copies. ----
    let sb = build_superblock(&geo, opts)?;
    {
        let mut sb_bytes = alloc::vec![0u8; F2fsSuperBlock::SIZE];
        sb.write(&mut sb_bytes);
        for copy in 0..2u64 {
            let mut block = alloc::vec![0u8; BLK_SIZE];
            block[SUPER_OFFSET..SUPER_OFFSET + F2fsSuperBlock::SIZE].copy_from_slice(&sb_bytes);
            dev.write_block(copy, &block).map_err(Error::Io)?;
            written += 1;
        }
    }

    // ---- 3. The root inode node and the root directory block. ----
    //
    // `mkfs.f2fs` picks these segments from its own rotation policy; any choice
    // that keeps the six current segments distinct is valid.
    let cur_node_segno = [0u32, 1, 2];
    let cur_data_segno = [3u32, 4, 5];
    let node_blk = geo.main_block(cur_node_segno[0], 0);
    let dentry_blk = geo.main_block(cur_data_segno[0], 0);

    let root_inode = build_root_inode(dentry_blk);
    write_inode_node(dev, node_blk, &root_inode, 3, 3)?;
    written += 1;

    write_root_dentry(dev, dentry_blk)?;
    written += 1;

    // ---- 4. NAT: the reserved nids plus the root inode. ----
    write_nat(dev, &geo, node_blk)?;
    written += 1;

    // ---- 5. The SIT and SSA areas for the six current segments. ----
    //
    // `mkfs.f2fs` leaves both areas zero and carries the state only in the
    // checkpoint cursors; `fsck.f2fs` accepts that *bootstrap* state but reports
    // `SIT valid block bitmap checking [Fail]` and "fixes" it, so this writes the
    // normalised form directly: each current segment's SIT entry carries its
    // `CURSEG_*` type and the blocks below its cursor, and each carries a segment
    // summary whose footer names the segment's kind.
    written += write_sit(dev, &geo, &cur_node_segno, &cur_data_segno)?;
    written += write_ssa(dev, &geo, &cur_node_segno, &cur_data_segno)?;

    // ---- 5. Both checkpoint packs. ----
    let ckpt_ver = 1;
    let pack = build_checkpoint(&geo, opts, ckpt_ver, &cur_node_segno, &cur_data_segno)?;
    for p in [Pack::One, Pack::Two] {
        let base = u64::from(geo.cp_blkaddr)
            + if p == Pack::Two { u64::from(geo.blocks_per_seg) } else { 0 };
        written += write_checkpoint_pack(dev, base, &pack)?;
    }

    Ok(FormatReport {
        geometry: geo,
        segment0_blkaddr: geo.cp_blkaddr,
        checkpoint_ver: ckpt_ver,
        blocks_written: written,
    })
}

/// `mkfs.f2fs`'s overprovision ratio and reserved-segment count for a main area of `main` segments.
///
/// This is `get_best_overprovision()` from `f2fs-tools/include/f2fs_fs.h` -- a search for the ratio that
/// leaves the **most usable space** -- plus the `reserved_segments` formula from
/// `mkfs/f2fs_format.c`.  The two are computed together because in f2fs the reserved count is a
/// consequence of the ratio, and because the checkpoint's `overprov_segment_count` **includes** the
/// reserved segments.  Both callers go through here so the superblock's layout and the checkpoint's
/// accounting cannot disagree.
///
/// The ratio search is a double loop in f2fs-tools, and it is reproduced as one rather than fitted: for
/// small volumes the candidate grid is 10..95 step 5, for large ones 0.01..10 step 0.01, which is why a
/// 45 MiB volume gets a ratio near 50% and a 16 GiB one near 1%.
fn overprovision_policy(main: u32, opts: &FormatOptions) -> (u32, u32) {
    // Ratios in **hundredths**, so the whole search is integer arithmetic: `no_std` here has no `f64`
    // methods (`floor`), and the crate takes no dependencies.  The candidate grid is the same one
    // f2fs-tools uses: 10%..95% in 5% steps below 256 main segments, 0.01%..10% in 0.01% steps above.
    let (start, end, step) = if main < 256 {
        (1_000_u32, 9_500_u32, 500_u32)
    } else {
        (1_u32, 1_000_u32, 1_u32)
    };
    let mut best = (0_u32, i64::MIN);
    let mut ratio = start;
    while ratio <= end {
        // `floor(2 * (100/c + 1) + 6)` with c = ratio/100, exactly.
        let reserved = 20_000 / ratio + 8;
        if main > reserved {
            // Ordering by `space = K*(10000-C)/10000` is ordering by `K*(10000-C)`, so the comparison is
            // exact and no rounding can change which ratio wins.
            let k = i64::from(main - reserved);
            let space = k * (10_000 - i64::from(ratio));
            if space > best.1 {
                best = (ratio, space);
            }
        }
        ratio += step;
    }
    if best.0 == 0 {
        // No candidate leaves usable space: too small for F2FS's own policy.
        return (0, 0);
    }
    let ratio = best.0;
    let reserved = 20_000 / ratio + 8;
    let overprov =
        (main.saturating_sub(reserved) * ratio) / 10_000 + reserved;
    (
        opts.overprovision_segments.unwrap_or(overprov),
        opts.reserved_segments.unwrap_or(reserved),
    )
}

/// Decides the volume geometry without writing anything.
///
/// `opts.segs_per_sec` is `mkfs.f2fs -s N`, and it is not a single field: it selects the
/// *zone* size, so it moves the volume's whole layout (see the comment inside).
///
/// # Errors
/// [`Error::unsupported`] for a device too small to hold the metadata areas and
/// the six current segments, and for a `segs_per_sec` the format cannot represent
/// (zero, larger than the segment count, or so large that the main area would have
/// fewer than [`F2FS_MIN_SEGMENTS`](crate::layout::F2FS_MIN_SEGMENTS) sections).
pub fn plan(total_blocks: u64, opts: &FormatOptions) -> Result<Geometry> {
    const LOG_BLOCKS_PER_SEG: u32 = 9;
    let blocks_per_seg = 1u32 << LOG_BLOCKS_PER_SEG;
    let segs_per_sec = opts.segs_per_sec;

    // **`segs_per_sec` is a zone size, and the reference aligns the volume to it.**  A zone is
    // `segs_per_sec * secs_per_zone` segments; `secs_per_zone` is 1 here, so a zone is
    // `segs_per_sec` segments and the 2 MiB / 512 blocks that precede `segment0` round up to one
    // whole zone: `segment0_blkaddr = 512 * segs_per_sec`.  That is measured, not inferred --
    // `dump.f2fs -d 1` on 256 MiB `mkfs.f2fs -s N` images reports 512, 1024, 1536, 2048, 2560,
    // 4096 for N = 1, 2, 3, 4, 5, 8, and `cp`/`sit`/`nat`/`ssa`/`main_blkaddr` all shift with it.
    if segs_per_sec == 0 {
        // Rejected by the kernel (`sanity_check_raw_super`: "Invalid segment/section count") and by
        // fsck.f2fs (`sanity_check_raw_super` in `mount.c`, `!segs_per_sec`).  `mkfs.f2fs -s 0`
        // does not even report it: it dies of SIGFPE, which is why this refusal carries the reason.
        return Err(Error::unsupported(
            "segs_per_sec must be at least 1: the kernel and fsck.f2fs both reject zero here, \
             and mkfs.f2fs itself divides by it",
        ));
    }
    let segment0_u64 = u64::from(blocks_per_seg) * u64::from(segs_per_sec);
    if segment0_u64 > u64::from(u32::MAX) {
        return Err(Error::unsupported(
            "segs_per_sec is too large: the zone-aligned start alone would not fit a 32-bit block address",
        ));
    }
    if total_blocks <= segment0_u64 {
        return Err(Error::unsupported(
            "device is too small for this segments-per-section: the zone-aligned start alone needs \
             segs_per_sec segments",
        ));
    }
    let segment0_blkaddr = segment0_u64 as u32;
    // **A whole number of zones, which is what the reference leaves.**  `mkfs.f2fs` truncates the
    // segment count to `dev_segs / segs_per_zone * segs_per_zone`, and fsck.f2fs re-checks that
    // ("Segment count mismatch with total segments from devices").  With `segs_per_sec == 1` this
    // is the old `(total - 512) >> 9` exactly.
    let segment_count_u64 = ((total_blocks - segment0_u64) >> LOG_BLOCKS_PER_SEG)
        / u64::from(segs_per_sec)
        * u64::from(segs_per_sec);
    // **`f2fs-tools`' own ceiling, and its own reason**: F2FS stores a block address in four bytes,
    // "as a result, supported size of disk is 16 TB and it equals to 16 * 1024 * 1024 / 2 segments"
    // (`include/f2fs_fs.h`).  So the bound belongs on the segment count, in 64-bit arithmetic -- a
    // blocks-to-`u32` conversion here would refuse a fraction of a segment earlier and, worse, made the
    // areas-fit check below overflow silently on a huge device.
    if segment_count_u64 > u64::from(crate::layout::F2FS_MAX_SEGMENT) {
        return Err(Error::unsupported(
            "device is too large: F2FS block addresses are 32-bit, so a volume cannot exceed 16 TiB",
        ));
    }
    let segment_count = segment_count_u64 as u32;
    if segs_per_sec > segment_count {
        // The kernel's bound verbatim: `segs_per_sec > segment_count` is "Invalid segment/section
        // count".  (At this point `segments_per_section * 512 <= total_blocks`, so this fires for a
        // device with fewer than `segs_per_sec` segments in it.)
        return Err(Error::unsupported(
            "segs_per_sec is larger than the volume's segment count, which the kernel rejects",
        ));
    }

    // **`mkfs.f2fs`'s layout, sized from capacity rather than fixed.**  f2fs-tools'
    // `f2fs_prepare_super_block` derives the SIT, NAT and SSA areas from the volume, and the fixed
    // "2 NAT, 1 SSA segments" this used to write stops describing a large volume: `f2fs-tools` then
    // rejects the checkpoint's version bitmaps as the wrong layout.  `ALIGN` in f2fs-tools *divides*
    // (it is `ceil`), which is why SIT stays at two segments for every realistic volume.
    let segment_count_ckpt = 2u32;
    let blocks_for_sit = segment_count.div_ceil(SIT_ENTRY_PER_BLOCK as u32);
    let segment_count_sit = blocks_for_sit.div_ceil(blocks_per_seg) * 2;

    // `mkfs.f2fs` refuses here (`device size is not sufficient`) rather than subtracting; the same
    // guard is needed because a small device with a large `segs_per_sec` reaches segment counts
    // below the fixed metadata areas, and the subtraction below would underflow.
    if segment_count <= segment_count_ckpt + segment_count_sit {
        return Err(Error::unsupported(
            "device is too small for an F2FS volume: the checkpoint and SIT areas alone need more \
             segments than the device has",
        ));
    }
    let valid_after_sit =
        (segment_count - (segment_count_ckpt + segment_count_sit)) * blocks_per_seg;
    let blocks_for_nat = valid_after_sit.div_ceil(NAT_ENTRY_PER_BLOCK as u32);
    let mut nat_segments = blocks_for_nat.div_ceil(blocks_per_seg).max(1);
    // The version bitmaps share the checkpoint page with the checkpoint structure itself, so the NAT
    // area's upper bound is a *space* bound: `f2fs-tools` clamps it to what the bitmaps can describe.
    let sit_bitmap_bytesize = ((segment_count_sit / 2) << LOG_BLOCKS_PER_SEG) / 8;
    let budget = CP_CHKSUM_OFFSET as u32 + 1 - crate::layout::F2fsCheckpoint::SIZE as u32;
    let max_nat_bitmap = if sit_bitmap_bytesize > budget - 64 {
        budget
    } else {
        budget - sit_bitmap_bytesize
    };
    let max_nat_segments = (max_nat_bitmap * 8) >> LOG_BLOCKS_PER_SEG;
    nat_segments = nat_segments.min(max_nat_segments).max(1);
    let segment_count_nat = nat_segments * 2;

    // `mkfs.f2fs`'s second sufficiency guard, before the NAT area is taken off the same way.
    if segment_count <= segment_count_ckpt + segment_count_sit + segment_count_nat {
        return Err(Error::unsupported(
            "device is too small for an F2FS volume: the checkpoint, SIT and NAT areas alone need \
             more segments than the device has",
        ));
    }
    let valid_after_nat = (segment_count
        - (segment_count_ckpt + segment_count_sit + segment_count_nat))
        * blocks_per_seg;
    let blocks_for_ssa = valid_after_nat / blocks_per_seg + 1;
    let mut segment_count_ssa = blocks_for_ssa.div_ceil(blocks_per_seg);

    // **The metadata areas must be a whole number of zones**, because a zone is the unit the
    // allocator and GC move in.  `mkfs.f2fs` pads the SSA area until
    // `(ckpt + sit + nat + ssa) % segs_per_zone == 0`; measured, 256 MiB `-s 2/3/4/5/8` gives
    // `segment_count_ssa` = 2/3/2/4/2, and every one of those makes the sum a multiple of N.
    let mut metadata =
        segment_count_ckpt + segment_count_sit + segment_count_nat + segment_count_ssa;
    let pad = metadata % segs_per_sec;
    if pad != 0 {
        let add = segs_per_sec - pad;
        segment_count_ssa += add;
        metadata += add;
    }
    // `total_zones` counts zones; a section is `segs_per_sec` segments.  `mkfs.f2fs` takes the
    // metadata zone count off the zone count and multiplies what is left back by `segs_per_sec`
    // (`section_count` = remaining zones, `segment_count_main` = `section_count * segs_per_sec`).
    let total_meta_zones = metadata.div_ceil(segs_per_sec);
    let total_zones = segment_count / segs_per_sec;
    if total_zones <= total_meta_zones {
        return Err(Error::unsupported(
            "device is too small for an F2FS volume: the metadata areas alone fill it",
        ));
    }
    let sections = total_zones - total_meta_zones;
    let segment_count_main = sections * segs_per_sec;

    // **The section count has its own floor.**  The kernel's `sanity_check_raw_super`
    // (`fs/f2fs/super.c`) and fsck.f2fs's `sanity_check_raw_super` (`mount.c`) both reject
    // `total_sections < F2FS_MIN_SEGMENTS` with "Invalid segment/section count", and that is the
    // bound that makes the reference refuse a large `-s`: measured, `mkfs.f2fs -s 8` formats a
    // 256 MiB image (14 sections) while `-s 12` does not (8 sections).  Refusing here is refusing
    // exactly what the kernel would refuse to mount.
    if sections < crate::layout::F2FS_MIN_SEGMENTS {
        return Err(Error::unsupported(
            "device is too small for this segments-per-section: the main area needs at least 9 \
             sections, which is the kernel's own bound",
        ));
    }

    // Overprovision and the reserved segments, by `mkfs.f2fs`'s own policy.
    let (overprov, reserved) = overprovision_policy(segment_count_main, opts);
    // `mkfs.f2fs`'s sufficiency checks, plus one the tools impose but do not document: **the user area
    // must be big enough to write into.**  Measured on this machine, by formatting and then running
    // `fsck.f2fs` and `sload.f2fs` on the result:
    //
    //   48 MiB  user 3 segments -> sload: "reserve_new_block: Can't find free block"
    //   62 MiB  user 7 segments -> sload: shuffles curseg[3] 0 -> 5 and then fails an assertion in
    //                                    `move_one_curseg_info` -- it needs room to relocate a log
    //   64 MiB  user 8 segments -> fsck clean, sload ok
    //
    // So the floor is eight user segments, and this refuses to format a volume the reference tools would
    // refuse to use.  A test pins both sides of it, so the constant cannot drift from the measurement.
    const MIN_USER_SEGMENTS: u32 = 8;
    if overprov == 0
        || reserved == 0
        || overprov >= segment_count_main
        || segment_count_main < 2 + reserved
        || segment_count_main - overprov < MIN_USER_SEGMENTS
        || segment_count < crate::layout::F2FS_MIN_SEGMENTS
    {
        return Err(Error::unsupported(if segs_per_sec > 1 {
            "device is too small for this segments-per-section: not enough main segments for \
             overprovision and six current segments"
        } else {
            "device is too small: not enough main segments for overprovision and six current segments"
        }));
    }

    let cp_blkaddr = segment0_blkaddr;
    let sit_blkaddr = cp_blkaddr + (segment_count_ckpt << LOG_BLOCKS_PER_SEG);
    let nat_blkaddr = sit_blkaddr + (segment_count_sit << LOG_BLOCKS_PER_SEG);
    let ssa_blkaddr = nat_blkaddr + (segment_count_nat << LOG_BLOCKS_PER_SEG);
    let main_blkaddr = ssa_blkaddr + (segment_count_ssa << LOG_BLOCKS_PER_SEG);
    // 64-bit, because at the 16 TiB ceiling the sum is within four blocks of `u32::MAX`.
    let consumed = u64::from(main_blkaddr) + u64::from(segment_count_main << LOG_BLOCKS_PER_SEG);
    if consumed > total_blocks {
        return Err(Error::unsupported("computed areas exceed the device"));
    }

    let sit_blocks = (segment_count_sit / 2) << LOG_BLOCKS_PER_SEG;
    let nat_blocks = (segment_count_nat / 2) << LOG_BLOCKS_PER_SEG;
    let sit_block_count = segment_count_main.div_ceil(SIT_ENTRY_PER_BLOCK as u32);
    if sit_block_count > sit_blocks {
        return Err(Error::Corrupt(FsError::InconsistentSit));
    }
    let max_nid = nat_blocks * NAT_ENTRY_PER_BLOCK as u32;

    Ok(Geometry {
        blocks_per_seg,
        segs_per_sec,
        secs_per_zone: 1,
        sections,
        segment_count,
        segment_count_ckpt,
        segment_count_sit,
        segment_count_nat,
        segment_count_ssa,
        segment_count_main,
        segment0_blkaddr,
        cp_blkaddr,
        sit_blkaddr,
        nat_blkaddr,
        ssa_blkaddr,
        main_blkaddr,
        root_ino: 3,
        node_ino: 1,
        meta_ino: 2,
        sit_blocks,
        nat_blocks,
        sit_block_count,
        max_nid,
        // `block_count` is the raw superblock field: total 4 KiB blocks, as
        // `mkfs.f2fs` writes it (`total_sectors >> log_sectors_per_block`).
        // The kernel's `segment_count > block_count >> 9` bound is then a
        // blocks-to-segments conversion, not a sector conversion.
        block_count: total_blocks,
        cp_payload: 0,
        feature: opts.features,
        segment_count_fixed: false,
    })
}

/// Builds the superblock for `geo`.
///
/// # Errors
/// [`Error::Corrupted`] if `geo` is internally inconsistent.
fn build_superblock(geo: &Geometry, opts: &FormatOptions) -> Result<F2fsSuperBlock> {
    let mut sb = F2fsSuperBlock::read(&[0u8; F2fsSuperBlock::SIZE]);
    sb.magic = SUPER_MAGIC;
    // The format version, not a compatibility gate: the kernel never reads it.
    sb.major_ver = 1;
    sb.minor_ver = 16;
    sb.log_sectorsize = 9;
    sb.log_sectors_per_block = BLK_BITS - 9;
    sb.log_blocksize = BLK_BITS;
    sb.log_blocks_per_seg = geo.blocks_per_seg.trailing_zeros();
    sb.segs_per_sec = geo.segs_per_sec;
    sb.secs_per_zone = geo.secs_per_zone;
    // No superblock CRC: `FEATURE_SB_CHKSUM` is not set, so the kernel does not
    // check it and `checksum_offset` stays zero.
    sb.checksum_offset = 0;
    sb.block_count = geo.block_count;
    sb.section_count = geo.sections;
    sb.segment_count = geo.segment_count;
    sb.segment_count_ckpt = geo.segment_count_ckpt;
    sb.segment_count_sit = geo.segment_count_sit;
    sb.segment_count_nat = geo.segment_count_nat;
    sb.segment_count_ssa = geo.segment_count_ssa;
    sb.segment_count_main = geo.segment_count_main;
    sb.segment0_blkaddr = geo.segment0_blkaddr;
    sb.cp_blkaddr = geo.cp_blkaddr;
    sb.sit_blkaddr = geo.sit_blkaddr;
    sb.nat_blkaddr = geo.nat_blkaddr;
    sb.ssa_blkaddr = geo.ssa_blkaddr;
    sb.main_blkaddr = geo.main_blkaddr;
    sb.root_ino = geo.root_ino;
    sb.node_ino = geo.node_ino;
    sb.meta_ino = geo.meta_ino;
    sb.uuid = opts.uuid;
    for (i, unit) in opts.label.encode_utf16().take(MAX_VOLUME_NAME).enumerate() {
        sb.volume_name[i] = unit;
    }
    sb.extension_count = 0;
    sb.hot_ext_count = 0;
    sb.cp_payload = geo.cp_payload;
    sb.feature = geo.feature;
    set_version_string(&mut sb.version, &opts.version);
    set_version_string(&mut sb.init_version, &opts.version);
    if geo.feature & FEATURE_SB_CHKSUM != 0 {
        return Err(Error::unsupported("superblock CRC formatting is not implemented"));
    }
    Ok(sb)
}

/// Writes a version string into a 256-byte field, leaving the trailing four
/// bytes (the timestamp slot) zero.
fn set_version_string(field: &mut [u8; VERSION_LEN], text: &str) {
    let bytes = text.as_bytes();
    let n = bytes.len().min(VERSION_NAME_LEN - 1);
    field[..n].copy_from_slice(&bytes[..n]);
}

/// The root directory inode: mode 0755, one dentry block, no inline data.
fn build_root_inode(dentry_blk: u32) -> F2fsInode {
    let mut i = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
    i.i_mode = 0o040755;
    i.i_advise = 0;
    i.i_inline = 0;
    i.i_uid = 0;
    i.i_gid = 0;
    // `.` and `..` only, so two links and no subdirectories.
    i.i_links = 2;
    i.i_size = BLK_SIZE as u64;
    // `mkfs.f2fs` stores 2 here for a one-block directory: the inode's own node
    // block plus its single data block.
    i.i_blocks = 2;
    i.i_current_depth = 1;
    i.i_xattr_nid = 0;
    i.i_flags = 0;
    i.i_pino = 0;
    i.i_namelen = 0;
    i.i_dir_level = 0;
    i.i_addr[0] = dentry_blk;
    i
}

/// Writes an inode node block, with a footer naming `nid` and `ino`.
fn write_inode_node(
    dev: &dyn BlockDevice,
    blk: u32,
    inode: &F2fsInode,
    nid: u32,
    ino: u32,
) -> Result<()> {
    let mut bytes = alloc::vec![0u8; BLK_SIZE];
    inode.write(&mut bytes[..NODE_BODY_SIZE]);
    let footer = NodeFooter {
        nid,
        ino,
        flag: 0,
        // Not the checkpoint version: `mkfs.f2fs` stamps 1 here, and the value is
        // only meaningful to roll-forward recovery.
        cp_ver: 1,
        next_blkaddr: blk + 1,
    };
    footer.write(&mut bytes[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
    dev.write_block(u64::from(blk), &bytes).map_err(Error::Io)
}

/// Writes a root directory block holding exactly `.` and `..`.
fn write_root_dentry(dev: &dyn BlockDevice, blk: u32) -> Result<()> {
    let mut b = alloc::vec![0u8; BLK_SIZE];
    let entries: [(&[u8], u32); 2] = [(b".", 3), (b"..", 3)];
    for (slot, (name, ino)) in entries.iter().enumerate() {
        let de = F2fsDirEntry {
            // `.` and `..` hash to zero by definition.
            hash_code: F2FS_DOT_HASH,
            ino: *ino,
            name_len: name.len() as u16,
            file_type: 2, // F2FS_FT_DIR
        };
        de.write(&mut b[DENTRY_OFF + slot * F2fsDirEntry::SIZE..]);
        let noff = FILENAME_OFF + slot * F2FS_SLOT_LEN;
        b[noff..noff + name.len()].copy_from_slice(name);
        // The dentry bitmap is LSB-first (test_bit_le) -- see crate::bit.
        crate::bit::set_bit_le(slot, &mut b[..]);
    }
    dev.write_block(u64::from(blk), &b).map_err(Error::Io)
}

/// Writes the NAT entries for the reserved node ids and the root inode.
fn write_nat(dev: &dyn BlockDevice, geo: &Geometry, root_blk: u32) -> Result<()> {
    let mut block = alloc::vec![0u8; BLK_SIZE];
    let entry = |id: u32, blk: u32| F2fsNatEntry { version: 0, ino: id, block_addr: blk };
    // `mkfs.f2fs` gives the virtual node and meta inodes the sentinel address 1:
    // they have no node block of their own.
    let all = [
        (1u32, entry(1, 1)),
        (2u32, entry(2, 1)),
        (3u32, entry(3, root_blk)),
    ];
    for (nid, e) in all {
        let off = nid as usize * F2fsNatEntry::SIZE;
        e.write(&mut block[off..]);
    }
    // Every version-bitmap bit is zero, so NAT block 0 lives in its first copy:
    // `current_nat_addr(0) == nat_blkaddr`.  Only three entries are needed, all
    // inside block 0.
    dev.write_block(u64::from(geo.nat_blkaddr), &block).map_err(Error::Io)
}

/// Builds the checkpoint block for both packs.
fn build_checkpoint(
    geo: &Geometry,
    opts: &FormatOptions,
    ver: u64,
    node_segno: &[u32; 3],
    data_segno: &[u32; 3],
) -> Result<F2fsCheckpoint> {
    let mut ck = F2fsCheckpoint::read(&[0u8; F2fsCheckpoint::SIZE]);
    ck.checkpoint_ver = ver;
    // The same policy `plan()` used: one source of truth for both files' accounting.
    let (overprov, reserved) = overprovision_policy(geo.segment_count_main, opts);
    // `mkfs.f2fs` sizes `user_block_count` to the main area minus overprovision.
    ck.user_block_count = u64::from(geo.segment_count_main - overprov) << geo.blocks_per_seg.trailing_zeros();
    // Two live blocks: the root inode node and the root directory block.
    ck.valid_block_count = 2;
    ck.rsvd_segment_count = reserved;
    ck.overprov_segment_count = overprov;
    // The six current segments are not free.
    ck.free_segment_count = geo.segment_count_main - NR_CURSEG_PERSIST_TYPE as u32;
    ck.cur_node_segno[..3].copy_from_slice(node_segno);
    ck.cur_data_segno[..3].copy_from_slice(data_segno);
    ck.cur_node_blkoff[0] = 1;
    ck.cur_data_blkoff[0] = 1;
    ck.ckpt_flags =
        CP_UMOUNT_FLAG | CP_TRIMMED_FLAG | CP_COMPACT_SUM_FLAG;
    // 2 checkpoint blocks + 1 compacted data summary + 3 node summaries.
    ck.cp_pack_total_block_count = 2 + 1 + NR_CURSEG_NODE_TYPE as u32;
    ck.cp_pack_start_sum = 1;
    ck.valid_node_count = 1;
    ck.valid_inode_count = 1;
    ck.next_free_nid = 4;
    // Derived, exactly as `f2fs-tools` does: a fixed 64 is only right while SIT and NAT are two
    // segments each, and the version bitmaps are what `f2fs-tools` compares to decide "wrong layout".
    ck.sit_ver_bitmap_bytesize =
        ((geo.segment_count_sit / 2) << geo.blocks_per_seg.trailing_zeros()) / 8;
    ck.nat_ver_bitmap_bytesize =
        ((geo.segment_count_nat / 2) << geo.blocks_per_seg.trailing_zeros()) / 8;
    ck.checksum_offset = CP_CHKSUM_OFFSET as u32;
    if u64::from(geo.segment_count_main - overprov) << geo.blocks_per_seg.trailing_zeros()
        >= u64::from(geo.segment_count_main) << geo.blocks_per_seg.trailing_zeros()
    {
        return Err(Error::unsupported("user_block_count must be under the main area"));
    }
    Ok(ck)
}

/// Writes the SIT entries for the six current segments.
///
/// A SIT entry's `vblocks` packs `(CURSEG_type << 10) | valid_block_count`, and
/// the count must equal the popcount of `valid_map` (a `fsck.f2fs` assertion).
/// The bitmap is **MSB-first** — see [`crate::bit`].
fn write_sit(
    dev: &dyn BlockDevice,
    geo: &Geometry,
    node_segno: &[u32; 3],
    data_segno: &[u32; 3],
) -> Result<u64> {
    let mut block = alloc::vec![0u8; BLK_SIZE];
    let mut put = |segno: u32, kind: u16, count: u16| {
        if segno >= geo.sit_block_count * SIT_ENTRY_PER_BLOCK as u32 {
            return;
        }
        let off = (segno % SIT_ENTRY_PER_BLOCK as u32) as usize * F2fsSitEntry::SIZE;
        let mut valid_map = [0u8; SIT_VBLOCK_MAP_SIZE];
        for b in 0..count as usize {
            crate::bit::set_bit_msb(b, &mut valid_map);
        }
        let entry = F2fsSitEntry {
            vblocks: (kind << SIT_VBLOCKS_SHIFT) | count,
            valid_map,
            mtime: 0,
        };
        entry.write(&mut block[off..]);
    };
    for i in 0..3usize {
        // CURSEG_HOT_NODE + i are 3, 4, 5; CURSEG_HOT_DATA + i are 0, 1, 2.
        let count = u16::from(i == 0);
        put(node_segno[i], NR_CURSEG_DATA_TYPE as u16 + i as u16, count);
        put(data_segno[i], i as u16, count);
    }
    // Every version-bitmap bit is zero, so the first SIT copy is live.
    dev.write_block(u64::from(geo.sit_blkaddr), &block).map_err(Error::Io)?;
    Ok(1)
}

/// Writes one segment summary per current segment.
///
/// The footer's `entry_type` names the segment's kind, which is what couples the
/// SSA area to the SIT type class.
fn write_ssa(
    dev: &dyn BlockDevice,
    geo: &Geometry,
    node_segno: &[u32; 3],
    data_segno: &[u32; 3],
) -> Result<u64> {
    let mut written = 0u64;
    for i in 0..3usize {
        let count = usize::from(i == 0);
        for (segno, kind) in [
            (node_segno[i], SUM_TYPE_NODE),
            (data_segno[i], SUM_TYPE_DATA),
        ] {
            let mut b = alloc::vec![0u8; BLK_SIZE];
            if count > 0 {
                // The root inode node's summary names its own nid; the root
                // directory block's summary names the node holding its pointer
                // (the inode itself, at offset 0).
                F2fsSummary { nid: 3, version: 0, ofs_in_node: 0 }
                    .write(&mut b[..F2fsSummary::SIZE]);
            }
            SummaryFooter { entry_type: kind, check_sum: 0 }
                .write(&mut b[SUM_FOOTER_OFF..]);
            let addr = crate::ssa::summary_addr(geo, segno)
                .ok_or(Error::Corrupt(FsError::InconsistentSummary))?;
            dev.write_block(u64::from(addr), &b).map_err(Error::Io)?;
            written += 1;
        }
    }
    Ok(written)
}

/// Writes one checkpoint pack, deriving the summary blocks from the bootstrap
/// state, and returns how many blocks it wrote.
fn write_checkpoint_pack(dev: &dyn BlockDevice, base: u64, ck: &F2fsCheckpoint) -> Result<u64> {
    // The bootstrap state has one live data block and one live node block, both
    // belonging to the root inode.
    // The journals are empty on a freshly formatted volume (nothing has been
    // allocated through a journal yet), so only the entries are real.
    let hot_entries = [F2fsSummary { nid: 3, version: 0, ofs_in_node: 0 }];
    // Both journals are zero *of the right length*: the block always reserves
    // `2 * SUM_JOURNAL_SIZE` bytes for them, so a short slice would put the
    // entries where the reader looks for the journals.
    let nat_journal = [0u8; SUM_JOURNAL_SIZE];
    let sit_journal = [0u8; SUM_JOURNAL_SIZE];
    let data_sums = compact_data_summary(
        [&nat_journal[..], &sit_journal[..]],
        &[&hot_entries],
    )?;

    let mut node_sums = Vec::new();
    for i in 0..NR_CURSEG_NODE_TYPE {
        let mut b = alloc::vec![0u8; BLK_SIZE];
        if i == 0 {
            F2fsSummary { nid: 3, version: 0, ofs_in_node: 0 }.write(&mut b[..F2fsSummary::SIZE]);
        }
        SummaryFooter { entry_type: SUM_TYPE_NODE, check_sum: 0 }.write(&mut b[SUM_FOOTER_OFF..]);
        node_sums.push(b);
    }
    // The pack this writes is `[cp][data summaries][node summaries][cp]`, so the count the
    // checkpoint states must match the number of data summary blocks actually emitted: the
    // reference locates the node summaries from it (`cp + cp_pack_total_block_count - 4 + i`),
    // and a mismatch would put the tail checkpoint on top of a node summary.  The bootstrap
    // state always yields exactly one data summary block -- one entry -- so this also pins the
    // value `build_checkpoint` derived.
    if ck.cp_pack_total_block_count
        != 2 + data_sums.len() as u32 + NR_CURSEG_NODE_TYPE as u32
    {
        return Err(Error::bad_checkpoint(
            "cp_pack_total_block_count does not describe the pack being written",
        ));
    }
    write_pack(dev, base, ck, &[], &[], &data_sums, &node_sums)
}

/// Builds the compacted data summary **blocks** of a pack.
///
/// With `CP_COMPACT_SUM_FLAG` the pack's data summary is **not** a copy of a segment
/// summary.  `write_compacted_summaries` (`fs/f2fs/segment.c:3821-3887`) lays the
/// `HOT_DATA` cursor's **NAT journal** first, then the `COLD_DATA` cursor's **SIT
/// journal**, and only then packs the *entries* of the three data cursors in order.
/// The reader mirrors that (`read_compacted_summaries`, `fs/f2fs/segment.c:3639-3705`,
/// reads the journals from the first `2 * SUM_JOURNAL_SIZE` bytes of the first block).
///
/// Writing an entry-array copy instead places entries precisely where the reader
/// looks for the NAT journal, so the reader interprets summary bytes as
/// `{nid, nat_entry}` pairs and derives an impossible node address from them.
///
/// # The stream spans more than one block
///
/// A summary block is `BLK_SIZE` bytes with a 5-byte footer at
/// [`SUM_FOOTER_OFF`], so **entries cannot occupy the footer** and the flat stream
/// continues in the *next* summary block of the same pack, restarting at offset 0.
/// The journals appear exactly once, in the first block: the reference's writer only
/// copies them before the entry loop and its reader only reads them from
/// `start_sum_block`, while both reset `offset = 0` (writer:
/// `written_size = 0`, reader: `offset = 0`) when they move on.
///
/// The capacities follow from the arithmetic, not from a constant:
///
/// * first block: `SUM_FOOTER_OFF - 2 * SUM_JOURNAL_SIZE` = 3077 bytes = **439** entries;
/// * every later block: `SUM_FOOTER_OFF` = 4091 bytes = **584** entries.
///
/// A full data segment holds 512 blocks (`blocks_per_seg`), and the three cursors are
/// packed flat, so up to 1536 entries have to fit: three blocks.  Emitting one block
/// regardless is what made a `mkfs.f2fs` + `sload.f2fs` volume -- whose cursors the
/// reference lets fill -- impossible for this writer to checkpoint, and the NT
/// driver's mount fell back to read-only because of it.
///
/// A pack whose entries fit one block is byte-for-byte what it was before this
/// function could spill: same journals, same entries, same footer, same zero tail.
///
/// # Errors
/// [`Error::Unsupported`] if either journal is not exactly `SUM_JOURNAL_SIZE` bytes.
/// Any number of entries is accepted; they are laid out until they run out.
pub(crate) fn compact_data_summary(
    journals: [&[u8]; 2],
    cursor_entries: &[&[F2fsSummary]],
) -> Result<Vec<Vec<u8>>> {
    for journal in journals {
        if journal.len() != SUM_JOURNAL_SIZE {
            return Err(Error::unsupported("summary journal must be SUM_JOURNAL_SIZE"));
        }
    }
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut block = alloc::vec![0u8; BLK_SIZE];
    let mut off = 0usize;
    // The journals are written once, into the first block only.
    for journal in journals {
        block[off..off + journal.len()].copy_from_slice(journal);
        off += journal.len();
    }
    for entries in cursor_entries {
        for e in *entries {
            if off + F2fsSummary::SIZE > SUM_FOOTER_OFF {
                // This block is full: seal it and continue the stream in the next one, at
                // offset zero.  Not writing the footer here would leave the block claiming a
                // different `entry_type`, which is what `get_sum_block` dispatches on.
                SummaryFooter { entry_type: SUM_TYPE_DATA, check_sum: 0 }
                    .write(&mut block[SUM_FOOTER_OFF..]);
                blocks.push(block);
                block = alloc::vec![0u8; BLK_SIZE];
                off = 0;
            }
            e.write(&mut block[off..]);
            off += F2fsSummary::SIZE;
        }
    }
    SummaryFooter { entry_type: SUM_TYPE_DATA, check_sum: 0 }.write(&mut block[SUM_FOOTER_OFF..]);
    blocks.push(block);
    Ok(blocks)
}

/// Writes one pack from caller-supplied summary blocks.
///
/// The pack layout is stated once, here, because getting it wrong is silent:
/// `cp_pack_total_block_count` is checked against the tail block's version, but
/// the *order* of the summaries is not recorded anywhere.
pub(crate) fn write_pack(
    dev: &dyn BlockDevice,
    base: u64,
    ck: &F2fsCheckpoint,
    version_bitmap: &[u8],
    orphan_blocks: &[Vec<u8>],
    data_summaries: &[Vec<u8>],
    node_summaries: &[Vec<u8>],
) -> Result<u64> {
    let mut written = 0u64;

    // Block 0 of the pack: the checkpoint, CRC applied last.
    let mut cp_block = alloc::vec![0u8; BLK_SIZE];
    ck.write(&mut cp_block);
    // The version bitmap rides in the checkpoint block's tail, and the CRC covers
    // it, so it must be copied in before the checksum is computed.  An empty slice
    // means an all-zero bitmap, which is the bootstrap state `format` writes.
    if version_bitmap.len() > BLK_SIZE - F2fsCheckpoint::SIZE {
        return Err(Error::unsupported("version bitmap does not fit in the checkpoint block"));
    }
    cp_block[F2fsCheckpoint::SIZE..F2fsCheckpoint::SIZE + version_bitmap.len()]
        .copy_from_slice(version_bitmap);
    let crc = F2fsCheckpoint::checksum(&cp_block)?;
    let ofs = ck.checksum_offset as usize;
    cp_block[ofs..ofs + 4].copy_from_slice(&crc.to_le_bytes());

    dev.write_block(base, &cp_block).map_err(Error::Io)?;
    written += 1;
    // **The orphan area sits immediately before the summaries.**  Deriving its start from
    // `cp_pack_start_sum` rather than assuming `base + 1` keeps it right for a pack with a
    // checkpoint payload: the caller counts the payload and the orphan blocks into that field,
    // and this loop must not disagree with the field a reader locates the summaries by.
    let orphan_start = u64::from(ck.cp_pack_start_sum) - orphan_blocks.len() as u64;
    for (i, b) in orphan_blocks.iter().enumerate() {
        dev.write_block(base + orphan_start + i as u64, b).map_err(Error::Io)?;
        written += 1;
    }
    // `cp_pack_start_sum` is the first summary block, and the data summaries come
    // before the node summaries.
    for (i, b) in data_summaries.iter().enumerate() {
        dev.write_block(base + u64::from(ck.cp_pack_start_sum) + i as u64, b)
            .map_err(Error::Io)?;
        written += 1;
    }
    for (i, b) in node_summaries.iter().enumerate() {
        dev.write_block(base + u64::from(ck.cp_pack_start_sum) + data_summaries.len() as u64 + i as u64, b)
            .map_err(Error::Io)?;
        written += 1;
    }
    dev.write_block(base + u64::from(ck.cp_pack_total_block_count) - 1, &cp_block)
        .map_err(Error::Io)?;
    written += 1;
    Ok(written)
}

/// `SEG_ALIGN` helper kept for future multi-segment metadata sizing.
#[allow(dead_code)]
const fn segs_for_blocks(blocks: u32, log_blocks_per_seg: u32) -> u32 {
    seg_align(blocks, log_blocks_per_seg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockdev::VecDevice;
    // `no_std` crate: the alloc traits a normal `std` prelude would bring are not in scope here.
    use alloc::borrow::ToOwned;
    use alloc::string::ToString;

    #[test]
    fn plan_matches_the_reference_layout_for_64_mib() {
        // mkfs.f2fs on a 64 MiB image produces exactly these values.
        let geo = plan(16384, &FormatOptions::default()).unwrap();
        assert_eq!(geo.segment0_blkaddr, 512);
        assert_eq!(geo.cp_blkaddr, 512);
        assert_eq!(geo.sit_blkaddr, 1536);
        assert_eq!(geo.nat_blkaddr, 2560);
        assert_eq!(geo.ssa_blkaddr, 3584);
        assert_eq!(geo.main_blkaddr, 4096);
        assert_eq!(geo.segment_count, 31);
        assert_eq!(geo.segment_count_main, 24);
        assert_eq!(geo.sections, 24);
        assert_eq!(geo.block_count, 16384, "4 KiB blocks, not sectors");
        assert_eq!(geo.sit_blocks, 512);
        assert_eq!(geo.nat_blocks, 512);
        assert_eq!(geo.sit_block_count, 1);
        assert_eq!(geo.max_nid, 512 * 455);
        // Areas must abut, which `superblock::validate` also enforces.
        assert_eq!(geo.cp_blkaddr + 2 * 512, geo.sit_blkaddr);
        assert_eq!(geo.sit_blkaddr + 2 * 512, geo.nat_blkaddr);
        assert_eq!(geo.nat_blkaddr + 2 * 512, geo.ssa_blkaddr);
        assert_eq!(geo.ssa_blkaddr + 512, geo.main_blkaddr);
    }

    /// **`segs_per_sec` is a zone size, and a zone moves the whole layout.**
    ///
    /// Every row below was measured from the reference tools on this machine: `mkfs.f2fs -f -s N`
    /// on an image of that size, read back with `dump.f2fs -d 1` (f2fs-tools 1.16.0).  The test is a
    /// transcription of those dumps, so it fails if this derivation drifts even where the external
    /// oracle cannot run -- and it shows what `-s` really does: it zone-aligns `segment0_blkaddr`
    /// (so every metadata address after it moves), truncates `segment_count` to whole zones, and
    /// pads the SSA area until the metadata is a whole number of zones.
    #[test]
    fn segments_per_section_moves_the_layout_the_way_mkfs_f2fs_does() {
        /// One row of measured `dump.f2fs -d 1` output: the size and option given to
        /// `mkfs.f2fs -s N`, and the layout it produced.
        struct Measured {
            blocks: u64,
            sps: u32,
            segment0: u32,
            sit: u32,
            nat: u32,
            ssa: u32,
            main: u32,
            segment_count: u32,
            ssa_segs: u32,
            main_segs: u32,
            sections: u32,
        }
        let measured = [
            Measured { blocks: 32_768, sps: 2, segment0: 1_024, sit: 2_048, nat: 3_072, ssa: 4_096, main: 5_120, segment_count: 62, ssa_segs: 2, main_segs: 54, sections: 27 },
            Measured { blocks: 32_768, sps: 4, segment0: 2_048, sit: 3_072, nat: 4_096, ssa: 5_120, main: 6_144, segment_count: 60, ssa_segs: 2, main_segs: 52, sections: 13 },
            Measured { blocks: 65_536, sps: 2, segment0: 1_024, sit: 2_048, nat: 3_072, ssa: 4_096, main: 5_120, segment_count: 126, ssa_segs: 2, main_segs: 118, sections: 59 },
            Measured { blocks: 65_536, sps: 3, segment0: 1_536, sit: 2_560, nat: 3_584, ssa: 4_608, main: 6_144, segment_count: 123, ssa_segs: 3, main_segs: 114, sections: 38 },
            Measured { blocks: 65_536, sps: 4, segment0: 2_048, sit: 3_072, nat: 4_096, ssa: 5_120, main: 6_144, segment_count: 124, ssa_segs: 2, main_segs: 116, sections: 29 },
            Measured { blocks: 65_536, sps: 8, segment0: 4_096, sit: 5_120, nat: 6_144, ssa: 7_168, main: 8_192, segment_count: 120, ssa_segs: 2, main_segs: 112, sections: 14 },
        ];
        for row in &measured {
            let (blocks, sps) = (row.blocks, row.sps);
            let (segment0, sit, nat, ssa, main) = (row.segment0, row.sit, row.nat, row.ssa, row.main);
            let (segment_count, ssa_segs, main_segs, sections) =
                (row.segment_count, row.ssa_segs, row.main_segs, row.sections);
            let ctx = alloc::format!("{blocks} blocks, -s {sps}");
            let geo = plan(blocks, &FormatOptions { segs_per_sec: sps, ..Default::default() })
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert_eq!(geo.segs_per_sec, sps, "{ctx}");
            assert_eq!(geo.secs_per_zone, 1, "{ctx}: the reference leaves this at 1");
            assert_eq!(geo.segment0_blkaddr, segment0, "{ctx}: zone-aligned start");
            assert_eq!(geo.cp_blkaddr, segment0, "{ctx}: cp == segment0");
            assert_eq!(geo.sit_blkaddr, sit, "{ctx}: sit");
            assert_eq!(geo.nat_blkaddr, nat, "{ctx}: nat");
            assert_eq!(geo.ssa_blkaddr, ssa, "{ctx}: ssa");
            assert_eq!(geo.main_blkaddr, main, "{ctx}: main");
            assert_eq!(geo.segment_count, segment_count, "{ctx}: segment_count");
            assert_eq!(geo.segment_count_ssa, ssa_segs, "{ctx}: ssa segments (zone padding)");
            assert_eq!(geo.segment_count_main, main_segs, "{ctx}: main segments");
            assert_eq!(geo.sections, sections, "{ctx}: sections");
            // The identities the kernel's `sanity_check_raw_super` enforces, which is also what makes
            // the values above a *consistent* volume rather than a table of numbers.
            assert_eq!(
                geo.segment_count_main,
                geo.sections * geo.segs_per_sec,
                "{ctx}: segment_count_main == section_count * segs_per_sec"
            );
            assert_eq!(geo.segment_count % geo.segs_per_sec, 0, "{ctx}: whole zones");
            assert!(geo.segment_count / geo.segs_per_sec >= geo.sections, "{ctx}: kernel bound");
            assert_eq!(geo.block_count, blocks, "{ctx}: block_count is the device, not the layout");
            // Areas abut, and the (zone-padded) SSA is what lands main on the zone boundary.
            assert_eq!(geo.cp_blkaddr + 2 * 512, geo.sit_blkaddr, "{ctx}");
            assert_eq!(geo.sit_blkaddr + 2 * 512, geo.nat_blkaddr, "{ctx}");
            assert_eq!(geo.nat_blkaddr + 2 * 512, geo.ssa_blkaddr, "{ctx}");
            assert_eq!(
                geo.ssa_blkaddr + geo.segment_count_ssa * 512,
                geo.main_blkaddr,
                "{ctx}: main starts where the padded SSA ends"
            );
        }

        // Without the option, nothing changes: one segment per section, and the old start.
        let plain = plan(16_384, &FormatOptions::default()).unwrap();
        assert_eq!(plain.segs_per_sec, 1);
        assert_eq!(plain.segment0_blkaddr, 512);
        assert_eq!(plain.sections, plain.segment_count_main);
    }

    /// **What the layout cannot represent, and why.**  Each refusal names a rule the kernel or
    /// `fsck.f2fs` enforces, and the alternatives were measured rather than assumed:
    #[test]
    fn segments_per_section_outside_the_representable_range_is_refused() {
        let opts = |sps: u32| FormatOptions { segs_per_sec: sps, ..Default::default() };

        // Zero: the kernel and fsck both reject it ("Invalid segment/section count"), and
        // `mkfs.f2fs -s 0` does not report anything -- it dies of SIGFPE (measured, exit 136).
        let err = plan(16_384, &opts(0)).unwrap_err().to_string();
        assert!(err.contains("at least 1"), "{err}");

        // Fewer segments than `segs_per_sec`: after zone truncation the volume has no segments left.
        // `mkfs.f2fs -s 128` on a 64 MiB image refuses with "Device size is not sufficient".
        let err = plan(16_384, &opts(20)).unwrap_err().to_string();
        assert!(err.contains("larger than the volume's segment count"), "{err}");

        // `F2FS_MIN_SEGMENTS = 9` sections is the kernel's own floor for `total_sections`, and it is
        // what makes the reference refuse a large `-s`: `mkfs.f2fs -s 8` formats a 256 MiB image
        // (14 sections) while `-s 12` does not (8 sections).  Both sides are pinned.
        assert!(plan(65_536, &opts(8)).is_ok());
        let err = plan(65_536, &opts(12)).unwrap_err().to_string();
        assert!(err.contains("at least 9 sections"), "{err}");

        // The 64 MiB floor is a *user-area* floor, so `-s 2` at 64 MiB is refused even though the
        // reference formats it: 22 main segments leave six for the user at our policy, below the
        // eight `sload.f2fs` needs.  This is our documented floor, not the reference's, and it is
        // recorded here so the divergence is visible rather than surprising.
        assert!(plan(16_384, &FormatOptions::default()).is_ok());
        let err = plan(16_384, &opts(2)).unwrap_err().to_string();
        assert!(err.contains("segments-per-section"), "{err}");
    }

    /// Arithmetic at the edges: over a grid of sizes and `segs_per_sec` values, `plan()` must either
    /// refuse cleanly or produce geometry that satisfies the identities the kernel checks.
    ///
    /// This is a *panic* test as much as an identity test: the metadata areas are subtracted from
    /// the segment count, and a small device with a large `-s` can leave fewer segments than the
    /// checkpoint and SIT areas need -- an underflow that `mkfs.f2fs` guards with its own
    /// "device size is not sufficient" check and that this now guards too.
    #[test]
    fn every_representable_segments_per_section_yields_a_consistent_geometry() {
        let mut accepted = 0;
        for blocks in [1_024u64, 2_048, 4_096, 6_000, 16_384, 32_768, 65_536, 131_072, 262_144] {
            for sps in [1u32, 2, 3, 4, 5, 7, 8, 16, 64, 512, 4_096] {
                let ctx = alloc::format!("{blocks} blocks, -s {sps}");
                let geo = match plan(blocks, &FormatOptions { segs_per_sec: sps, ..Default::default() }) {
                    Ok(geo) => geo,
                    // A refusal is a result: the reason is what the CLI prints, and the refusal
                    // tests above pin the distinctions between them.
                    Err(_) => continue,
                };
                accepted += 1;
                assert_eq!(geo.segs_per_sec, sps, "{ctx}");
                assert_eq!(geo.segment_count % sps, 0, "{ctx}: whole zones");
                assert_eq!(geo.segment_count_main, geo.sections * sps, "{ctx}: kernel identity");
                assert!(geo.sections >= crate::layout::F2FS_MIN_SEGMENTS, "{ctx}: section floor");
                assert!(geo.segment_count >= crate::layout::F2FS_MIN_SEGMENTS, "{ctx}");
                let zone_blocks = u64::from(sps) * u64::from(geo.blocks_per_seg);
                assert_eq!(u64::from(geo.segment0_blkaddr), zone_blocks, "{ctx}: zone-aligned start");
                assert_eq!(u64::from(geo.main_blkaddr) % zone_blocks, 0, "{ctx}: zone-aligned main");
                assert!(geo.main_blkaddr as u64 + u64::from(geo.segment_count_main) * 512 <= blocks, "{ctx}: areas fit");
                assert!(u64::from(geo.segment_count) <= blocks >> 9, "{ctx}: kernel block_count bound");
            }
        }
        // The grid must actually have exercised the accepted path: a grid that refused everything
        // would pass every assertion above by never running one.
        assert!(accepted >= 10, "only {accepted} combinations were accepted; the grid is not exercising the layout");
    }

    #[test]
    fn tiny_devices_are_refused_rather_than_producing_a_broken_volume() {
        // Fewer than metadata + six current segments.
        assert!(plan(8, &FormatOptions::default()).is_err());
        assert!(plan(512, &FormatOptions::default()).is_err());
        assert!(plan(6000, &FormatOptions::default()).is_err());
        // Big enough: 24 main segments plus 7 metadata == 31 segments.
        assert!(plan(16384, &FormatOptions::default()).is_ok());
    }

    /// The formatted volume must pass the same validation a mounted volume does,
    /// and its geometry must round-trip through the superblock.
    /// **The ceiling is `f2fs-tools`' own**, and it is stated in segments rather than blocks.
    ///
    /// `F2FS_MAX_SEGMENT = 16 * 1024 * 1024 / 2` because a block address is four bytes; at 4 KiB blocks and
    /// 2 MiB segments that is exactly 16 TiB.  Reaching the bound through a `u32` conversion on *blocks*
    /// would refuse a fraction of a segment early, and would let the areas-fit check overflow.
    #[test]
    fn the_ceiling_is_f2fs_max_segment_and_it_is_64_bit() {
        const BLOCKS_PER_TIB: u64 = 1024 * 1024 * 1024 / 4; // 4 KiB blocks
        // 16 TiB: 8,388,607 segments after the 2 MiB before segment 0 -- one under the cap.
        let at_16_tib = plan(16 * BLOCKS_PER_TIB, &FormatOptions::default()).expect("16 TiB plans");
        assert_eq!(at_16_tib.segment_count, crate::layout::F2FS_MAX_SEGMENT - 1);
        // Two more segments is over the cap, and refused by name rather than by overflow.
        let over = 16 * BLOCKS_PER_TIB + 2 * 512;
        assert!(plan(over, &FormatOptions::default()).is_err(), "one segment over the cap");
        // And the areas-fit arithmetic is 64-bit: at the ceiling the figures are within four blocks of
        // `u32::MAX`, so a 32-bit sum would have wrapped and accepted a volume that does not fit.
        assert!(at_16_tib.main_blkaddr < u32::MAX);
    }

    /// **The smallest volume we will format.**  64 MiB, because that is the smallest the reference tools
    /// accept from us: at 62 MiB `sload.f2fs` has to relocate a current segment and its assertion fires.
    /// Both sides of the boundary are pinned so the floor and the code cannot drift apart.
    #[test]
    fn the_smallest_formatable_volume_is_64_mib() {
        // One mebibyte is 256 blocks of 4096 bytes.
        let fits = |mib: u64| plan(mib * 256, &FormatOptions::default()).is_ok();
        assert!(!fits(48), "48 MiB leaves three user segments; sload runs out of blocks");
        assert!(!fits(62), "62 MiB leaves seven; sload cannot relocate a current segment");
        assert!(fits(64), "64 MiB is the measured floor");
        let geo = plan(64 * 256, &FormatOptions::default()).expect("64 MiB plans");
        let (over, _reserved) = overprovision_policy(geo.segment_count_main, &FormatOptions::default());
        assert_eq!(
            geo.segment_count_main - over,
            8,
            "the user area the floor is stated in"
        );
    }

    #[test]
    fn formatting_produces_a_volume_our_own_reader_accepts() {
        let dev = VecDevice::zeroed(16384);
        let report = format(&dev, &FormatOptions { label: String::from("t"), ..Default::default() })
            .unwrap();
        let expect = plan(16384, &FormatOptions::default()).unwrap();
        assert_eq!(report.geometry, expect);

        let sb = crate::superblock::Superblock::read(&dev).unwrap();
        assert_eq!(sb.raw.magic, SUPER_MAGIC);
        assert_eq!(sb.raw.major_ver, 1);
        assert_eq!(sb.raw.minor_ver, 16);
        assert_eq!(sb.raw.feature, 0, "a fresh volume earns no feature bits");
        assert_eq!(sb.volume_name(), "t");
        assert_eq!(sb.geometry.main_blkaddr, expect.main_blkaddr);

        // The checkpoint must validate, and both packs must be usable.
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).unwrap();
        assert_eq!(ck.pack, Pack::One, "equal versions go to pack 1");
        assert!(ck.is_umount(), "a formatted volume is cleanly unmounted");
        assert!(!ck.is_error_state());
        assert_eq!(ck.raw.valid_block_count, 2);
        assert_eq!(ck.raw.cp_pack_total_block_count, 6);
        assert_eq!(ck.raw.next_free_nid, 4);
    }

    #[test]
    fn the_root_directory_reads_back_as_dot_and_dotdot() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let fs = crate::fs::F2fs::mount(&dev).unwrap();

        let root = fs.inode(fs.root_ino()).unwrap();
        assert!(root.is_dir());
        assert_eq!(root.size(), BLK_SIZE as u64);
        assert_eq!(root.links(), 2);
        assert_eq!(root.mode(), 0o040755);

        let mut names = Vec::new();
        fs.readdir(&root, |e| {
            names.push(e.name.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(names, alloc::vec![b".".to_vec(), b"..".to_vec()]);
        // Lookup by name, including the dot entries which hash to zero.
        assert!(fs.lookup(&root, b".", false).unwrap().is_some());
        assert!(fs.lookup(&root, b"..", false).unwrap().is_some());
        assert!(fs.lookup(&root, b"absent", false).unwrap().is_none());
    }

    #[test]
    fn reserved_nids_get_the_sentinel_address_and_the_root_gets_a_real_block() {
        let dev = VecDevice::zeroed(16384);
        let report = format(&dev, &FormatOptions::default()).unwrap();
        let sb = crate::superblock::Superblock::read(&dev).unwrap();
        let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).unwrap();
        let nat = crate::nat::Nat::empty();

        for nid in [1u32, 2] {
            let e = nat.entry(&dev, &sb.geometry, &ck, nid).unwrap();
            assert_eq!(e.block_addr, 1, "virtual inode {nid} has no node block");
            assert_eq!(e.ino, nid);
        }
        let e = nat.entry(&dev, &sb.geometry, &ck, 3).unwrap();
        assert_eq!(e.ino, 3);
        assert_eq!(
            e.block_addr,
            report.geometry.main_block(0, 0),
            "the root inode lives in HOT_NODE segment 0"
        );
        // And it is a real, readable inode node.
        let node = crate::node::Node::read(&dev, &nat, &sb.geometry, &ck, 3).unwrap();
        assert!(node.is_inode());
        assert_eq!(node.ino(), 3);
    }

    #[test]
    fn a_read_only_device_is_refused() {
        let data = alloc::vec![0u8; 16384 * BLK_SIZE];
        let dev = crate::blockdev::MemDevice::new(&data).unwrap();
        assert!(matches!(format(&dev, &FormatOptions::default()), Err(Error::ReadOnly)));
    }

    /// A volume formatted with `-s` must pass the *same* validation a mounted volume does -- the
    /// superblock's section identity, the checkpoint's accounting and a readable root directory --
    /// so a layout that merely looks like the reference's table is not enough.
    #[test]
    fn a_volume_formatted_with_segments_per_section_validates_and_mounts() {
        for sps in [1u32, 2, 4] {
            let dev = VecDevice::zeroed(32_768);
            let opts = FormatOptions { label: String::from("sps"), segs_per_sec: sps, ..Default::default() };
            let report = format(&dev, &opts).unwrap();
            let sb = crate::superblock::Superblock::read(&dev).unwrap();
            assert_eq!(sb.raw.segs_per_sec, sps, "-s {sps}: the superblock carries it");
            assert_eq!(
                sb.raw.section_count,
                report.geometry.sections,
                "-s {sps}: section_count is the derived one"
            );
            assert_eq!(sb.raw.segment_count_main, report.geometry.segment_count_main);
            // `Superblock::read` runs the kernel's own checks; the checkpoint must decode through
            // them, and both packs must be usable.
            let ck = crate::checkpoint::Checkpoint::read(&dev, &sb).unwrap();
            assert_eq!(ck.pack, Pack::One, "-s {sps}");
            assert!(ck.is_umount(), "-s {sps}");
            assert_eq!(
                ck.raw.free_segment_count,
                report.geometry.segment_count_main - NR_CURSEG_PERSIST_TYPE as u32,
                "-s {sps}: six current segments, in whole segments"
            );
            // Every current segment must be inside the main area, which the kernel checks on mount.
            for (i, segno) in ck.raw.cur_node_segno[..3].iter().chain(ck.raw.cur_data_segno[..3].iter()).enumerate() {
                assert!(*segno < report.geometry.segment_count_main, "-s {sps}: curseg {i}");
            }
            let fs = crate::fs::F2fs::mount(&dev).unwrap();
            let root = fs.inode(fs.root_ino()).unwrap();
            assert!(root.is_dir(), "-s {sps}");
            let mut names = Vec::new();
            fs.readdir(&root, |e| {
                names.push(e.name.clone());
                Ok(())
            })
            .unwrap();
            assert_eq!(names, alloc::vec![b".".to_vec(), b"..".to_vec()], "-s {sps}");
        }
    }

    // ------------------------------------------------------------------------------------------
    // The oracle: `mkfs.f2fs -s N` writes the reference, `dump.f2fs` decodes both images.
    //
    // This lives in `f2fs-core`'s own test module because the core crate is the thing under test and
    // this is the only place `format()`'s own tests are allowed to sit; the external oracle suite in
    // `f2fs-host/tests/oracle.rs` covers readers of images it did not write.  It skips loudly, with
    // the same SKIP convention, when the reference tools are absent.
    // ------------------------------------------------------------------------------------------

    /// A writable block device over an image file, so a *different program* (`dump.f2fs`, and
    /// `fsck.f2fs`) can decode what we wrote.
    struct ImageFile {
        file: std::fs::File,
        blocks: u64,
    }

    impl ImageFile {
        fn create(path: &std::path::Path, blocks: u64) -> Self {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .unwrap_or_else(|e| panic!("create {}: {e}", path.display()));
            file.set_len(blocks * BLK_SIZE as u64).expect("size the image");
            Self { file, blocks }
        }
    }

    impl crate::BlockDevice for ImageFile {
        fn block_count(&self) -> u64 {
            self.blocks
        }

        fn read_block(
            &self,
            block: u64,
            buf: &mut [u8],
        ) -> core::result::Result<(), crate::error::IoError> {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = &self.file;
            let fail = || crate::error::IoError::new(crate::error::IoErrorKind::Other, 0);
            f.seek(SeekFrom::Start(block * BLK_SIZE as u64)).map_err(|_| fail())?;
            f.read_exact(&mut buf[..BLK_SIZE]).map_err(|_| fail())?;
            Ok(())
        }

        fn write_block(
            &self,
            block: u64,
            buf: &[u8],
        ) -> core::result::Result<(), crate::error::IoError> {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = &self.file;
            let fail = || crate::error::IoError::new(crate::error::IoErrorKind::Other, 0);
            f.seek(SeekFrom::Start(block * BLK_SIZE as u64)).map_err(|_| fail())?;
            f.write_all(&buf[..BLK_SIZE]).map_err(|_| fail())?;
            Ok(())
        }

        fn is_writable(&self) -> bool {
            true
        }
    }

    /// `dump.f2fs -d 1` on `path`, as `field -> value`.
    ///
    /// The dump's own fields are the third program's reading of the image, which is what makes this
    /// evidence: neither value is computed by the code under test.
    fn dump_fields(path: &std::path::Path) -> std::collections::BTreeMap<String, u64> {
        let out = std::process::Command::new("dump.f2fs")
            .args(["-d", "1"])
            .arg(path)
            .output()
            .expect("run dump.f2fs");
        assert!(out.status.success(), "dump.f2fs failed on {}", path.display());
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = std::collections::BTreeMap::new();
        for line in text.lines() {
            // `name<padding>\t\t[0x 1f : 31]`.  `rfind`, because a name may itself contain `[`
            // (`cur_node_segno[0]`); the value bracket is the last one on the line.
            let Some(open) = line.rfind('[') else { continue };
            let Some(close) = line[open..].find(']').map(|i| open + i) else { continue };
            let Some((_, decimal)) = line[open + 1..close].split_once(':') else { continue };
            if let Ok(value) = decimal.trim().parse::<u64>() {
                fields.insert(line[..open].trim().to_owned(), value);
            }
        }
        assert!(fields.len() > 40, "dump.f2fs produced only {} fields", fields.len());
        fields
    }

    /// `fsck.f2fs -f` on `path`, stdout and stderr together.
    ///
    /// **It repairs in place**, which is why a caller that wants to observe a failure must pass a
    /// copy: after the first run the failure is gone (see `docs/verification.md` on this trap).
    fn fsck_text(path: &std::path::Path) -> String {
        let out = std::process::Command::new("fsck.f2fs")
            .arg("-f")
            .arg(path)
            .output()
            .expect("run fsck.f2fs");
        alloc::format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// **The oracle for `segs_per_sec`: two writers, compared field by field through a third
    /// program.**
    ///
    /// `mkfs.f2fs -s N` is the authority on what a segments-per-section value means, and
    /// `dump.f2fs` is a different program from both writers, so each image is decoded by it rather
    /// than by the code that wrote it.  Every field it prints is compared, which is the point:
    /// `-s` is not one field -- it moves `segment0_blkaddr` and every address after it, changes
    /// `segment_count`, pads the SSA area and recomputes the section count -- and a regression that
    /// forgot any one of them shows up as an unexpected difference.
    ///
    /// The only fields allowed to differ are the ones a *separate* policy decides, and that is
    /// measured, not assumed:
    ///
    /// * `user_block_count`, `rsvd_segment_count`, `overprov_segment_count`: this writer's
    ///   overprovision policy already differs from `mkfs.f2fs 1.16.0` at `-s 1` (256 MiB: 21/35
    ///   against 13/18; 64 MiB: 13/16 against 8/10) -- see `overprovision_policy`, whose divergence
    ///   is deliberate and documented.  It cannot be evidence about `-s`, and asserting parity here
    ///   would make the test fail for a reason unrelated to this feature.
    /// * `cur_node_segno[*]`/`cur_data_segno[*]`: which segments are current is an allocation
    ///   *choice*; any six distinct ones inside the main area are valid, and `fsck.f2fs` accepts
    ///   both (checked below).
    /// * `ckpt_flags`: the reference sets `CP_NAT_BITS`, which this writer does not write.
    /// * `checkpoint_ver` and `elapsed_time`: random / wall-clock in `mkfs.f2fs`.
    #[test]
    fn segments_per_section_agrees_with_the_reference_tools() {
        use std::process::Command;

        // Same rule as the external oracle suite: a missing tool prints SKIP and never passes.
        if Command::new("mkfs.f2fs").arg("-V").output().is_err()
            || Command::new("dump.f2fs").arg("-V").output().is_err()
            || Command::new("fsck.f2fs").arg("-V").output().is_err()
        {
            std::println!("SKIP: f2fs-tools not installed, cannot run the segs_per_sec oracle");
            return;
        }

        const BLOCKS: u64 = 32_768; // 128 MiB: the smallest size every N below formats
        const BLOCKS_PER_SEG: u32 = 512;
        let dir = std::env::temp_dir()
            .join(alloc::format!("f2fsnt-segs-per-sec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let plain = |sps: u32| FormatOptions {
            label: String::from("probe"),
            segs_per_sec: sps,
            ..Default::default()
        };

        let mut ours_by_n: std::collections::BTreeMap<u32, std::collections::BTreeMap<String, u64>> =
            std::collections::BTreeMap::new();
        let mut main_by_n: std::collections::BTreeMap<u32, u32> = std::collections::BTreeMap::new();
        for n in [1u32, 2, 3, 4] {
            // ---- the reference's image ------------------------------------------------------
            let reference = dir.join(alloc::format!("mkfs-s{n}.img"));
            {
                let f = std::fs::File::create(&reference).expect("create reference image");
                f.set_len(BLOCKS * BLK_SIZE as u64).expect("size reference image");
            }
            let out = Command::new("mkfs.f2fs")
                .args(["-f", "-s", &n.to_string(), "-l", "probe"])
                .arg(&reference)
                .output()
                .expect("run mkfs.f2fs");
            assert!(
                out.status.success(),
                "mkfs.f2fs -s {n} refused the image: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let reference_fields = dump_fields(&reference);

            // ---- ours -----------------------------------------------------------------------
            let ours = dir.join(alloc::format!("ours-s{n}.img"));
            let dev = ImageFile::create(&ours, BLOCKS);
            let report = format(&dev, &plain(n)).expect("our formatter accepts this segs_per_sec");
            assert_eq!(report.geometry.segs_per_sec, n);
            dev.flush().expect("flush");
            let our_fields = dump_fields(&ours);
            main_by_n.insert(n, report.geometry.segment_count_main);

            // ---- every field, with the documented exceptions ---------------------------------
            const POLICY: &[&str] = &[
                "user_block_count",
                "rsvd_segment_count",
                "overprov_segment_count",
                "cur_node_segno[0]",
                "cur_node_segno[1]",
                "cur_node_segno[2]",
                "cur_data_segno[0]",
                "cur_data_segno[1]",
                "cur_data_segno[2]",
                "ckpt_flags",
                "checkpoint_ver",
                "elapsed_time",
            ];
            let mut unexpected = alloc::vec::Vec::new();
            for (field, want) in &reference_fields {
                if POLICY.contains(&field.as_str()) {
                    continue;
                }
                // `mkfs.f2fs` itself writes a `free_segment_count` that `fsck.f2fs` rejects at
                // `-s 3` on this size; that one is asserted below, in the other direction.
                if n == 3 && field == "free_segment_count" {
                    continue;
                }
                let got = our_fields
                    .get(field)
                    .unwrap_or_else(|| panic!("our image has no {field}"));
                if got != want {
                    unexpected.push(alloc::format!("{field}: ours {got}, mkfs {want}"));
                }
            }
            assert!(
                unexpected.is_empty(),
                "-s {n}: our image disagrees with mkfs.f2fs on fields the reference determines:\n  {}",
                unexpected.join("\n  ")
            );
            assert_eq!(
                reference_fields["segs_per_sec"], u64::from(n),
                "-s {n}: the reference agrees on the value itself"
            );

            // ---- the third program accepts the volume we wrote -------------------------------
            let text = fsck_text(&ours);
            for bad in ["[FIX", "[Fail", "[Not Ok", "[ASSERT", "Error:"] {
                assert!(!text.contains(bad), "-s {n}: fsck.f2fs reported {bad} on our volume:\n{text}");
            }
            assert!(
                text.contains("valid_block_count matching with CP"),
                "-s {n}: fsck.f2fs did not reach its checkpoint cross-check:\n{text}"
            );
            assert!(
                text.contains("free segment_count matched with CP"),
                "-s {n}: fsck.f2fs did not reach its free-segment cross-check:\n{text}"
            );

            // ---- and, at `-s 3`, the reference is the one that is wrong ----------------------
            //
            // Measured on this machine: a fresh `mkfs.f2fs -f -s 3` on a 128 MiB image writes
            // `free_segment_count = 46` for a 51-segment main area, and `fsck.f2fs -f` on that
            // image reports `free segment_count matched with CP [Fail] [0x2d]` -- 45 expected.  A
            // copy is made first because fsck repairs in place and the failure would vanish.  Our
            // image writes 45 and the check above shows fsck accepting it, so here the adjudicator
            // overrules the reference, and copying the reference would copy a bug.  Asserting the
            // disagreement keeps this exception honest: if a future mkfs.f2fs fixes it, this fails
            // and the exception is re-measured rather than silently kept.
            if n == 3 {
                let reference_copy = dir.join("mkfs-s3-fsck.img");
                std::fs::copy(&reference, &reference_copy).expect("copy the reference image");
                let reference_text = fsck_text(&reference_copy);
                let line = reference_text
                    .lines()
                    .find(|l| l.contains("free segment_count matched"))
                    .unwrap_or("")
                    .to_owned();
                assert!(
                    line.contains("[Fail]"),
                    "expected the reference's -s 3 free_segment_count to be the failing one; \
                     fsck said {line:?}"
                );
                assert_eq!(
                    our_fields["free_segment_count"],
                    u64::from(report.geometry.segment_count_main) - u64::from(NR_CURSEG_PERSIST_TYPE as u32),
                    "-s 3: ours is the value fsck.f2fs requires"
                );
                assert_ne!(
                    reference_fields["free_segment_count"], our_fields["free_segment_count"],
                    "-s 3: the reference no longer disagrees; re-measure and drop this exception"
                );
                let _ = std::fs::remove_file(&reference_copy);
            }

            ours_by_n.insert(n, our_fields);

            // Both images have been decoded and compared; keep only the parsed fields.  128 MiB per
            // image is real disk (or tmpfs) space, and the suite should not hold a gigabyte of it.
            let _ = std::fs::remove_file(&reference);
            let _ = std::fs::remove_file(&ours);
        }

        // The negative control: `-s` must reach the checkpoint, not only the superblock.  The
        // policy fields are this writer's own, so their *values* are not evidence -- but their
        // invariants are the ones `fsck.f2fs` checks, and `free_segment_count` is exactly
        // `segment_count_main - 6`, which must track the shrunken main area.
        for n in [2u32, 3, 4] {
            let main = u64::from(main_by_n[&n]);
            let fields = &ours_by_n[&n];
            assert_ne!(
                fields["free_segment_count"], ours_by_n[&1]["free_segment_count"],
                "-s {n}: free_segment_count did not follow the main area; the option reached the \
                 superblock but not the checkpoint accounting"
            );
            assert_eq!(fields["free_segment_count"], main - 6, "-s {n}: six current segments");
            let (overprov, reserved) = (fields["overprov_segment_count"], fields["rsvd_segment_count"]);
            assert!(reserved > 0 && reserved <= overprov && overprov < main, "-s {n}: {reserved}/{overprov} of {main}");
            assert_eq!(
                fields["user_block_count"],
                (main - overprov) * u64::from(BLOCKS_PER_SEG),
                "-s {n}: user_block_count is the main area minus overprovision"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **The one-block case must not move.**  The bootstrap pack, and every check that compares an
    /// image against `mkfs.f2fs`, depend on a small compacted summary being these exact bytes:
    /// `| nat journal | sit journal | entries... | zeros... | footer |`.
    #[test]
    fn a_single_block_compacted_summary_keeps_the_reference_byte_layout() {
        // Non-zero journals, so a swapped or shifted journal cannot pass.
        let mut nat = [0u8; SUM_JOURNAL_SIZE];
        nat[..2].copy_from_slice(&1u16.to_le_bytes());
        nat[2] = 0xa5;
        let mut sit = [0u8; SUM_JOURNAL_SIZE];
        sit[..2].copy_from_slice(&1u16.to_le_bytes());
        sit[2] = 0x5a;
        let entries = [
            F2fsSummary { nid: 3, version: 0, ofs_in_node: 0 },
            F2fsSummary { nid: 4, version: 9, ofs_in_node: 2 },
        ];
        let blocks =
            compact_data_summary([&nat[..], &sit[..]], &[&entries[..1], &entries[1..]]).unwrap();
        assert_eq!(blocks.len(), 1, "two entries fit one block");

        let mut want = alloc::vec![0u8; BLK_SIZE];
        want[..SUM_JOURNAL_SIZE].copy_from_slice(&nat);
        want[SUM_JOURNAL_SIZE..2 * SUM_JOURNAL_SIZE].copy_from_slice(&sit);
        entries[0].write(&mut want[2 * SUM_JOURNAL_SIZE..]);
        entries[1].write(&mut want[2 * SUM_JOURNAL_SIZE + F2fsSummary::SIZE..]);
        // The footer the writer emits is `{SUM_TYPE_DATA, check_sum: 0}`, which is five zero
        // bytes, so `want` -- zeros beyond the entries -- already holds it.
        assert_eq!(blocks[0], want, "journals, then entries, then zeros");

        // The footer is at its fixed offset and names a data summary.
        assert_eq!(blocks[0][SUM_FOOTER_OFF], SUM_TYPE_DATA);
        assert_eq!(
            SummaryFooter::read(&blocks[0][SUM_FOOTER_OFF..]).entry_type,
            SUM_TYPE_DATA
        );
        // The reserved journal area is exactly `2 * SUM_JOURNAL_SIZE` and the first entry starts
        // immediately after it, which is where `read_compacted_summaries` starts reading.
        assert_eq!(F2fsSummary::read(&blocks[0][2 * SUM_JOURNAL_SIZE..]), entries[0]);

        // A pack with no entries at all is still one block: the journals plus the footer.  The
        // reference always grabs that first summary page, even when the cursors are empty.
        let empty = compact_data_summary([&nat[..], &sit[..]], &[]).unwrap();
        assert_eq!(empty.len(), 1);
        assert_eq!(&empty[0][..2 * SUM_JOURNAL_SIZE], &want[..2 * SUM_JOURNAL_SIZE]);
        assert_eq!(empty[0][SUM_FOOTER_OFF], SUM_TYPE_DATA);
        assert!(empty[0][2 * SUM_JOURNAL_SIZE..SUM_FOOTER_OFF].iter().all(|b| *b == 0));
    }

    /// **A pack's entries are a stream, not a block.**  `write_compacted_summaries` seals the
    /// block when the next entry would touch the footer and continues at offset zero in the next
    /// block; only the first block carries the journals
    /// (`fs/f2fs/segment.c:3821-3887`, and the reader mirrors it at `:3639-3705`).
    ///
    /// A full segment holds 512 blocks, and the three data cursors are packed flat, so 512
    /// entries do not fit one block (439 do).  Refusing that state is what made a real
    /// `mkfs.f2fs` + `sload.f2fs` volume impossible for this writer to checkpoint.
    #[test]
    fn a_full_segments_summaries_spill_into_the_next_block_without_the_journals() {
        let nat = [0x11u8; SUM_JOURNAL_SIZE];
        let sit = [0x22u8; SUM_JOURNAL_SIZE];
        let first_capacity = (SUM_FOOTER_OFF - 2 * SUM_JOURNAL_SIZE) / F2fsSummary::SIZE;
        let later_capacity = SUM_FOOTER_OFF / F2fsSummary::SIZE;
        assert_eq!(first_capacity, 439, "the first block also holds the two journals");
        assert_eq!(later_capacity, 584, "a later block holds entries only");

        // Every capacity boundary, plus the three-cursor maximum: the first block's 439, the
        // last entry a later block can hold (584), and 3 * 512 = 1536 entries for a pack whose
        // three data cursors are all full.
        let cases: [(usize, usize); 9] = [
            (0, 1),
            (1, 1),
            (first_capacity - 1, 1),
            (first_capacity, 1),
            (first_capacity + 1, 2),
            (512, 2),
            (first_capacity + later_capacity, 2),
            (first_capacity + later_capacity + 1, 3),
            (3 * 512, 3),
        ];
        for (n, want_blocks) in cases {
            let entries: Vec<F2fsSummary> = (0..n as u32)
                .map(|i| F2fsSummary {
                    nid: 1_000 + i,
                    version: (i % 251) as u8,
                    ofs_in_node: (i % 900) as u16,
                })
                .collect();
            let blocks = compact_data_summary([&nat[..], &sit[..]], &[&entries]).unwrap();
            assert_eq!(blocks.len(), want_blocks, "{n} entries need {want_blocks} block(s)");

            // Decode the stream the way `read_compacted_summaries` does: the first block starts
            // after the journals, every later one at zero, and the stream spills when the next
            // entry would cross the footer.
            let mut got: Vec<F2fsSummary> = Vec::new();
            let mut off = 2 * SUM_JOURNAL_SIZE;
            for block in &blocks {
                while off + F2fsSummary::SIZE <= SUM_FOOTER_OFF && got.len() < entries.len() {
                    got.push(F2fsSummary::read(&block[off..]));
                    off += F2fsSummary::SIZE;
                }
                off = 0;
            }
            assert_eq!(got, entries, "{n} entries must come back in the order they were given");

            // The journals appear exactly once, in the first block.
            assert_eq!(&blocks[0][..SUM_JOURNAL_SIZE], &nat[..]);
            assert_eq!(&blocks[0][SUM_JOURNAL_SIZE..2 * SUM_JOURNAL_SIZE], &sit[..]);

            // No entry is ever written over a footer, and the tail of every block is zero.
            for (i, block) in blocks.iter().enumerate() {
                assert_eq!(block[SUM_FOOTER_OFF], SUM_TYPE_DATA, "{n} entries: block {i} footer");
                let (start, count) = if i == 0 {
                    (2 * SUM_JOURNAL_SIZE, n.min(first_capacity))
                } else {
                    (0, n.saturating_sub(first_capacity + (i - 1) * later_capacity).min(later_capacity))
                };
                let end = start + count * F2fsSummary::SIZE;
                assert!(end <= SUM_FOOTER_OFF, "{n} entries: block {i} must not touch the footer");
                assert!(
                    block[end..SUM_FOOTER_OFF].iter().all(|b| *b == 0),
                    "{n} entries: block {i}'s unused tail is zero"
                );
            }
        }

        // For the segment-sized case, pin the exact spill point and the fact that the later
        // block starts with an entry rather than journals copied again.
        let entries: Vec<F2fsSummary> = (0..512u32)
            .map(|i| F2fsSummary { nid: 1_000 + i, version: 0, ofs_in_node: i as u16 })
            .collect();
        let blocks = compact_data_summary([&nat[..], &sit[..]], &[&entries]).unwrap();
        assert_eq!(blocks.len(), 2, "512 entries: 439 in the first block, 73 in the second");
        assert!(blocks[1][..F2fsSummary::SIZE] != nat[..F2fsSummary::SIZE]);
        assert_eq!(F2fsSummary::read(&blocks[1][..]), entries[first_capacity]);
    }
}
