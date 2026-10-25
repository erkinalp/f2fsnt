// SPDX-License-Identifier: GPL-2.0-only
//! Superblock parsing and mount-time validation.
//!
//! The validation order and the rejection reasons mirror
//! `sanity_check_raw_super()` and `sanity_check_area_boundary()` in
//! `fs/f2fs/super.c`, so a volume accepted here is one the Linux kernel would
//! also accept, and a volume rejected here is rejected for the same structural
//! reason.
//!
//! # Where the two superblock copies live
//!
//! Each copy is [`F2fsSuperBlock::SIZE`] (3072) bytes placed
//! [`SUPER_OFFSET`] (1024) bytes into its own block: copy 0 at byte 1024 of
//! block 0, copy 1 at byte 1024 of block 1.  3072 + 1024 = 4096 exactly, which
//! is why the struct has 258 reserved bytes and why `SB_CHKSUM_OFFSET` is 3068.
//!
//! # Version fields are not a compatibility gate
//!
//! `major_ver`/`minor_ver` describe the *format* and are written by
//! `mkfs.f2fs` as `F2FS_MAJOR_VERSION`/`F2FS_MINOR_VERSION` (1/16 for
//! f2fs-tools 1.16.0).  The kernel's mount path does not read them; capability
//! negotiation happens through `feature`.  See `docs/ondisk.md`.

use crate::error::{Error, FsError, Result};
use crate::layout::{
    F2fsSuperBlock, F2FS_MAX_EXTENSION, F2FS_MAX_SEGMENT, F2FS_MIN_SEGMENTS,
    F2FS_CP_PACKS, NAT_ENTRY_PER_BLOCK, NR_CURSEG_PERSIST_TYPE, READ_SUPPORTED_FEATURES,
    SB_CHKSUM_OFFSET, SIT_ENTRY_PER_BLOCK, SUPER_MAGIC, SUPER_OFFSET, WRITE_SUPPORTED_FEATURES,
};
use crate::BlockDevice;

/// Derived, validated volume geometry.
///
/// Every field here is either read directly from the superblock or computed
/// from it by the same arithmetic the reference implementation uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// `1 << log_blocks_per_seg`; 512 for every 4K-block volume.
    pub blocks_per_seg: u32,
    /// Segments per section.
    pub segs_per_sec: u32,
    /// Sections per zone.
    pub secs_per_zone: u32,
    /// Total sections.
    pub sections: u32,
    /// Total segments, including metadata areas.
    pub segment_count: u32,
    /// Segments reserved for the checkpoint area.
    pub segment_count_ckpt: u32,
    /// Segments reserved for the SIT area (both copies).
    pub segment_count_sit: u32,
    /// Segments reserved for the NAT area (both copies).
    pub segment_count_nat: u32,
    /// Segments reserved for the SSA area.
    pub segment_count_ssa: u32,
    /// Segments in the main area, i.e. addressable by SIT/NAT indices.
    pub segment_count_main: u32,
    /// First block of segment 0; equal to `cp_blkaddr`.
    pub segment0_blkaddr: u32,
    /// First block of checkpoint pack 1.
    pub cp_blkaddr: u32,
    /// First block of the SIT area.
    pub sit_blkaddr: u32,
    /// First block of the NAT area.
    pub nat_blkaddr: u32,
    /// First block of the SSA area.
    pub ssa_blkaddr: u32,
    /// First block of the main area.
    pub main_blkaddr: u32,
    /// Root inode number; 3 on every volume.
    pub root_ino: u32,
    /// Node inode number; 1 on every volume.
    pub node_ino: u32,
    /// Meta inode number; 2 on every volume.
    pub meta_ino: u32,
    /// Blocks per SIT copy (`segments_per_copy * blocks_per_seg`).
    pub sit_blocks: u32,
    /// Blocks per NAT copy (`segments_per_copy * blocks_per_seg`).
    pub nat_blocks: u32,
    /// SIT blocks actually needed for `segment_count_main`.
    pub sit_block_count: u32,
    /// Highest addressable node id, `nat_blocks * NAT_ENTRY_PER_BLOCK`.
    pub max_nid: u32,
    /// `block_count` as stored: total 4 KiB blocks.  The kernel's
    /// `segment_count > block_count >> 9` bound converts blocks to segments.
    pub block_count: u64,
    /// Reserved checkpoint payload blocks.
    pub cp_payload: u32,
    /// The raw `feature` mask.
    pub feature: u32,
    /// Whether `sanity_check_area_boundary` had to shrink `segment_count`.
    pub segment_count_fixed: bool,
}

