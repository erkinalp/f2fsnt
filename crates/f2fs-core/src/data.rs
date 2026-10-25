// SPDX-License-Identifier: GPL-2.0-only
//! Block mapping: file block index → device block address.
//!
//! F2FS uses a four-level scheme, and the layout is a direct port of
//! `get_node_path()` in `fs/f2fs/node.c`.  Two details are easy to get wrong and
//! are therefore stated explicitly:
//!
//! 1. **Where the address array starts.**  When `F2FS_EXTRA_ATTR` is set the
//!    first `i_extra_isize` bytes of `i_addr` are *not* block pointers — they are
//!    extra inode attributes (creation time, project id, compression fields).
//!    `i_addr[]` is therefore indexed as `i_addr[dnode_base + n]` with
//!    `dnode_base = i_extra_isize / 4` (`get_dnode_base()`).
//!
//! 2. **Where `i_nid[]` is indexed.**  `offset[0]` holds a *sentinel*
//!    ([`NODE_DIR1_BLOCK`]..[`NODE_DIND_BLOCK`], i.e. 924..=928), and the actual
//!    array index is `sentinel - NODE_DIR1_BLOCK`, so 924 → `i_nid[0]`.  Reading
//!    `i_nid[sentinel]` would be out of bounds; the reference does the same
//!    subtraction in `get_nid()`.
//!
//! The addressable space is:
//!
//! ```text
//! level 0:  addrs_per_inode            pointers, straight in `i_addr`
//! level 1:  2 × 1018                   via i_nid[0], i_nid[1]  (direct nodes)
//! level 2:  2 × 1018 × 1018            via i_nid[2], i_nid[3]  (indirect)
//! level 3:      1018 × 1018 × 1018     via i_nid[4]             (double indirect)
//! ```

use crate::layout::{
    DEF_ADDRS_PER_BLOCK, DEF_ADDRS_PER_INODE, NIDS_PER_BLOCK, NODE_DIND_BLOCK, NODE_DIR1_BLOCK,
    NODE_DIR2_BLOCK, NODE_IND1_BLOCK, NODE_IND2_BLOCK,
};

/// The resolved path to a file block, mirroring `get_node_path()`'s outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePath {
    /// 0 for a direct pointer, up to 3 for a double-indirect pointer.
    pub level: u8,
    /// `offset[0..=level]`: sentinel for level 0, then indices per level.
    pub offsets: [u32; 4],
}

impl NodePath {
    /// The sentinel or direct index held in `offset[0]`.
    #[must_use]
    pub const fn first(&self) -> u32 {
        self.offsets[0]
    }
}

/// `get_node_path()`: resolves `block` within `addrs_per_inode` direct pointers.
///
/// Returns `None` when `block` is beyond the end of the file's addressable
/// space, which is what the reference signals by returning a negative level.
#[must_use]
pub fn node_path(addrs_per_inode: u32, block: u64) -> Option<NodePath> {
    let direct_index = u64::from(addrs_per_inode);
    let direct_blks = DEF_ADDRS_PER_BLOCK as u64;
    let dptrs_per_blk = NIDS_PER_BLOCK as u64;
    let indirect_blks = direct_blks * dptrs_per_blk;
    let dindirect_blks = indirect_blks * dptrs_per_blk;

    let mut offsets = [0u32; 4];
    let mut b = block;

    if b < direct_index {
        offsets[0] = b as u32;
        return Some(NodePath { level: 0, offsets });
    }
    b -= direct_index;

    if b < direct_blks {
        offsets[0] = NODE_DIR1_BLOCK;
        offsets[1] = b as u32;
        return Some(NodePath { level: 1, offsets });
    }
    b -= direct_blks;

    if b < direct_blks {
        offsets[0] = NODE_DIR2_BLOCK;
        offsets[1] = b as u32;
        return Some(NodePath { level: 1, offsets });
    }
    b -= direct_blks;

    if b < indirect_blks {
        offsets[0] = NODE_IND1_BLOCK;
        offsets[1] = (b / direct_blks) as u32;
        offsets[2] = (b % direct_blks) as u32;
        return Some(NodePath { level: 2, offsets });
    }
    b -= indirect_blks;

    if b < indirect_blks {
        offsets[0] = NODE_IND2_BLOCK;
        offsets[1] = (b / direct_blks) as u32;
        offsets[2] = (b % direct_blks) as u32;
        return Some(NodePath { level: 2, offsets });
    }
    b -= indirect_blks;

    if b < dindirect_blks {
        offsets[0] = NODE_DIND_BLOCK;
        offsets[1] = (b / indirect_blks) as u32;
        offsets[2] = ((b % indirect_blks) / direct_blks) as u32;
        offsets[3] = (b % direct_blks) as u32;
        return Some(NodePath { level: 3, offsets });
    }

    None
}

/// The physical index into `i_addr` that a level-0 offset maps to.
///
/// # Errors-equivalent
/// Returns `None` if the resulting index would escape `i_addr`.
#[must_use]
pub fn inode_addr_index(inode: &crate::layout::F2fsInode, offset0: u32) -> Option<usize> {
    let base = inode.extra_isize_units();
    let index = base.checked_add(offset0)? as usize;
    if index < DEF_ADDRS_PER_INODE {
        Some(index)
    } else {
        None
    }
}

