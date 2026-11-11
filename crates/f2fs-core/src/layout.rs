// SPDX-License-Identifier: GPL-2.0-only
//! The F2FS on-disk format: constants and structure mirrors.
//!
//! Every constant here is either taken verbatim from `include/linux/f2fs_fs.h`
//! or derived from it by the same arithmetic the reference implementation uses,
//! so the Rust and the C agree by construction.  The resulting offsets were then
//! checked against real `mkfs.f2fs` output; see `docs/ondisk.md`.

use crate::pod::on_disk;

// ---------------------------------------------------------------------------
// Block and superblock geometry
// ---------------------------------------------------------------------------

/// `F2FS_BLKSIZE`. F2FS only supports block size == page size; 4096 is what
/// every `mkfs.f2fs` image and every Windows/ReactOS volume uses.
pub const BLK_SIZE: usize = 4096;

/// `log2(F2FS_BLKSIZE)`.
pub const BLK_BITS: u32 = 12;

/// `F2FS_SUPER_OFFSET`: byte offset of a superblock copy inside its block.
pub const SUPER_OFFSET: usize = 1024;

/// `F2FS_SUPER_MAGIC`.
pub const SUPER_MAGIC: u32 = 0xF2F5_2010;

/// `SB_CHKSUM_OFFSET`: offset of the superblock CRC (see `docs/ondisk.md`).
pub const SB_CHKSUM_OFFSET: usize = 3068;

/// `MAX_VOLUME_NAME`, in UTF-16 code units.
pub const MAX_VOLUME_NAME: usize = 512;

/// `F2FS_MAX_EXTENSION`.
pub const F2FS_MAX_EXTENSION: usize = 64;

/// `F2FS_EXTENSION_LEN`.
pub const F2FS_EXTENSION_LEN: usize = 8;

/// `MAX_PATH_LEN`.
pub const MAX_PATH_LEN: usize = 64;

/// `MAX_DEVICES`.
pub const MAX_DEVICES: usize = 8;

/// `F2FS_MAX_QUOTAS`.
pub const F2FS_MAX_QUOTAS: usize = 3;

/// `MAX_STOP_REASON`.
pub const MAX_STOP_REASON: usize = 32;

/// `MAX_F2FS_ERRORS`.
pub const MAX_F2FS_ERRORS: usize = 16;

/// `VERSION_LEN`.
pub const VERSION_LEN: usize = 256;

/// `VERSION_TIMESTAMP_LEN`: trailing bytes of `version[]` used as a timestamp.
pub const VERSION_TIMESTAMP_LEN: usize = 4;

/// `VERSION_NAME_LEN`: usable length of a version string in `version[]`.
pub const VERSION_NAME_LEN: usize = VERSION_LEN - VERSION_TIMESTAMP_LEN;

/// `MAX_ACTIVE_LOGS`.
pub const MAX_ACTIVE_LOGS: usize = 16;

/// `MAX_ACTIVE_NODE_LOGS`.
pub const MAX_ACTIVE_NODE_LOGS: usize = 8;

/// `MAX_ACTIVE_DATA_LOGS`.
pub const MAX_ACTIVE_DATA_LOGS: usize = 8;

/// `F2FS_CP_PACKS`: number of checkpoint packs.
pub const F2FS_CP_PACKS: u32 = 2;

/// Number of `CURSEG_*` data log types: hot, warm, cold.
pub const NR_CURSEG_DATA_TYPE: usize = 3;

/// Number of `CURSEG_*` node log types: hot, warm, cold.
pub const NR_CURSEG_NODE_TYPE: usize = 3;

/// Total number of current-segment log types.
pub const NR_CURSEG_TYPE: usize = NR_CURSEG_DATA_TYPE + NR_CURSEG_NODE_TYPE;

// ---------------------------------------------------------------------------
// Superblock feature bits (`F2FS_FEATURE_*`)
// ---------------------------------------------------------------------------

/// `F2FS_FEATURE_ENCRYPT`.
pub const FEATURE_ENCRYPT: u32 = 0x0000_0001;
/// `F2FS_FEATURE_BLKZONED`.
pub const FEATURE_BLKZONED: u32 = 0x0000_0002;
/// `F2FS_FEATURE_ATOMIC_WRITE`.
pub const FEATURE_ATOMIC_WRITE: u32 = 0x0000_0004;
/// `F2FS_FEATURE_EXTRA_ATTR`.
pub const FEATURE_EXTRA_ATTR: u32 = 0x0000_0008;
/// `F2FS_FEATURE_PRJQUOTA`.
pub const FEATURE_PRJQUOTA: u32 = 0x0000_0010;
/// `F2FS_FEATURE_INODE_CHKSUM`.
pub const FEATURE_INODE_CHKSUM: u32 = 0x0000_0020;
/// `F2FS_FEATURE_FLEXIBLE_INLINE_XATTR`.
pub const FEATURE_FLEXIBLE_INLINE_XATTR: u32 = 0x0000_0040;
/// `F2FS_FEATURE_QUOTA_INO`.
pub const FEATURE_QUOTA_INO: u32 = 0x0000_0080;
/// `F2FS_FEATURE_INODE_CRTIME`.
pub const FEATURE_INODE_CRTIME: u32 = 0x0000_0100;
/// `F2FS_FEATURE_LOST_FOUND`.
pub const FEATURE_LOST_FOUND: u32 = 0x0000_0200;
/// `F2FS_FEATURE_VERITY`.
pub const FEATURE_VERITY: u32 = 0x0000_0400;
/// `F2FS_FEATURE_SB_CHKSUM`.
pub const FEATURE_SB_CHKSUM: u32 = 0x0000_0800;
/// `F2FS_FEATURE_CASEFOLD`.
pub const FEATURE_CASEFOLD: u32 = 0x0000_1000;
/// `F2FS_FEATURE_COMPRESSION`.
pub const FEATURE_COMPRESSION: u32 = 0x0000_2000;
/// `F2FS_FEATURE_RO` (the volume was created read-only).
pub const FEATURE_RO: u32 = 0x0000_4000;
/// `F2FS_FEATURE_DEVICE_ALIAS`.
pub const FEATURE_DEVICE_ALIAS: u32 = 0x0000_8000;
/// `F2FS_FEATURE_PACKED_SSA`.
pub const FEATURE_PACKED_SSA: u32 = 0x0001_0000;

/// The `F2FS_FEATURE_*` names as `mkfs.f2fs -O` spells them, with the bit each sets.
///
/// Verified rather than guessed: every entry here was produced by formatting a
/// 64 MiB image with `mkfs.f2fs -f -O <name>` and reading the mask back with
/// `dump.f2fs -d 1`, which prints the canonical name too.  The bits also have to be
/// set by a *predecessor* feature, and those combinations are recorded below:
/// `inode_crtime`, `inode_checksum`, `flexible_inline_xattr` and `compression` are
/// only accepted alongside `extra_attr`.
///
/// `blkzoned` is absent: it needs a zoned block device, which a plain file is not, so
/// its spelling could not be confirmed here.  So are `atomic_write`, `project_quota`,
/// `quota_ino`, `readonly`, `device_alias` and `packed_ssa`, which `mkfs.f2fs` in this
/// version refuses to set on their own -- a tool that cannot name a feature should say
/// so rather than invent a spelling for it.
pub const FEATURE_NAMES: &[(&str, u32)] = &[
    ("encrypt", FEATURE_ENCRYPT),
    ("extra_attr", FEATURE_EXTRA_ATTR),
    ("inode_checksum", FEATURE_INODE_CHKSUM),
    ("flexible_inline_xattr", FEATURE_FLEXIBLE_INLINE_XATTR),
    ("casefold_encoding", FEATURE_CASEFOLD),
    ("inode_crtime", FEATURE_INODE_CRTIME),
    ("lost_found", FEATURE_LOST_FOUND),
    ("verity", FEATURE_VERITY),
    ("sb_checksum", FEATURE_SB_CHKSUM),
    ("compression", FEATURE_COMPRESSION),
];