impl Geometry {
    /// `SEGS_TO_BLKS`: blocks in `segs` segments.
    #[must_use]
    pub const fn segs_to_blocks(&self, segs: u32) -> u32 {
        segs << (self.blocks_per_seg.trailing_zeros())
    }

    /// `SECTOR_TO_BLOCK` for a 4K block / 512 byte sector volume.
    #[must_use]
    pub const fn blocks_from_sectors(&self, sectors: u64) -> u64 {
        sectors >> 3
    }

    /// Whether `segno` is inside the main area.
    #[must_use]
    pub const fn valid_main_segno(&self, segno: u32) -> bool {
        segno < self.segment_count_main
    }

    /// The main-area block address holding `segno`, offset `blkoff`.
    #[must_use]
    pub const fn main_block(&self, segno: u32, blkoff: u32) -> u32 {
        self.main_blkaddr + (segno << self.blocks_per_seg.trailing_zeros()) + blkoff
    }

    /// Which segment a main-area block address belongs to.
    #[must_use]
    pub const fn segno_of(&self, blkaddr: u32) -> u32 {
        (blkaddr - self.main_blkaddr) >> self.blocks_per_seg.trailing_zeros()
    }

    /// Offset of a main-area block address within its segment.
    #[must_use]
    pub const fn blkoff_of(&self, blkaddr: u32) -> u32 {
        (blkaddr - self.main_blkaddr) & (self.blocks_per_seg - 1)
    }

    /// Whether a block address lies in the main area.
    #[must_use]
    pub const fn is_main_addr(&self, blkaddr: u32) -> bool {
        blkaddr >= self.main_blkaddr
            && self.segno_of(blkaddr) < self.segment_count_main
    }

    /// `SIT_BLOCK_OFFSET(segno)`: index of the SIT block covering `segno`.
    #[must_use]
    pub const fn sit_block_offset(&self, segno: u32) -> u32 {
        segno / SIT_ENTRY_PER_BLOCK as u32
    }

    /// `SIT_ENTRY_OFFSET(segno)`: entry index inside that SIT block.
    #[must_use]
    pub const fn sit_entry_offset(&self, segno: u32) -> u32 {
        segno % SIT_ENTRY_PER_BLOCK as u32
    }

    /// `NAT_BLOCK_OFFSET(nid)`: index of the NAT block covering `nid`.
    #[must_use]
    pub const fn nat_block_offset(&self, nid: u32) -> u32 {
        nid / NAT_ENTRY_PER_BLOCK as u32
    }

    /// `NAT_ENTRY_OFFSET(nid)`: entry index inside that NAT block.
    #[must_use]
    pub const fn nat_entry_offset(&self, nid: u32) -> u32 {
        nid % NAT_ENTRY_PER_BLOCK as u32
    }
}

/// A validated superblock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Superblock {
    /// The decoded structure as stored.
    pub raw: F2fsSuperBlock,
    /// Which copy was used: 0 or 1.
    pub copy: u8,
    /// Validated derived geometry.
    pub geometry: Geometry,
}

impl Superblock {
    /// Reads and validates a superblock, trying both copies.
    ///
    /// # Errors
    /// Returns [`Error::NoValidSuperblock`] if neither copy has the magic, or
    /// the first structural [`Error`] from the copy that did.
    pub fn read(dev: &dyn BlockDevice) -> Result<Self> {
        // One 3 KB destination, filled in place, instead of a by-value temporary per level of the
        // parse.  The difference matters to a kernel driver, whose whole stack is 12 KB: see
        // `docs/nt-integration.md` and `scripts/stack-budget.py`.
        let mut raw = F2fsSuperBlock::ZERO;
        let mut first_err: Option<Error> = None;
        for copy in 0..2u8 {
            match Self::read_raw_into(dev, u64::from(copy), &mut raw) {
                Ok(()) => {
                    let geometry = validate(&raw, dev.block_count())?;
                    return Ok(Self { raw, copy, geometry });
                }
                Err(Error::NoValidSuperblock) => {}
                Err(e) => {
                    // A device too small to *hold* the second copy is not a
                    // device fault, and reporting one would make a driver claim
                    // hardware failure for a small partition.  A media error on
                    // either copy is a real fault and is reported.
                    let out_of_range = matches!(
                        e,
                        Error::Io(crate::error::IoError {
                            kind: crate::error::IoErrorKind::OutOfRange,
                            ..
                        })
                    );
                    if !(out_of_range && copy > 0) {
                        first_err = first_err.or(Some(e));
                    }
                }
            }
        }
        Err(first_err.unwrap_or(Error::NoValidSuperblock))
    }