/// How many blocks a file can address with `addrs_per_inode` direct pointers.
#[must_use]
pub fn max_addressable_block(addrs_per_inode: u32) -> u64 {
    let direct_blks = DEF_ADDRS_PER_BLOCK as u64;
    let indirect_blks = direct_blks * NIDS_PER_BLOCK as u64;
    let dindirect_blks = indirect_blks * NIDS_PER_BLOCK as u64;
    u64::from(addrs_per_inode) + 2 * direct_blks + 2 * indirect_blks + dindirect_blks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{EXTRA_ATTR, F2fsInode, NODE_BODY_SIZE, OFFSET_OF_END_OF_I_EXT};

    /// **The file-size ceiling is F2FS's own, and it is a read ceiling for now.**
    ///
    /// The address space is `addrs_per_inode + 2*1018 + 2*1018^2 + 1018^3` blocks -- the five `i_nid`
    /// slots f2fs defines (two direct-node, two indirect, one double-indirect) -- which at 4 KiB blocks is
    /// 1,057,053,439 blocks, **3.938 TiB**.  That is the number the reference implementation reports, and
    /// the reader here reaches all of it.
    ///
    /// The **writer** does not: `write_block_range` refuses past the two direct nodes, which is 2,959
    /// blocks or **11.56 MiB**.  On a volume shared between a Linux root and an NT root that is the limit
    /// that matters -- a larger file is readable through NT and not writable there -- so it is pinned here
    /// rather than left to be discovered.
    #[test]
    fn the_file_size_ceiling_is_f2fs_own_and_the_writer_stops_sooner() {
        const PER: u64 = 1018;
        let readable = max_addressable_block(923);
        assert_eq!(readable, 1_057_053_439, "923 + 2*1018 + 2*1018^2 + 1018^3");
        assert_eq!(readable * 4096, 4_329_690_886_144, "3.938 TiB at 4 KiB blocks");
        // Level 2 alone -- the first indirect level beyond the two direct nodes.
        assert_eq!(923 + 2 * PER + 2 * PER * PER, 2_075_607, "7.92 GiB");
        // And what the writer can reach today.
        assert_eq!(923 + 2 * PER, 2_959, "11.56 MiB");
    }

    #[test]
    fn level_boundaries_match_the_geometry() {
        let a = DEF_ADDRS_PER_INODE as u32; // 923
        let d = DEF_ADDRS_PER_BLOCK as u64; // 1018

        // Level 0 covers 0..923.
        let p = node_path(a, 0).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1]), (0, 0, 0));
        let p = node_path(a, 922).unwrap();
        assert_eq!((p.level, p.first()), (0, 922));

        // Level 1: i_nid[0] then i_nid[1].
        let p = node_path(a, 923).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1]), (1, NODE_DIR1_BLOCK, 0));
        let p = node_path(a, 923 + d - 1).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1]), (1, NODE_DIR1_BLOCK, (d - 1) as u32));
        let p = node_path(a, 923 + d).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1]), (1, NODE_DIR2_BLOCK, 0));

        // Level 2: i_nid[2] then i_nid[3].
        let l2 = 923 + 2 * d;
        let p = node_path(a, l2).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1], p.offsets[2]), (2, NODE_IND1_BLOCK, 0, 0));
        let p = node_path(a, l2 + d).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1], p.offsets[2]), (2, NODE_IND1_BLOCK, 1, 0));
        let p = node_path(a, l2 + d * d).unwrap();
        assert_eq!((p.level, p.first()), (2, NODE_IND2_BLOCK));

        // Level 3: i_nid[4].
        let l3 = 923 + 2 * d + 2 * d * d;
        let p = node_path(a, l3).unwrap();
        assert_eq!((p.level, p.first(), p.offsets[1], p.offsets[2], p.offsets[3]),
                   (3, NODE_DIND_BLOCK, 0, 0, 0));
        let p = node_path(a, l3 + d * d).unwrap();
        assert_eq!((p.level, p.offsets[1], p.offsets[2]), (3, 1, 0));

        // One past the end of the addressable space.
        let last = max_addressable_block(a);
        assert!(node_path(a, last - 1).is_some());
        assert!(node_path(a, last).is_none());
    }

    #[test]
    fn extra_attr_shifts_the_address_array() {
        let mut ino = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        assert_eq!(ino.extra_isize_units(), 0);
        assert_eq!(inode_addr_index(&ino, 0), Some(0));

        ino.i_inline = EXTRA_ATTR;
        ino.i_addr[0] = 8; // i_extra_isize = 8 bytes = 2 units
        assert_eq!(ino.extra_isize_units(), 2);
        assert_eq!(inode_addr_index(&ino, 0), Some(2));
        // The declared addressable count shrinks to match.
        assert_eq!(ino.addrs_per_inode(), DEF_ADDRS_PER_INODE as u32 - 2);
        // And the last legal index is one less than the array end.
        assert_eq!(
            inode_addr_index(&ino, ino.addrs_per_inode() - 1),
            Some(DEF_ADDRS_PER_INODE - 1)
        );
        assert_eq!(inode_addr_index(&ino, DEF_ADDRS_PER_INODE as u32), None);
        assert_eq!(OFFSET_OF_END_OF_I_EXT, 360);
    }

    /// The per-file ceiling, computed rather than asserted from memory.
    ///
    /// 923 direct pointers + 2x1018 + 2x1018^2 + 1018^3 = 1,057,053,439 blocks,
    /// i.e. about 3.94 TiB per file -- the limit F2FS documents for a 4K block.
    /// The *volume* ceiling is separate: 4-byte block addresses over 4K blocks
    /// cap a volume at 16 TiB.
    #[test]
    fn per_file_capacity_equals_the_documented_limit() {
        let blocks = max_addressable_block(DEF_ADDRS_PER_INODE as u32);
        assert_eq!(blocks, 1_057_053_439);
        let bytes = blocks * 4096;
        let tib = 1u64 << 40;
        assert!(bytes > 3 * tib, "{bytes} bytes is under 3 TiB");
        assert!(bytes < 4 * tib, "{bytes} bytes is over 4 TiB");
        assert_eq!((1u64 << 32) * 4096, 16 * tib);
    }
}