/// The feature bit for a name from [`FEATURE_NAMES`], if it names one.
#[must_use]
pub fn feature_bit(name: &str) -> Option<u32> {
    FEATURE_NAMES
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, bit)| *bit)
}

/// A comma-separated name for a feature mask, for diagnostics.
#[must_use]
pub fn feature_list(mask: u32) -> alloc::string::String {
    use alloc::string::String;
    let mut out = String::new();
    for (name, bit) in FEATURE_NAMES {
        if mask & bit != 0 {
            if !out.is_empty() {
                out.push(',');
            }
            out.push_str(name);
        }
    }
    let known: u32 = FEATURE_NAMES.iter().map(|(_, b)| *b).fold(0, |a, b| a | b);
    if mask & !known != 0 {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&alloc::format!("unknown:{:#x}", mask & !known));
    }
    if out.is_empty() {
        out.push_str("none");
    }
    out
}

/// `F2FS_MIN_SEGMENTS`: the smallest legal `segment_count`.
pub const F2FS_MIN_SEGMENTS: u32 = 9;

/// `F2FS_MIN_META_SEGMENTS`: the smallest legal metadata-segment total
/// (`SB + 2*(CP + SIT + NAT) + SSA`).
pub const F2FS_MIN_META_SEGMENTS: u32 = 8;

/// `NR_CURSEG_PERSIST_TYPE`: current-segment logs that survive a checkpoint.
pub const NR_CURSEG_PERSIST_TYPE: usize = NR_CURSEG_DATA_TYPE + NR_CURSEG_NODE_TYPE;

/// Feature bits this implementation can *read correctly*.
///
/// Anything outside this mask changes how the filesystem is interpreted, so a
/// volume carrying an unknown bit is refused rather than misread.  The excluded
/// bits are excluded for concrete reasons:
///
/// * `ENCRYPT` / `CASEFOLD` — names on disk are ciphertext or casefolded, so a
///   byte-exact lookup cannot work without the key or the Unicode tables.
/// * `COMPRESSION` — block pointers can be `COMPRESS_ADDR` cluster heads.
/// * `BLKZONED` — zones impose a different allocation discipline.
/// * `PACKED_SSA` — changes summary-block entry sizing.
/// * `ATOMIC_WRITE`, `PRJQUOTA`, `VERITY`, `DEVICE_ALIAS` — need subsystems we
///   do not implement.
pub const READ_SUPPORTED_FEATURES: u32 = FEATURE_EXTRA_ATTR
    | FEATURE_FLEXIBLE_INLINE_XATTR
    | FEATURE_INODE_CHKSUM
    | FEATURE_INODE_CRTIME
    | FEATURE_LOST_FOUND
    | FEATURE_SB_CHKSUM
    | FEATURE_RO
    | FEATURE_QUOTA_INO;

/// Feature bits this implementation can *write* without silently corrupting the
/// volume.  Quota inodes are readable, but quota accounting is not maintained,
/// so a quota volume is forced read-only.
pub const WRITE_SUPPORTED_FEATURES: u32 = READ_SUPPORTED_FEATURES & !FEATURE_QUOTA_INO;

// ---------------------------------------------------------------------------
// Checkpoint flags and checksum offsets
// ---------------------------------------------------------------------------

/// `CP_UMOUNT_FLAG`: the volume was cleanly unmounted.
pub const CP_UMOUNT_FLAG: u32 = 0x0000_0001;
/// `CP_ORPHAN_PRESENT_FLAG`.
pub const CP_ORPHAN_PRESENT_FLAG: u32 = 0x0000_0002;
/// `CP_COMPACT_SUM_FLAG`.
pub const CP_COMPACT_SUM_FLAG: u32 = 0x0000_0004;
/// `CP_ERROR_FLAG`.
pub const CP_ERROR_FLAG: u32 = 0x0000_0008;
/// `CP_FSCK_FLAG`.
pub const CP_FSCK_FLAG: u32 = 0x0000_0010;
/// `CP_FASTBOOT_FLAG`.
pub const CP_FASTBOOT_FLAG: u32 = 0x0000_0020;
/// `CP_CRC_RECOVERY_FLAG`.
pub const CP_CRC_RECOVERY_FLAG: u32 = 0x0000_0040;
/// `CP_NAT_BITS_FLAG`: the checkpoint carries a NAT integrity bitmap.
pub const CP_NAT_BITS_FLAG: u32 = 0x0000_0080;
/// `CP_TRIMMED_FLAG`.
pub const CP_TRIMMED_FLAG: u32 = 0x0000_0100;
/// `CP_NOCRC_RECOVERY_FLAG`.
pub const CP_NOCRC_RECOVERY_FLAG: u32 = 0x0000_0200;
/// `CP_LARGE_NAT_BITMAP_FLAG`: swaps the SIT/NAT version-bitmap order.
pub const CP_LARGE_NAT_BITMAP_FLAG: u32 = 0x0000_0400;
/// `CP_QUOTA_NEED_FSCK_FLAG`.
pub const CP_QUOTA_NEED_FSCK_FLAG: u32 = 0x0000_0800;
/// `CP_DISABLED_FLAG`.
pub const CP_DISABLED_FLAG: u32 = 0x0000_1000;
/// `CP_DISABLED_QUICK_FLAG`.
pub const CP_DISABLED_QUICK_FLAG: u32 = 0x0000_2000;
/// `CP_RESIZEFS_FLAG`.
pub const CP_RESIZEFS_FLAG: u32 = 0x0000_4000;

/// `CP_CHKSUM_OFFSET`: default checkpoint CRC location.
pub const CP_CHKSUM_OFFSET: usize = BLK_SIZE - 4;

/// `CP_MIN_CHKSUM_OFFSET` == `offsetof(struct f2fs_checkpoint, sit_nat_version_bitmap)`.
pub const CP_MIN_CHKSUM_OFFSET: usize = 192;

// ---------------------------------------------------------------------------
// Node id constants
// ---------------------------------------------------------------------------

/// `NULL_ADDR`: the block pointer value meaning "no block".
pub const NULL_ADDR: u32 = 0;

/// `NEW_ADDR`: the block pointer value meaning "allocated but not yet written".
pub const NEW_ADDR: u32 = u32::MAX;

/// `COMPRESS_ADDR`: marks a compressed cluster head.
pub const COMPRESS_ADDR: u32 = u32::MAX - 1;

/// Number of reserved node ids (`0`, node, meta).
pub const F2FS_RESERVED_NODE_NUM: u32 = 3;

// ---------------------------------------------------------------------------
// NAT / SIT geometry
// ---------------------------------------------------------------------------

/// `sizeof(struct f2fs_nat_entry)`.
pub const NAT_ENTRY_SIZE: usize = 9;

/// `NAT_ENTRY_PER_BLOCK`.
pub const NAT_ENTRY_PER_BLOCK: usize = BLK_SIZE / NAT_ENTRY_SIZE;