    /// Reads a superblock **into a box**, so the caller's frame holds a pointer rather than 3 KB.
    ///
    /// The on-disk structure is kilobytes wide and `f2fs-core` forbids `unsafe`, so the value has to
    /// exist somewhere: this puts it on the heap and keeps the *only* 3 KB frame inside this function.
    /// A kernel dispatch handler has 12 KB of stack in total, and a `probe_volume` that held the
    /// `Superblock` by value then called `Superblock::read` nested two of these -- which is exactly the
    /// overflow that faulted in `__alloca` on the first real mount.
    ///
    /// # Errors
    /// As [`Self::read`].
    pub fn read_boxed(dev: &dyn BlockDevice) -> Result<alloc::boxed::Box<Self>> {
        Self::read(dev).map(alloc::boxed::Box::new)
    }

    /// Reads and validates one specific superblock copy.
    ///
    /// # Errors
    /// [`Error::NoValidSuperblock`] if the magic is absent, otherwise the
    /// structural failure from [`Superblock::validate`].
    pub fn read_copy(dev: &dyn BlockDevice, copy: u8) -> Result<Self> {
        let mut raw = F2fsSuperBlock::ZERO;
        Self::read_raw_into(dev, u64::from(copy), &mut raw)?;
        let geometry = validate(&raw, dev.block_count())?;
        Ok(Self { raw, copy, geometry })
    }

    /// Reads a raw superblock from the copy stored in `block` (0 or 1).
    ///
    /// Each copy lives [`SUPER_OFFSET`] bytes into its own block, so copy 0 is
    /// block 0 and copy 1 is block 1.
    ///
    /// # Errors
    /// [`Error::NoValidSuperblock`] if the magic is absent.
    pub fn read_raw(dev: &dyn BlockDevice, block: u64) -> Result<F2fsSuperBlock> {
        let mut raw = F2fsSuperBlock::ZERO;
        Self::read_raw_into(dev, block, &mut raw)?;
        Ok(raw)
    }

    /// Reads a raw superblock **into** an existing structure.
    ///
    /// This is what [`Self::read`] and [`Self::read_copy`] use, so that a 3 KB on-disk structure is
    /// never a by-value return on the way to them.  The block itself is already a heap buffer.
    ///
    /// # Errors
    /// As [`Self::read_raw`].
    pub fn read_raw_into(
        dev: &dyn BlockDevice,
        block: u64,
        out: &mut F2fsSuperBlock,
    ) -> Result<()> {
        let mut buf = alloc::vec![0u8; crate::layout::BLK_SIZE];
        dev.read_block(block, &mut buf).map_err(Error::Io)?;
        F2fsSuperBlock::read_into(
            &buf[SUPER_OFFSET..SUPER_OFFSET + F2fsSuperBlock::SIZE],
            out,
        );
        if out.magic != SUPER_MAGIC {
            return Err(Error::NoValidSuperblock);
        }
        Ok(())
    }

    /// Feature bits set that this implementation cannot read correctly.
    #[must_use]
    pub const fn unsupported_features(&self) -> u32 {
        self.geometry.feature & !READ_SUPPORTED_FEATURES
    }

    /// Feature bits set that prevent a safe read-write mount.
    #[must_use]
    pub const fn unwritable_features(&self) -> u32 {
        self.geometry.feature & !WRITE_SUPPORTED_FEATURES
    }

    /// Whether the volume was created read-only (`F2FS_FEATURE_RO`).
    #[must_use]
    pub const fn created_read_only(&self) -> bool {
        self.geometry.feature & crate::layout::FEATURE_RO != 0
    }

    /// The volume label.
    #[must_use]
    pub fn volume_name(&self) -> alloc::string::String {
        crate::decode_volume_name(&self.raw.volume_name)
    }

    /// The volume UUID.
    #[must_use]
    pub const fn uuid(&self) -> [u8; 16] {
        self.raw.uuid
    }