/// `SIT_VBLOCK_MAP_SIZE`.
pub const SIT_VBLOCK_MAP_SIZE: usize = 64;

/// `sizeof(struct f2fs_sit_entry)`.
pub const SIT_ENTRY_SIZE: usize = 2 + SIT_VBLOCK_MAP_SIZE + 8;

/// `SIT_ENTRY_PER_BLOCK`.
pub const SIT_ENTRY_PER_BLOCK: usize = BLK_SIZE / SIT_ENTRY_SIZE;

/// `SIT_VBLOCKS_SHIFT`.
pub const SIT_VBLOCKS_SHIFT: u32 = 10;

/// `SIT_VBLOCKS_MASK`.
pub const SIT_VBLOCKS_MASK: u16 = (1 << SIT_VBLOCKS_SHIFT) - 1;

/// `F2FS_MAX_SEGMENT`.
pub const F2FS_MAX_SEGMENT: u32 = (16 * 1024 * 1024) / 2;

// ---------------------------------------------------------------------------
// Segment-summary (SSA) geometry
// ---------------------------------------------------------------------------

/// `ENTRIES_IN_SUM`: summary entries per summary block.
pub const ENTRIES_IN_SUM: usize = BLK_SIZE / 8;

/// `sizeof(struct f2fs_summary)`.
pub const SUMMARY_SIZE: usize = 7;

/// `sizeof(struct summary_footer)`.
pub const SUM_FOOTER_SIZE: usize = 5;

/// `SUM_ENTRIES_SIZE`.
pub const SUM_ENTRIES_SIZE: usize = SUMMARY_SIZE * ENTRIES_IN_SUM;

/// Offset of the summary journal inside a summary block.
pub const SUM_JOURNAL_OFF: usize = SUM_ENTRIES_SIZE;

/// `SUM_JOURNAL_SIZE`.
pub const SUM_JOURNAL_SIZE: usize = BLK_SIZE - SUM_FOOTER_SIZE - SUM_ENTRIES_SIZE;

/// Offset of the summary footer inside a summary block.
pub const SUM_FOOTER_OFF: usize = BLK_SIZE - SUM_FOOTER_SIZE;

/// `sizeof(struct nat_journal_entry)`.
pub const NAT_JOURNAL_ENTRY_SIZE: usize = 4 + NAT_ENTRY_SIZE;

/// `sizeof(struct sit_journal_entry)`.
pub const SIT_JOURNAL_ENTRY_SIZE: usize = 4 + SIT_ENTRY_SIZE;

/// `NAT_JOURNAL_ENTRIES`.
pub const NAT_JOURNAL_ENTRIES: usize =
    (SUM_JOURNAL_SIZE - 2) / NAT_JOURNAL_ENTRY_SIZE;

/// `SIT_JOURNAL_ENTRIES`.
pub const SIT_JOURNAL_ENTRIES: usize =
    (SUM_JOURNAL_SIZE - 2) / SIT_JOURNAL_ENTRY_SIZE;

/// `SUM_TYPE_DATA`.
pub const SUM_TYPE_DATA: u8 = 0;

/// `SUM_TYPE_NODE`.
pub const SUM_TYPE_NODE: u8 = 1;

/// `F2FS_ORPHANS_PER_BLOCK`.
pub const F2FS_ORPHANS_PER_BLOCK: usize = (BLK_SIZE - 4 * 4) / 4;

/// `GET_ORPHAN_BLOCKS(n)`: how many orphan blocks `n` inodes occupy.
///
/// Zero entries need zero blocks -- a checkpoint with nothing to replay should not reserve an
/// orphan area, because the space between the checkpoint and the summaries is otherwise payload.
#[must_use]
pub const fn orphan_blocks_for(entries: u32) -> u32 {
    if entries == 0 {
        return 0;
    }
    entries.div_ceil(F2FS_ORPHANS_PER_BLOCK as u32)
}

// ---------------------------------------------------------------------------
// Inode / node geometry
// ---------------------------------------------------------------------------

/// `OFFSET_OF_END_OF_I_EXT`: where the block-pointer union starts.
pub const OFFSET_OF_END_OF_I_EXT: usize = 360;

/// `SIZE_OF_I_NID`.
pub const SIZE_OF_I_NID: usize = 20;

/// `sizeof(struct node_footer)`.
pub const NODE_FOOTER_SIZE: usize = 24;

/// Bytes of a node block preceding its footer.
pub const NODE_BODY_SIZE: usize = BLK_SIZE - NODE_FOOTER_SIZE;

/// `DEF_ADDRS_PER_INODE`: block pointers in an inode (before extra attrs).
pub const DEF_ADDRS_PER_INODE: usize =
    (BLK_SIZE - OFFSET_OF_END_OF_I_EXT - SIZE_OF_I_NID - NODE_FOOTER_SIZE) / 4;

/// `DEF_NIDS_PER_INODE`.
pub const DEF_NIDS_PER_INODE: usize = 5;

/// `DEF_ADDRS_PER_BLOCK`: block pointers in a direct node block.
pub const DEF_ADDRS_PER_BLOCK: usize = (BLK_SIZE - NODE_FOOTER_SIZE) / 4;

/// `NIDS_PER_BLOCK`: node ids in an indirect node block.
pub const NIDS_PER_BLOCK: usize = (BLK_SIZE - NODE_FOOTER_SIZE) / 4;

/// `NODE_DIR1_BLOCK`: sentinel index selecting `i_nid[0]`.
pub const NODE_DIR1_BLOCK: u32 = DEF_ADDRS_PER_INODE as u32 + 1;
/// `NODE_DIR2_BLOCK`: sentinel index selecting `i_nid[1]`.
pub const NODE_DIR2_BLOCK: u32 = DEF_ADDRS_PER_INODE as u32 + 2;
/// `NODE_IND1_BLOCK`: sentinel index selecting `i_nid[2]`.
pub const NODE_IND1_BLOCK: u32 = DEF_ADDRS_PER_INODE as u32 + 3;
/// `NODE_IND2_BLOCK`: sentinel index selecting `i_nid[3]`.
pub const NODE_IND2_BLOCK: u32 = DEF_ADDRS_PER_INODE as u32 + 4;
/// `NODE_DIND_BLOCK`: sentinel index selecting `i_nid[4]`.
pub const NODE_DIND_BLOCK: u32 = DEF_ADDRS_PER_INODE as u32 + 5;

/// `F2FS_NAME_LEN`.
pub const F2FS_NAME_LEN: usize = 255;

/// `DEFAULT_INLINE_XATTR_ADDRS`.
pub const DEFAULT_INLINE_XATTR_ADDRS: usize = 50;

/// `DEF_INLINE_RESERVED_SIZE`.
pub const DEF_INLINE_RESERVED_SIZE: usize = 1;

/// `F2FS_TOTAL_EXTRA_ATTR_SIZE`.
pub const F2FS_TOTAL_EXTRA_ATTR_SIZE: usize = 36;

/// `F2FS_MIN_EXTRA_ATTR_SIZE`.
pub const F2FS_MIN_EXTRA_ATTR_SIZE: usize = 4;

/// `OFFSET_BIT_SHIFT`: the node footer flag field's low bits hold an offset.
pub const OFFSET_BIT_SHIFT: u32 = 3;

/// `OFFSET_BIT_MASK`.
pub const OFFSET_BIT_MASK: u32 = (1 << OFFSET_BIT_SHIFT) - 1;

/// `COLD_BIT_SHIFT`.
pub const COLD_BIT_SHIFT: u32 = 0;
/// `FSYNC_BIT_SHIFT`.
pub const FSYNC_BIT_SHIFT: u32 = 1;
/// `DENT_BIT_SHIFT`.
pub const DENT_BIT_SHIFT: u32 = 2;

// `i_inline` bits
/// `F2FS_INLINE_XATTR`.
pub const INLINE_XATTR: u8 = 0x01;
/// `F2FS_INLINE_DATA`.
pub const INLINE_DATA: u8 = 0x02;
/// `F2FS_INLINE_DENTRY`.
pub const INLINE_DENTRY: u8 = 0x04;
/// `F2FS_DATA_EXIST`.
pub const DATA_EXIST: u8 = 0x08;
/// `F2FS_INLINE_DOTS` (obsolete).
pub const INLINE_DOTS: u8 = 0x10;
/// `F2FS_EXTRA_ATTR`.
pub const EXTRA_ATTR: u8 = 0x20;
/// `F2FS_PIN_FILE`.
pub const PIN_FILE: u8 = 0x40;
/// `F2FS_COMPRESS_RELEASED`.
pub const COMPRESS_RELEASED: u8 = 0x80;

// ---------------------------------------------------------------------------
// `i_flags` bits
// ---------------------------------------------------------------------------
//
// F2FS reuses the uapi `FS_*_FL` values and maps its `F2FS_*_FL` names onto them
// one-for-one in `f2fs_fileattr_get()` / `f2fs_fileattr_set()`
// (`fs/f2fs/file.c`), so the numbers below are the stable
// `include/uapi/linux/fs.h` ones rather than F2FS-private choices.

/// `F2FS_COMPR_FL` (`FS_COMPR_FL`): the file is compressed.
pub const F2FS_COMPR_FL: u32 = 0x0000_0004;
/// `F2FS_SYNC_FL` (`FS_SYNC_FL`): synchronous writes.
pub const F2FS_SYNC_FL: u32 = 0x0000_0008;
/// `F2FS_IMMUTABLE_FL` (`FS_IMMUTABLE_FL`): the inode cannot be modified.
pub const F2FS_IMMUTABLE_FL: u32 = 0x0000_0010;
/// `F2FS_APPEND_FL` (`FS_APPEND_FL`): writes may only extend the file.
pub const F2FS_APPEND_FL: u32 = 0x0000_0020;
/// `F2FS_NODUMP_FL` (`FS_NODUMP_FL`): excluded from dumps.
pub const F2FS_NODUMP_FL: u32 = 0x0000_0040;
/// `F2FS_NOATIME_FL` (`FS_NOATIME_FL`): do not update `i_atime`.
pub const F2FS_NOATIME_FL: u32 = 0x0000_0080;
/// `F2FS_NOCOMP_FL` (`FS_NOCOMP_FL`): compression explicitly disabled.
pub const F2FS_NOCOMP_FL: u32 = 0x0000_0400;
/// `F2FS_ENCRYPT_FL` (`FS_ENCRYPT_FL`).
pub const F2FS_ENCRYPT_FL: u32 = 0x0000_0800;
/// `F2FS_INDEX_FL` (`FS_INDEX_FL`): hashed directory index.
pub const F2FS_INDEX_FL: u32 = 0x0000_1000;
/// `F2FS_DIRSYNC_FL` (`FS_DIRSYNC_FL`): synchronous directory updates.
pub const F2FS_DIRSYNC_FL: u32 = 0x0001_0000;
/// `F2FS_VERITY_FL` (`FS_VERITY_FL`).
pub const F2FS_VERITY_FL: u32 = 0x0010_0000;
/// `F2FS_INLINE_DATA_FL` (`FS_INLINE_DATA_FL`): content is in the inode.
pub const F2FS_INLINE_DATA_FL: u32 = 0x1000_0000;
/// `F2FS_PROJINHERIT_FL` (`FS_PROJINHERIT_FL`): project id is inherited.
pub const F2FS_PROJINHERIT_FL: u32 = 0x2000_0000;
/// `F2FS_CASEFOLD_FL` (`FS_CASEFOLD_FL`): the directory is casefolded.
pub const F2FS_CASEFOLD_FL: u32 = 0x4000_0000;

// ---------------------------------------------------------------------------
// Directory geometry
// ---------------------------------------------------------------------------

/// `SIZE_OF_DIR_ENTRY`.
pub const SIZE_OF_DIR_ENTRY: usize = 11;

/// `F2FS_SLOT_LEN`.
pub const F2FS_SLOT_LEN: usize = 8;

/// `F2FS_SLOT_LEN_BITS`.
pub const F2FS_SLOT_LEN_BITS: u32 = 3;

/// `NR_DENTRY_IN_BLOCK`.
pub const NR_DENTRY_IN_BLOCK: usize =
    (8 * BLK_SIZE) / ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * 8 + 1);

/// `SIZE_OF_DENTRY_BITMAP`.
pub const SIZE_OF_DENTRY_BITMAP: usize = NR_DENTRY_IN_BLOCK.div_ceil(8);

/// `SIZE_OF_RESERVED`.
pub const SIZE_OF_RESERVED: usize = BLK_SIZE
    - ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * NR_DENTRY_IN_BLOCK + SIZE_OF_DENTRY_BITMAP);

/// Offset of the `dentry[]` array inside a dentry block.
pub const DENTRY_OFF: usize = SIZE_OF_DENTRY_BITMAP + SIZE_OF_RESERVED;

/// Offset of the `filename[]` array inside a dentry block.
pub const FILENAME_OFF: usize = DENTRY_OFF + NR_DENTRY_IN_BLOCK * SIZE_OF_DIR_ENTRY;

/// `MIN_INLINE_DENTRY_SIZE`.
pub const MIN_INLINE_DENTRY_SIZE: usize = 40;

/// `MAX_DIR_HASH_DEPTH`.
pub const MAX_DIR_HASH_DEPTH: u32 = 63;

/// `MAX_DIR_BUCKETS`.
pub const MAX_DIR_BUCKETS: u32 = 1 << ((MAX_DIR_HASH_DEPTH / 2) - 1);

/// `F2FS_DOT_HASH`.
pub const F2FS_DOT_HASH: u32 = 0;

/// `F2FS_HASH_COL_BIT`.
pub const F2FS_HASH_COL_BIT: u64 = 1 << 63;

/// `XATTR_NODE_OFFSET`: marks the xattr node's `ofs_in_node`.
pub const XATTR_NODE_OFFSET: u32 = (u32::MAX << OFFSET_BIT_SHIFT) >> OFFSET_BIT_SHIFT;

/// `GET_DENTRY_SLOTS`: slots a name of `len` bytes occupies.
#[must_use]
pub const fn dentry_slots(len: usize) -> usize {
    (len + F2FS_SLOT_LEN - 1) >> F2FS_SLOT_LEN_BITS
}

// ---------------------------------------------------------------------------
// Structure mirrors
// ---------------------------------------------------------------------------

on_disk! {
    /// `struct f2fs_device`.
    pub struct F2fsDevice {
        path: [u8; MAX_PATH_LEN],
        total_segments: u32,
    }
}