    /// The version string of whoever last wrote the volume (first 252 bytes).
    ///
    /// The last 4 bytes of `version[]` are a timestamp, so they are excluded —
    /// the same `%.252s` truncation `dump.f2fs` uses.
    #[must_use]
    pub fn version(&self) -> alloc::string::String {
        crate::decode_nul_padded_utf8(&self.raw.version[..crate::layout::VERSION_NAME_LEN])
    }

    /// The version string of whoever formatted the volume.
    #[must_use]
    pub fn init_version(&self) -> alloc::string::String {
        crate::decode_nul_padded_utf8(
            &self.raw.init_version[..crate::layout::VERSION_NAME_LEN],
        )
    }

    /// The 4-byte timestamp stored after the version string.
    #[must_use]
    pub fn version_timestamp(&self) -> u32 {
        let off = crate::layout::VERSION_NAME_LEN;
        u32::from_le_bytes(
            self.raw.version[off..off + 4]
                .try_into()
                .expect("VERSION_LEN >= VERSION_NAME_LEN + 4"),
        )
    }

    /// The first path of a multi-device superblock, if any.
    #[must_use]
    pub fn device_path(&self) -> Option<alloc::string::String> {
        let p = &self.raw.devs[0].path;
        if p[0] == 0 {
            return None;
        }
        let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
        Some(crate::decode_nul_padded_utf8(&p[..end]))
    }
}

/// `VERSION_NAME_LEN` is referenced above and lives with the other layout
/// constants.
const _: () = assert!(crate::layout::VERSION_NAME_LEN + 4 == crate::layout::VERSION_LEN);