on_disk! {
    /// `struct f2fs_super_block`.
    ///
    /// Serialised size is 3072, which is why `SB_CHKSUM_OFFSET` is 3068 and why
    /// a superblock copy fits inside one 4096 byte block at offset 1024.
    pub struct F2fsSuperBlock {
        magic: u32,
        major_ver: u16,
        minor_ver: u16,
        log_sectorsize: u32,
        log_sectors_per_block: u32,
        log_blocksize: u32,
        log_blocks_per_seg: u32,
        segs_per_sec: u32,
        secs_per_zone: u32,
        checksum_offset: u32,
        block_count: u64,
        section_count: u32,
        segment_count: u32,
        segment_count_ckpt: u32,
        segment_count_sit: u32,
        segment_count_nat: u32,
        segment_count_ssa: u32,
        segment_count_main: u32,
        segment0_blkaddr: u32,
        cp_blkaddr: u32,
        sit_blkaddr: u32,
        nat_blkaddr: u32,
        ssa_blkaddr: u32,
        main_blkaddr: u32,
        root_ino: u32,
        node_ino: u32,
        meta_ino: u32,
        uuid: [u8; 16],
        volume_name: [u16; MAX_VOLUME_NAME],
        extension_count: u32,
        extension_list: [[u8; F2FS_EXTENSION_LEN]; F2FS_MAX_EXTENSION],
        cp_payload: u32,
        version: [u8; VERSION_LEN],
        init_version: [u8; VERSION_LEN],
        feature: u32,
        encryption_level: u8,
        encrypt_pw_salt: [u8; 16],
        devs: [F2fsDevice; MAX_DEVICES],
        qf_ino: [u32; F2FS_MAX_QUOTAS],
        hot_ext_count: u8,
        s_encoding: u16,
        s_encoding_flags: u16,
        s_stop_reason: [u8; MAX_STOP_REASON],
        s_errors: [u8; MAX_F2FS_ERRORS],
        reserved: [u8; 258],
        crc: u32,
    }
}

on_disk! {
    /// `struct f2fs_checkpoint`, excluding the flexible `sit_nat_version_bitmap`.
    ///
    /// `SIZE` is exactly `CP_MIN_CHKSUM_OFFSET` (192).
    pub struct F2fsCheckpoint {
        checkpoint_ver: u64,
        user_block_count: u64,
        valid_block_count: u64,
        rsvd_segment_count: u32,
        overprov_segment_count: u32,
        free_segment_count: u32,
        cur_node_segno: [u32; MAX_ACTIVE_NODE_LOGS],
        cur_node_blkoff: [u16; MAX_ACTIVE_NODE_LOGS],
        cur_data_segno: [u32; MAX_ACTIVE_DATA_LOGS],
        cur_data_blkoff: [u16; MAX_ACTIVE_DATA_LOGS],
        ckpt_flags: u32,
        cp_pack_total_block_count: u32,
        cp_pack_start_sum: u32,
        valid_node_count: u32,
        valid_inode_count: u32,
        next_free_nid: u32,
        sit_ver_bitmap_bytesize: u32,
        nat_ver_bitmap_bytesize: u32,
        checksum_offset: u32,
        elapsed_time: u64,
        alloc_type: [u8; MAX_ACTIVE_LOGS],
    }
}

on_disk! {
    /// `struct f2fs_nat_entry`.
    pub struct F2fsNatEntry {
        version: u8,
        ino: u32,
        block_addr: u32,
    }
}

on_disk! {
    /// `struct f2fs_sit_entry`.
    pub struct F2fsSitEntry {
        vblocks: u16,
        valid_map: [u8; SIT_VBLOCK_MAP_SIZE],
        mtime: u64,
    }
}

on_disk! {
    /// `struct f2fs_summary` (the union's named-struct variant).
    ///
    /// For a data block, `nid` is the parent node and `version`/`ofs_in_node`
    /// locate the pointer inside it.  For a node block the trailing three bytes
    /// are reserved, so they are only read when the entry type says data.
    pub struct F2fsSummary {
        nid: u32,
        version: u8,
        ofs_in_node: u16,
    }
}

on_disk! {
    /// `struct summary_footer`.
    pub struct SummaryFooter {
        entry_type: u8,
        check_sum: u32,
    }
}

on_disk! {
    /// `struct nat_journal_entry`.
    pub struct NatJournalEntry {
        nid: u32,
        ne: F2fsNatEntry,
    }
}

on_disk! {
    /// `struct sit_journal_entry`.
    pub struct SitJournalEntry {
        segno: u32,
        se: F2fsSitEntry,
    }
}

on_disk! {
    /// `struct f2fs_extra_info`.
    pub struct F2fsExtraInfo {
        kbytes_written: u64,
    }
}

on_disk! {
    /// `struct node_footer`.
    pub struct NodeFooter {
        nid: u32,
        ino: u32,
        flag: u32,
        cp_ver: u64,
        next_blkaddr: u32,
    }
}

on_disk! {
    /// `struct f2fs_extent`: the cached largest extent in an inode.
    pub struct F2fsExtent {
        fofs: u32,
        blk: u32,
        len: u32,
    }
}

on_disk! {
    /// `struct f2fs_inode`.
    ///
    /// The C union at [`OFFSET_OF_END_OF_I_EXT`] is represented by its largest
    /// member, `i_addr`.  Extra inode attributes and inline xattrs share those
    /// bytes; see [`F2fsInode::extra_isize_units`] and
    /// [`F2fsInode::inline_xattr_addrs`] for where each lives.
    pub struct F2fsInode {
        i_mode: u16,
        i_advise: u8,
        i_inline: u8,
        i_uid: u32,
        i_gid: u32,
        i_links: u32,
        i_size: u64,
        i_blocks: u64,
        i_atime: u64,
        i_ctime: u64,
        i_mtime: u64,
        i_atime_nsec: u32,
        i_ctime_nsec: u32,
        i_mtime_nsec: u32,
        i_generation: u32,
        i_current_depth: u32,
        i_xattr_nid: u32,
        i_flags: u32,
        i_pino: u32,
        i_namelen: u32,
        i_name: [u8; F2FS_NAME_LEN],
        i_dir_level: u8,
        i_ext: F2fsExtent,
        i_addr: [u32; DEF_ADDRS_PER_INODE],
        i_nid: [u32; DEF_NIDS_PER_INODE],
    }
}

on_disk! {
    /// `struct f2fs_node`: a node block body plus its footer.
    pub struct F2fsNode {
        body: [u8; NODE_BODY_SIZE],
        footer: NodeFooter,
    }
}

on_disk! {
    /// `struct f2fs_dir_entry`.
    pub struct F2fsDirEntry {
        hash_code: u32,
        ino: u32,
        name_len: u16,
        file_type: u8,
    }
}

on_disk! {
    /// `struct f2fs_orphan_block`: the inodes that were unlinked but not yet freed.
    ///
    /// A delete whose inode is still open (or a rename that replaced an open file) is recorded
    /// here instead of being freed immediately; the next mount replays the list.  `ino` is the
    /// array, and the tail is [`OrphanBlockTail`]'s fields.
    pub struct F2fsOrphanBlock {
        ino: [u32; F2FS_ORPHANS_PER_BLOCK],
        reserved: u32,
        blk_addr: u16,
        blk_count: u16,
        entry_count: u32,
        check_sum: u32,
    }
}

impl F2fsOrphanBlock {
    /// The inode numbers this block holds, bounded by `entry_count`.
    #[must_use]
    pub fn inodes(&self) -> &[u32] {
        let n = (self.entry_count as usize).min(F2FS_ORPHANS_PER_BLOCK);
        &self.ino[..n]
    }
}

on_disk! {
    /// The tail of `struct f2fs_orphan_block`.
    pub struct OrphanBlockTail {
        reserved: u32,
        blk_addr: u16,
        blk_count: u16,
        entry_count: u32,
        check_sum: u32,
    }
}

// ---------------------------------------------------------------------------
// Helper accessors
// ---------------------------------------------------------------------------

impl F2fsSitEntry {
    /// `GET_SIT_VBLOCKS`: the valid block count for the segment.
    #[must_use]
    pub const fn valid_blocks(&self) -> u16 {
        self.vblocks & SIT_VBLOCKS_MASK
    }

    /// `GET_SIT_TYPE`: the `CURSEG_*` allocation type.
    #[must_use]
    pub const fn alloc_type(&self) -> u16 {
        (self.vblocks & !SIT_VBLOCKS_MASK) >> SIT_VBLOCKS_SHIFT
    }

    /// Whether block `off` inside the segment is valid.
    #[must_use]
    pub fn is_valid_block(&self, off: usize) -> bool {
        crate::bit::test_bit_msb(off, &self.valid_map)
    }
}

impl NodeFooter {
    /// `ofs_of_node`: the offset packed into the flag field's low bits.
    #[must_use]
    pub const fn ofs(&self) -> u32 {
        self.flag >> OFFSET_BIT_SHIFT
    }

    /// Whether the `DENT` mark is set.
    #[must_use]
    pub const fn is_dent(&self) -> bool {
        (self.flag >> DENT_BIT_SHIFT) & 1 == 1
    }

    /// Whether the `COLD` mark is set.
    #[must_use]
    pub const fn is_cold(&self) -> bool {
        (self.flag >> COLD_BIT_SHIFT) & 1 == 1
    }

    /// Whether the `FSYNC` mark is set.
    #[must_use]
    pub const fn is_fsync(&self) -> bool {
        (self.flag >> FSYNC_BIT_SHIFT) & 1 == 1
    }

    /// `IS_INODE`: the reference test is `footer.nid == footer.ino`.
    #[must_use]
    pub const fn is_inode(&self) -> bool {
        self.nid == self.ino
    }
}

impl F2fsInode {
    /// Whether `F2FS_EXTRA_ATTR` is set.
    #[must_use]
    pub const fn has_extra_attr(&self) -> bool {
        self.i_inline & EXTRA_ATTR != 0
    }

    /// Whether `F2FS_INLINE_DATA` is set.
    #[must_use]
    pub const fn has_inline_data(&self) -> bool {
        self.i_inline & INLINE_DATA != 0
    }

    /// Whether `F2FS_DATA_EXIST` is set.
    #[must_use]
    pub const fn has_data_exist(&self) -> bool {
        self.i_inline & DATA_EXIST != 0
    }

    /// Whether `F2FS_INLINE_DENTRY` is set.
    #[must_use]
    pub const fn has_inline_dentry(&self) -> bool {
        self.i_inline & INLINE_DENTRY != 0
    }

    /// Whether `F2FS_INLINE_XATTR` is set.
    #[must_use]
    pub const fn has_inline_xattr(&self) -> bool {
        self.i_inline & INLINE_XATTR != 0
    }

    /// `i_extra_isize` in 4-byte units (`get_extra_isize`).
    ///
    /// The field lives in the low 16 bits of `i_addr[0]` and is only meaningful
    /// when `F2FS_EXTRA_ATTR` is set.
    #[must_use]
    pub const fn extra_isize_units(&self) -> u32 {
        if self.has_extra_attr() {
            (self.i_addr[0] & 0xFFFF) / 4
        } else {
            0
        }
    }

    /// `i_inline_xattr_size` in 4-byte units, **read straight off disk**.
    ///
    /// Only correct when the volume has the `FLEXIBLE_INLINE_XATTR` feature.
    /// Otherwise this returns 0 while the kernel uses
    /// [`DEFAULT_INLINE_XATTR_ADDRS`], so prefer [`InodeLayout::new`], which
    /// resolves the effective value.
    ///
    /// The field lives in the high 16 bits of `i_addr[0]` and is only meaningful
    /// when `F2FS_INLINE_XATTR` is set.
    #[must_use]
    pub const fn inline_xattr_addrs(&self) -> u32 {
        if self.has_inline_xattr() {
            self.i_addr[0] >> 16
        } else {
            0
        }
    }

    /// `CUR_ADDRS_PER_INODE`.
    #[must_use]
    pub const fn cur_addrs_per_inode(&self) -> u32 {
        DEF_ADDRS_PER_INODE as u32 - self.extra_isize_units()
    }

    /// `ADDRS_PER_INODE`: usable data-block pointers.
    #[must_use]
    pub const fn addrs_per_inode(&self) -> u32 {
        self.cur_addrs_per_inode() - self.inline_xattr_addrs()
    }

    /// `MAX_INLINE_DATA`: bytes of inline data this inode can hold.
    #[must_use]
    pub const fn max_inline_data(&self) -> usize {
        4 * (self.cur_addrs_per_inode() as usize
            - self.inline_xattr_addrs() as usize
            - DEF_INLINE_RESERVED_SIZE)
    }

    /// Byte offset of inline data inside the inode block.
    #[must_use]
    pub const fn inline_data_offset(&self) -> usize {
        OFFSET_OF_END_OF_I_EXT + 4 * (self.extra_isize_units() as usize + 1)
    }

    /// Byte offset of the inline xattr area inside the inode block.
    #[must_use]
    pub const fn inline_xattr_offset(&self) -> usize {
        OFFSET_OF_END_OF_I_EXT + 4 * (DEF_ADDRS_PER_INODE - self.inline_xattr_addrs() as usize)
    }

    /// `i_extra_isize` in bytes, validated.
    ///
    /// # Errors
    /// Returns [`Error::Corrupt`] if the stored value is not 4-byte aligned or
    /// exceeds [`F2FS_TOTAL_EXTRA_ATTR_SIZE`].
    pub fn extra_isize_bytes(&self) -> crate::error::Result<u32> {
        if !self.has_extra_attr() {
            return Ok(0);
        }
        let bytes = self.i_addr[0] & 0xFFFF;
        if bytes % 4 != 0 || bytes > F2FS_TOTAL_EXTRA_ATTR_SIZE as u32 {
            return Err(crate::error::Error::corrupt(
                crate::error::FsError::CorruptedInode,
            ));
        }
        Ok(bytes)
    }

    /// `NR_INLINE_DENTRY`: directory slots available to an inline directory.
    #[must_use]
    pub const fn nr_inline_dentry(&self) -> usize {
        (self.max_inline_data() * 8) / ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * 8 + 1)
    }

    /// `INLINE_DENTRY_BITMAP_SIZE`.
    #[must_use]
    pub const fn inline_dentry_bitmap_size(&self) -> usize {
        self.nr_inline_dentry().div_ceil(8)
    }

    /// `INLINE_RESERVED_SIZE`.
    #[must_use]
    pub const fn inline_reserved_size(&self) -> usize {
        self.max_inline_data()
            - ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * self.nr_inline_dentry()
                + self.inline_dentry_bitmap_size())
    }

    /// The `i_nid` entry selected by a `NODE_*_BLOCK` sentinel.
    ///
    /// # Errors
    /// Returns [`Error::Corrupt`] for a sentinel outside `NODE_DIR1_BLOCK..=NODE_DIND_BLOCK`.
    pub fn i_nid_for(&self, sentinel: u32) -> crate::error::Result<u32> {
        if !(NODE_DIR1_BLOCK..=NODE_DIND_BLOCK).contains(&sentinel) {
            return Err(crate::error::Error::corrupt(
                crate::error::FsError::CorruptedInode,
            ));
        }
        Ok(self.i_nid[(sentinel - NODE_DIR1_BLOCK) as usize])
    }
}