/// Validates a decoded superblock and derives its geometry.
///
/// # Errors
/// Returns the first structural violation, mirroring `sanity_check_raw_super`.
#[allow(clippy::too_many_lines)]
pub fn validate(sb: &F2fsSuperBlock, device_blocks: u64) -> Result<Geometry> {
    if sb.magic != SUPER_MAGIC {
        return Err(Error::NoValidSuperblock);
    }

    // Optional superblock CRC.  `checksum_offset` must be exactly the offset of
    // the `crc` field, and the CRC is seeded with the magic.
    if sb.feature & crate::layout::FEATURE_SB_CHKSUM != 0 {
        if sb.checksum_offset as usize != SB_CHKSUM_OFFSET {
            return Err(Error::bad_superblock("invalid superblock checksum_offset"));
        }
        let bytes = {
            let mut v = alloc::vec![0u8; F2fsSuperBlock::SIZE];
            sb.write(&mut v);
            v
        };
        if crate::crc32::f2fs_crc32(&bytes[..SB_CHKSUM_OFFSET]) != sb.crc {
            return Err(Error::ChecksumMismatch { what: "superblock" });
        }
    }

    if sb.log_blocksize != crate::layout::BLK_BITS {
        return Err(Error::UnsupportedBlockSize { log_blocksize: sb.log_blocksize });
    }
    if sb.log_blocks_per_seg != 9 {
        return Err(Error::bad_superblock("log_blocks_per_seg must be 9"));
    }
    if sb.log_sectorsize < 9 || sb.log_sectorsize > crate::layout::BLK_BITS {
        return Err(Error::bad_superblock("invalid log_sectorsize"));
    }
    if sb.log_sectors_per_block + sb.log_sectorsize != crate::layout::BLK_BITS {
        return Err(Error::bad_superblock("log_sectors_per_block does not complete a block"));
    }

    let blocks_per_seg = 1u32 << sb.log_blocks_per_seg;

    if sb.segment_count > F2FS_MAX_SEGMENT || sb.segment_count < F2FS_MIN_SEGMENTS {
        return Err(Error::bad_superblock("invalid segment_count"));
    }
    if sb.section_count > sb.segment_count_main
        || sb.section_count < 1
        || sb.segs_per_sec > sb.segment_count
        || sb.segs_per_sec == 0
    {
        return Err(Error::bad_superblock("invalid segment/section count"));
    }
    if sb.segment_count_main != sb.section_count * sb.segs_per_sec {
        return Err(Error::bad_superblock("segment_count_main != section_count * segs_per_sec"));
    }
    if sb.segment_count / sb.segs_per_sec < sb.section_count {
        return Err(Error::bad_superblock("segment_count too small for section_count"));
    }
    if u64::from(sb.segment_count) > sb.block_count >> 9 {
        return Err(Error::bad_superblock("segment_count exceeds block_count"));
    }
    if sb.secs_per_zone > sb.section_count || sb.secs_per_zone == 0 {
        return Err(Error::bad_superblock("invalid secs_per_zone"));
    }
    if sb.extension_count > F2FS_MAX_EXTENSION as u32
        || u32::from(sb.hot_ext_count) > F2FS_MAX_EXTENSION as u32
        || sb.extension_count + u32::from(sb.hot_ext_count) > F2FS_MAX_EXTENSION as u32
    {
        return Err(Error::bad_superblock("corrupted extension count"));
    }

    // `cp_payload` reserves checkpoint blocks; there must remain room for both
    // checkpoint packs plus every persistent current-segment summary.
    let max_payload = blocks_per_seg - F2FS_CP_PACKS - NR_CURSEG_PERSIST_TYPE as u32;
    if sb.cp_payload >= max_payload {
        return Err(Error::bad_superblock("insane cp_payload"));
    }

    if sb.node_ino != 1 || sb.meta_ino != 2 || sb.root_ino != 3 {
        return Err(Error::Corrupt(FsError::CorruptedInode));
    }

    // Multi-device volumes are not supported; refuse rather than misread.
    if sb.devs[0].path[0] != 0 {
        return Err(Error::unsupported("multi-device volumes are not supported"));
    }

    let segment_count_fixed = check_area_boundary(sb)?;

    let sit_segs = sb.segment_count_sit / 2;
    let nat_segs = sb.segment_count_nat / 2;
    if sit_segs == 0 || nat_segs == 0 {
        return Err(Error::bad_superblock("zero-sized SIT or NAT area"));
    }
    let sit_blocks = sit_segs << sb.log_blocks_per_seg;
    let nat_blocks = nat_segs << sb.log_blocks_per_seg;
    let sit_block_count = sb.segment_count_main.div_ceil(SIT_ENTRY_PER_BLOCK as u32);
    if sit_block_count > sit_blocks {
        return Err(Error::Corrupt(FsError::InconsistentSit));
    }
    let max_nid = nat_blocks.saturating_mul(NAT_ENTRY_PER_BLOCK as u32);
    if max_nid <= sb.root_ino {
        return Err(Error::Corrupt(FsError::InconsistentNat));
    }

    // The device must physically hold the main area.
    let main_end = u64::from(sb.main_blkaddr)
        + (u64::from(sb.segment_count_main) << sb.log_blocks_per_seg);
    if main_end > device_blocks {
        return Err(Error::bad_superblock("device is smaller than the main area"));
    }

    Ok(Geometry {
        blocks_per_seg,
        segs_per_sec: sb.segs_per_sec,
        secs_per_zone: sb.secs_per_zone,
        sections: sb.section_count,
        segment_count: sb.segment_count,
        segment_count_ckpt: sb.segment_count_ckpt,
        segment_count_sit: sb.segment_count_sit,
        segment_count_nat: sb.segment_count_nat,
        segment_count_ssa: sb.segment_count_ssa,
        segment_count_main: sb.segment_count_main,
        segment0_blkaddr: sb.segment0_blkaddr,
        cp_blkaddr: sb.cp_blkaddr,
        sit_blkaddr: sb.sit_blkaddr,
        nat_blkaddr: sb.nat_blkaddr,
        ssa_blkaddr: sb.ssa_blkaddr,
        main_blkaddr: sb.main_blkaddr,
        root_ino: sb.root_ino,
        node_ino: sb.node_ino,
        meta_ino: sb.meta_ino,
        sit_blocks,
        nat_blocks,
        sit_block_count,
        max_nid,
        block_count: sb.block_count,
        cp_payload: sb.cp_payload,
        feature: sb.feature,
        segment_count_fixed,
    })
}