/// The per-inode layout scalars F2FS snapshots into memory at `iget` time.
///
/// Two of them cannot be derived from the inode alone, which is the trap:
///
/// * `i_extra_isize` is meaningful only when `F2FS_EXTRA_ATTR` is set.
/// * `i_inline_xattr_size` is read from disk **only when the
///   `FLEXIBLE_INLINE_XATTR` feature is set**.  Otherwise the kernel assumes
///   [`DEFAULT_INLINE_XATTR_ADDRS`] (50) whenever `F2FS_INLINE_XATTR` is set, so
///   bytes 362..364 of the inode are *not* an xattr size — they are the high half
///   of the `i_addr[0]` data pointer.
///
/// Getting the second one wrong moves the boundary between direct pointers and
/// the inline-xattr tail, which shifts the block mapping of any file larger than
/// `923 - inline_xattr_addrs` blocks while every smaller file still reads
/// correctly.  That is exactly the failure this type exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeLayout {
    /// `i_extra_isize / 4`, the shift applied to all address lookups.
    pub extra_isize_units: u32,
    /// Effective `inline_xattr_addrs`.
    pub inline_xattr_addrs: u32,
}

impl InodeLayout {
    /// Resolves the layout scalars for `i` on a volume with `feature`.
    ///
    /// # Errors
    /// [`Error::Corrupt`](crate::error::Error::Corrupt) if `i_extra_isize` is
    /// implausible or the xattr/tail reservation would exceed the pointer array.
    pub fn new(i: &F2fsInode, feature: u32) -> crate::error::Result<Self> {
        i.extra_isize_bytes()?;
        let extra_isize_units = i.extra_isize_units();
        let inline_xattr_addrs = if !i.has_inline_xattr() {
            0
        } else if feature & FEATURE_FLEXIBLE_INLINE_XATTR != 0 {
            i.i_addr[0] >> 16
        } else {
            DEFAULT_INLINE_XATTR_ADDRS as u32
        };
        let this = Self { extra_isize_units, inline_xattr_addrs };
        if this.inline_xattr_addrs + this.extra_isize_units >= DEF_ADDRS_PER_INODE as u32 {
            return Err(crate::error::Error::corrupt(
                crate::error::FsError::CorruptedInode,
            ));
        }
        Ok(this)
    }

    /// `CUR_ADDRS_PER_INODE`: pointers before the inline-xattr tail.
    #[must_use]
    pub const fn cur_addrs_per_inode(&self) -> u32 {
        DEF_ADDRS_PER_INODE as u32 - self.extra_isize_units
    }

    /// `ADDRS_PER_INODE`: usable direct data-block pointers.
    #[must_use]
    pub const fn addrs_per_inode(&self) -> u32 {
        self.cur_addrs_per_inode() - self.inline_xattr_addrs
    }

    /// `MAX_INLINE_DATA`.
    #[must_use]
    pub const fn max_inline_data(&self) -> usize {
        4 * (self.cur_addrs_per_inode() as usize
            - self.inline_xattr_addrs as usize
            - DEF_INLINE_RESERVED_SIZE)
    }

    /// Byte offset of the inline data region inside the node body.
    #[must_use]
    pub const fn inline_data_offset(&self) -> usize {
        OFFSET_OF_END_OF_I_EXT + 4 * (self.extra_isize_units as usize + 1)
    }

    /// `inline_xattr_size(inode)` = `get_inline_xattr_addrs(inode) * sizeof(__le32)`.
    #[must_use]
    pub const fn inline_xattr_size(&self) -> usize {
        self.inline_xattr_addrs as usize * 4
    }

    /// `inline_xattr_addr()`: the inline xattr area sits at the **end** of
    /// `i_addr`, not after the extra attributes.
    #[must_use]
    pub const fn inline_xattr_offset(&self) -> usize {
        OFFSET_OF_END_OF_I_EXT
            + 4 * (DEF_ADDRS_PER_INODE - self.inline_xattr_addrs as usize)
    }

    /// `NR_INLINE_DENTRY`.
    #[must_use]
    pub const fn nr_inline_dentry(&self) -> usize {
        (self.max_inline_data() * 8) / ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * 8 + 1)
    }

    /// `INLINE_DENTRY_BITMAP_SIZE`.
    #[must_use]
    pub const fn inline_dentry_bitmap_size(&self) -> usize {
        self.nr_inline_dentry().div_ceil(8)
    }

    /// `INLINE_RESERVED_SIZE`.
    #[must_use]
    pub const fn inline_reserved_size(&self) -> usize {
        self.max_inline_data()
            - ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * self.nr_inline_dentry()
                + self.inline_dentry_bitmap_size())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialised sizes verified against `dump.f2fs` and the C header.
    #[test]
    fn derived_sizes_match_the_specification() {
        assert_eq!(F2fsSuperBlock::SIZE, 3072);
        assert_eq!(F2fsCheckpoint::SIZE, CP_MIN_CHKSUM_OFFSET);
        assert_eq!(F2fsDevice::SIZE, 68);
        assert_eq!(F2fsNatEntry::SIZE, 9);
        assert_eq!(F2fsSitEntry::SIZE, 74);
        assert_eq!(F2fsSummary::SIZE, 7);
        assert_eq!(SummaryFooter::SIZE, 5);
        assert_eq!(NodeFooter::SIZE, 24);
        assert_eq!(F2fsExtent::SIZE, 12);
        assert_eq!(F2fsDirEntry::SIZE, 11);
        assert_eq!(F2fsInode::SIZE, NODE_BODY_SIZE);
        assert_eq!(F2fsNode::SIZE, BLK_SIZE);
    }

    #[test]
    fn derived_geometry_matches_the_specification() {
        assert_eq!(DEF_ADDRS_PER_INODE, 923);
        assert_eq!(DEF_ADDRS_PER_BLOCK, 1018);
        assert_eq!(NIDS_PER_BLOCK, 1018);
        assert_eq!(NAT_ENTRY_PER_BLOCK, 455);
        assert_eq!(SIT_ENTRY_PER_BLOCK, 55);
        assert_eq!(ENTRIES_IN_SUM, 512);
        assert_eq!(SUM_JOURNAL_OFF, 3584);
        assert_eq!(SUM_JOURNAL_SIZE, 507);
        assert_eq!(SUM_FOOTER_OFF, 4091);
        assert_eq!(NAT_JOURNAL_ENTRIES, 38);
        assert_eq!(SIT_JOURNAL_ENTRIES, 6);
        assert_eq!(NR_DENTRY_IN_BLOCK, 214);
        assert_eq!(SIZE_OF_DENTRY_BITMAP, 27);
        assert_eq!(SIZE_OF_RESERVED, 3);
        assert_eq!(DENTRY_OFF, 30);
        assert_eq!(FILENAME_OFF, 2384);
        assert_eq!(F2FS_ORPHANS_PER_BLOCK, 1020);
        assert_eq!(NODE_DIR1_BLOCK, 924);
        assert_eq!(NODE_DIND_BLOCK, 928);
        assert_eq!(MAX_DIR_BUCKETS, 1 << 30);
    }

    /// The dentry block must tile the whole block with no gap.
    #[test]
    fn dentry_block_tiles_exactly() {
        assert_eq!(
            SIZE_OF_DENTRY_BITMAP
                + SIZE_OF_RESERVED
                + NR_DENTRY_IN_BLOCK * SIZE_OF_DIR_ENTRY
                + NR_DENTRY_IN_BLOCK * F2FS_SLOT_LEN,
            BLK_SIZE
        );
    }

    /// Offsets of the fields whose positions we verified on a real image.
    #[test]
    fn field_offsets_match_verified_layout() {
        let sb = F2fsSuperBlock::FIELD_OFFSETS;
        let at = |n: &str| sb.iter().find(|(k, _)| *k == n).unwrap().1;
        assert_eq!(at("magic"), 0);
        assert_eq!(at("checksum_offset"), 32);
        assert_eq!(at("block_count"), 36);
        assert_eq!(at("section_count"), 44);
        assert_eq!(at("segment0_blkaddr"), 72);
        assert_eq!(at("main_blkaddr"), 92);
        assert_eq!(at("uuid"), 108);
        assert_eq!(at("volume_name"), 124);
        assert_eq!(at("extension_count"), 1148);
        assert_eq!(at("cp_payload"), 1664);
        assert_eq!(at("feature"), 2180);
        assert_eq!(at("encryption_level"), 2184);
        assert_eq!(at("encrypt_pw_salt"), 2185);
        assert_eq!(at("devs"), 2201);
        assert_eq!(at("qf_ino"), 2745);
        assert_eq!(at("crc"), SB_CHKSUM_OFFSET);

        let ck = F2fsCheckpoint::FIELD_OFFSETS;
        let cat = |n: &str| ck.iter().find(|(k, _)| *k == n).unwrap().1;
        assert_eq!(cat("checkpoint_ver"), 0);
        assert_eq!(cat("rsvd_segment_count"), 24);
        assert_eq!(cat("cur_node_segno"), 36);
        assert_eq!(cat("cur_node_blkoff"), 68);
        assert_eq!(cat("cur_data_segno"), 84);
        assert_eq!(cat("cur_data_blkoff"), 116);
        assert_eq!(cat("ckpt_flags"), 132);
        assert_eq!(cat("checksum_offset"), 164);
        assert_eq!(cat("elapsed_time"), 168);
        assert_eq!(cat("alloc_type"), 176);

        let ino = F2fsInode::FIELD_OFFSETS;
        let iat = |n: &str| ino.iter().find(|(k, _)| *k == n).unwrap().1;
        assert_eq!(iat("i_mode"), 0);
        assert_eq!(iat("i_uid"), 4);
        // Between the measured `i_uid` (4, four bytes) and `i_size` (16): `i_gid` then `i_links`.  Asserted
        // here rather than derived at the call site, so a corruption that aims at `i_links` fails loudly if
        // this ever moves.
        assert_eq!(iat("i_gid"), 8);
        assert_eq!(iat("i_links"), 12);
        assert_eq!(iat("i_size"), 16);
        assert_eq!(iat("i_addr"), 360);
        assert_eq!(iat("i_generation"), 68);
        assert_eq!(iat("i_current_depth"), 72);
        assert_eq!(iat("i_xattr_nid"), 76);
        assert_eq!(iat("i_name"), 92);
        assert_eq!(iat("i_dir_level"), 347);
        assert_eq!(iat("i_ext"), 348);
        assert_eq!(iat("i_addr"), OFFSET_OF_END_OF_I_EXT);
        assert_eq!(iat("i_nid"), NODE_BODY_SIZE - SIZE_OF_I_NID);
    }

    #[test]
    fn sit_entry_bitfields() {
        let e = F2fsSitEntry { vblocks: (1 << SIT_VBLOCKS_SHIFT) | 7, ..empty_sit() };
        assert_eq!(e.valid_blocks(), 7);
        assert_eq!(e.alloc_type(), 1);
    }

    fn empty_sit() -> F2fsSitEntry {
        F2fsSitEntry { vblocks: 0, valid_map: [0; SIT_VBLOCK_MAP_SIZE], mtime: 0 }
    }

    #[test]
    fn inline_data_geometry_defaults() {
        let ino = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        assert_eq!(ino.addrs_per_inode(), 923);
        assert_eq!(ino.max_inline_data(), 3688);
        assert_eq!(ino.inline_data_offset(), 364);
        assert_eq!(ino.inline_xattr_offset(), OFFSET_OF_END_OF_I_EXT + 923 * 4);
        // Defaults from the comment in include/linux/f2fs_fs.h.
        assert_eq!(ino.nr_inline_dentry(), 192);
        assert_eq!(ino.inline_dentry_bitmap_size(), 24);
        assert_eq!(ino.inline_reserved_size(), 16);
    }

    #[test]
    fn inline_dentry_geometry_matches_header_comment() {
        // With the default 50 inline-xattr addrs the header documents
        // bitmap 23 / reserved 7 / slots 182.
        let mut raw = [0u8; NODE_BODY_SIZE];
        F2fsInode {
            i_inline: INLINE_XATTR,
            i_addr: {
                let mut a = [0u32; DEF_ADDRS_PER_INODE];
                a[0] = 50 << 16; // i_inline_xattr_size
                a
            },
            ..F2fsInode::read(&[0u8; NODE_BODY_SIZE])
        }
        .write(&mut raw);
        let ino = F2fsInode::read(&raw);
        assert_eq!(ino.inline_xattr_addrs(), 50);
        assert_eq!(ino.nr_inline_dentry(), 182);
        assert_eq!(ino.inline_dentry_bitmap_size(), 23);
        assert_eq!(ino.inline_reserved_size(), 7);
        assert_eq!(ino.max_inline_data(), 3488);
    }

    /// The orphan block is exactly one block: 1020 inode slots plus the 16-byte tail.
    #[test]
    fn the_orphan_block_holds_exactly_one_blocks_worth_of_inodes() {
        assert_eq!(F2FS_ORPHANS_PER_BLOCK, 1020);
        let mut raw = [0u8; BLK_SIZE];
        let mut block = F2fsOrphanBlock::read(&raw);
        block.ino[0] = 7;
        block.ino[1] = 9;
        block.entry_count = 2;
        block.write(&mut raw);
        let back = F2fsOrphanBlock::read(&raw);
        assert_eq!(back.inodes(), &[7, 9], "only entry_count entries are live");
        assert_eq!(back.entry_count, 2);
        // The tail sits after the array, where `OrphanBlockTail` expects it.
        let tail = OrphanBlockTail::read(&raw[F2FS_ORPHANS_PER_BLOCK * 4..]);
        assert_eq!(tail.entry_count, 2);
    }

    /// The block count rounds up, and zero entries reserve nothing.
    #[test]
    fn orphan_blocks_round_up_and_zero_needs_none() {
        assert_eq!(orphan_blocks_for(0), 0);
        assert_eq!(orphan_blocks_for(1), 1);
        assert_eq!(orphan_blocks_for(F2FS_ORPHANS_PER_BLOCK as u32), 1);
        assert_eq!(orphan_blocks_for(F2FS_ORPHANS_PER_BLOCK as u32 + 1), 2);
        assert_eq!(orphan_blocks_for(F2FS_ORPHANS_PER_BLOCK as u32 * 3), 3);
    }
}