/// `sanity_check_area_boundary`: every area must abut the next exactly.
///
/// Returns whether `segment_count` had to be shrunk to fit the main area, which
/// is what the kernel's "Fix alignment" path does.
///
/// # Errors
/// Returns [`Error::bad_superblock`] on a boundary mismatch.
fn check_area_boundary(sb: &F2fsSuperBlock) -> Result<bool> {
    if sb.segment0_blkaddr != sb.cp_blkaddr {
        return Err(Error::bad_superblock("segment0_blkaddr != cp_blkaddr"));
    }
    let step = |segs: u32| u64::from(segs) << sb.log_blocks_per_seg;
    let expect = |start: u32, segs: u32, next: u32, what: &'static str| -> Result<()> {
        if u64::from(start) + step(segs) != u64::from(next) {
            return Err(Error::bad_superblock(what));
        }
        Ok(())
    };
    expect(sb.cp_blkaddr, sb.segment_count_ckpt, sb.sit_blkaddr, "wrong CP boundary")?;
    expect(sb.sit_blkaddr, sb.segment_count_sit, sb.nat_blkaddr, "wrong SIT boundary")?;
    expect(sb.nat_blkaddr, sb.segment_count_nat, sb.ssa_blkaddr, "wrong NAT boundary")?;
    expect(sb.ssa_blkaddr, sb.segment_count_ssa, sb.main_blkaddr, "wrong SSA boundary")?;

    let main_end = u64::from(sb.main_blkaddr)
        + (u64::from(sb.segment_count_main) << sb.log_blocks_per_seg);
    let seg_end =
        u64::from(sb.segment0_blkaddr) + (u64::from(sb.segment_count) << sb.log_blocks_per_seg);
    if main_end > seg_end {
        return Err(Error::bad_superblock("main area extends past segment_count"));
    }
    Ok(main_end < seg_end)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::*;

    /// A superblock with the exact field values read from a real image produced
    /// by `mkfs.f2fs 1.16.0` (128 MiB, `-l f2fsnt`); see `docs/ondisk.md`.
    pub(crate) fn reference_superblock() -> F2fsSuperBlock {
        let mut sb = F2fsSuperBlock::read(&[0u8; F2fsSuperBlock::SIZE]);
        sb.magic = SUPER_MAGIC;
        sb.major_ver = 1;
        sb.minor_ver = 16;
        sb.log_sectorsize = 9;
        sb.log_sectors_per_block = 3;
        sb.log_blocksize = 12;
        sb.log_blocks_per_seg = 9;
        sb.segs_per_sec = 1;
        sb.secs_per_zone = 1;
        sb.checksum_offset = 0;
        sb.block_count = 32768;
        sb.section_count = 56;
        sb.segment_count = 63;
        sb.segment_count_ckpt = 2;
        sb.segment_count_sit = 2;
        sb.segment_count_nat = 2;
        sb.segment_count_ssa = 1;
        sb.segment_count_main = 56;
        sb.segment0_blkaddr = 512;
        sb.cp_blkaddr = 512;
        sb.sit_blkaddr = 1536;
        sb.nat_blkaddr = 2560;
        sb.ssa_blkaddr = 3584;
        sb.main_blkaddr = 4096;
        sb.root_ino = 3;
        sb.node_ino = 1;
        sb.meta_ino = 2;
        for (i, c) in "f2fsnt".encode_utf16().enumerate() {
            sb.volume_name[i] = c;
        }
        sb
    }

    #[test]
    fn accepts_the_reference_superblock() {
        let sb = reference_superblock();
        let g = validate(&sb, 32768).unwrap();
        assert_eq!(g.blocks_per_seg, 512);
        assert_eq!(g.sit_blocks, 512);
        assert_eq!(g.nat_blocks, 512);
        assert_eq!(g.sit_block_count, 2);
        assert_eq!(g.max_nid, 512 * 455);
        assert!(!g.segment_count_fixed);
        assert_eq!(g.segs_to_blocks(2), 1024);
        assert!(g.is_main_addr(4096));
        assert!(!g.is_main_addr(4095));
        assert_eq!(g.segno_of(4096 + 512), 1);
        assert_eq!(g.blkoff_of(4096 + 513), 1);
        assert_eq!(g.main_block(3, 0), 4096 + 3 * 512);
        assert_eq!(g.sit_block_offset(55), 1);
        assert_eq!(g.sit_entry_offset(55), 0);
        assert_eq!(g.sit_block_offset(54), 0);
        assert_eq!(g.nat_block_offset(455), 1);
        assert_eq!(g.nat_entry_offset(455), 0);
        assert!(g.valid_main_segno(55));
        assert!(!g.valid_main_segno(56));
    }

    #[test]
    fn rejects_each_structural_violation() {
        let good = reference_superblock();
        assert!(validate(&good, 32768).is_ok());

        type Case = (&'static str, fn(&mut F2fsSuperBlock));
        let cases: [Case; 12] = [
            ("bad magic", |s| s.magic = 0),
            ("log_blocksize", |s| s.log_blocksize = 11),
            ("log_blocks_per_seg", |s| s.log_blocks_per_seg = 10),
            ("log_sectorsize", |s| s.log_sectorsize = 8),
            ("sectors per block", |s| s.log_sectors_per_block = 2),
            ("segment_count", |s| s.segment_count = 4),
            ("section count", |s| s.section_count = 0),
            ("segment_count_main", |s| s.segment_count_main = 60),
            ("reserved inos", |s| s.root_ino = 4),
            ("cp boundary", |s| s.sit_blkaddr = 1600),
            ("cp_payload", |s| s.cp_payload = 504),
            ("extension count", |s| s.extension_count = 100),
        ];
        for (what, mutate) in cases {
            let mut sb = good;
            mutate(&mut sb);
            assert!(validate(&sb, 32768).is_err(), "expected rejection: {what}");
        }
    }

    #[test]
    fn rejects_a_device_too_small_for_the_main_area() {
        let sb = reference_superblock();
        assert!(validate(&sb, 32768).is_ok());
        assert!(validate(&sb, 5000).is_err());
    }

    #[test]
    fn detects_main_area_alignment_shrink() {
        // segment_count larger than needed: the kernel shrinks it in memory.
        let mut sb = reference_superblock();
        sb.segment_count = 64;
        let g = validate(&sb, 32768).unwrap();
        assert!(g.segment_count_fixed);
    }

    #[test]
    fn refuses_multi_device_volumes() {
        let mut sb = reference_superblock();
        sb.devs[0].path[0] = b'/';
        assert!(matches!(
            validate(&sb, 32768),
            Err(Error::Unsupported { .. })
        ));
    }

    #[test]
    fn superblock_checksum_is_enforced_when_the_feature_is_set() {
        let mut sb = reference_superblock();
        sb.feature = FEATURE_SB_CHKSUM;
        sb.checksum_offset = SB_CHKSUM_OFFSET as u32;
        sb.crc = 0xDEAD_BEEF;
        assert!(matches!(
            validate(&sb, 32768),
            Err(Error::ChecksumMismatch { .. })
        ));
        // Now compute the real CRC and confirm it is accepted.
        let mut bytes = alloc::vec![0u8; F2fsSuperBlock::SIZE];
        sb.write(&mut bytes);
        let crc = crate::crc32::f2fs_crc32(&bytes[..SB_CHKSUM_OFFSET]);
        sb.crc = crc;
        assert!(validate(&sb, 32768).is_ok());
    }

    #[test]
    fn feature_policy_separates_read_and_write_support() {
        let sb = reference_superblock();
        let s = Superblock { raw: sb, copy: 0, geometry: validate(&sb, 32768).unwrap() };
        assert_eq!(s.unsupported_features(), 0);
        assert_eq!(s.unwritable_features(), 0);
        assert!(!s.created_read_only());

        let mut sb2 = reference_superblock();
        sb2.feature = FEATURE_QUOTA_INO;
        let s2 = Superblock { raw: sb2, copy: 0, geometry: validate(&sb2, 32768).unwrap() };
        assert_eq!(s2.unsupported_features(), 0);
        assert_eq!(s2.unwritable_features(), FEATURE_QUOTA_INO);

        let mut sb3 = reference_superblock();
        sb3.feature = FEATURE_ENCRYPT;
        let s3 = Superblock { raw: sb3, copy: 0, geometry: validate(&sb3, 32768).unwrap() };
        assert_eq!(s3.unsupported_features(), FEATURE_ENCRYPT);
    }

    #[test]
    fn version_fields_split_name_and_timestamp() {
        let mut sb = reference_superblock();
        let name = "f2format.exe 1.0.0";
        sb.version[..name.len()].copy_from_slice(name.as_bytes());
        sb.version[VERSION_NAME_LEN..VERSION_NAME_LEN + 4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let s = Superblock { raw: sb, copy: 0, geometry: validate(&sb, 32768).unwrap() };
        assert_eq!(s.version(), name);
        assert_eq!(s.version_timestamp(), 0x1234_5678);
        assert_eq!(s.volume_name(), "f2fsnt");
        assert_eq!(s.device_path(), None);
    }
}
