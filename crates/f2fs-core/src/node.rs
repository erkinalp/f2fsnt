// SPDX-License-Identifier: GPL-2.0-only
//! Node blocks: inodes, direct nodes and indirect nodes.
//!
//! A node block is 4096 bytes: a 4072-byte body plus a 24-byte
//! [`NodeFooter`].  The footer is what makes a node self-describing, and it is
//! the only cheap defence against a stale or misdirected NAT entry, so it is
//! always checked — [`f2fs_sanity_check_node_footer`] in `fs/f2fs/node.c` is the
//! reference for the classification rules below.
//!
//! # How a node block's kind is determined
//!
//! Two independent signals, both in the footer:
//!
//! * `IS_INODE` ⇔ `footer.nid == footer.ino`.  An inode is the only node type
//!   whose id equals its owner's, because F2FS uses the inode number *as* the
//!   node id for inodes.
//! * A node is the xattr block iff `ofs_of_node()` equals
//!   [`XATTR_NODE_OFFSET`].  Xattr nodes share the indirect-node shape but are
//!   distinguished by this sentinel offset (see `XATTR_NODE_OFFSET` in
//!   `fs/f2fs/f2fs.h`).
//!
//! Direct vs indirect for a *data* node is not recorded in the node at all: it
//! is implied by which `i_nid[]` slot of the parent referenced it (see
//! [`crate::data`]).

use alloc::vec::Vec;

use crate::checkpoint::Checkpoint;
use crate::error::{Error, FsError, Result};
use crate::layout::{
    F2fsInode, F2fsNode, NodeFooter, BLK_SIZE, DEF_ADDRS_PER_BLOCK, NODE_BODY_SIZE,
    XATTR_NODE_OFFSET,
};
use crate::nat::Nat;
use crate::superblock::Geometry;
use crate::BlockDevice;

/// What the caller expects a node block to be.
///
/// Mirrors `enum node_type` in `fs/f2fs/node.c`; passing the expectation in is
/// how F2FS catches a block that is self-consistent but the wrong kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    /// Any kind, except that an inode must not look like an xattr node.
    Regular,
    /// Must be an inode and not an xattr node.
    Inode,
    /// Must be the xattr node (not an inode).
    Xattr,
    /// Must not be an inode.
    NonInode,
    /// Must be neither an inode nor an xattr node.
    NonIxNode,
}

/// A node block read from the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The node id this block was requested as.
    pub nid: u32,
    /// The main-area block address the NAT pointed at.
    pub blk_addr: u32,
    /// The raw 4096-byte block.
    pub bytes: Vec<u8>,
}

impl Node {
    /// Resolves `nid` through the NAT and reads its node block.
    ///
    /// # Errors
    /// * [`Error::NotFound`] for node id 0, or when the NAT entry is
    ///   `NULL_ADDR`/`NEW_ADDR` (the node has been freed).
    /// * [`Error::Corrupt`] with [`FsError::InconsistentFooter`] if the block's
    ///   footer does not name `nid` — the signature of a stale NAT entry.
    /// * [`Error::Io`] on a device failure.
    pub fn read(
        dev: &dyn BlockDevice,
        nat: &Nat,
        geo: &Geometry,
        ck: &Checkpoint,
        nid: u32,
    ) -> Result<Self> {
        if nid == 0 {
            return Err(Error::NotFound);
        }
        let blk_addr = nat.block_addr_of(dev, geo, ck, nid)?;
        if blk_addr == crate::layout::NULL_ADDR || blk_addr == crate::layout::NEW_ADDR {
            return Err(Error::NotFound);
        }
        if !geo.is_main_addr(blk_addr) {
            return Err(Error::Corrupt(FsError::InvalidBlkaddr));
        }
        let mut bytes = alloc::vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(blk_addr), &mut bytes)
            .map_err(Error::Io)?;
        let node = Self { nid, blk_addr, bytes };
        if node.footer().nid != nid {
            return Err(Error::Corrupt(FsError::InconsistentFooter));
        }
        Ok(node)
    }

    /// Wraps an already-read node block (used by tests and by the write path).
    #[must_use]
    pub fn from_bytes(nid: u32, blk_addr: u32, bytes: Vec<u8>) -> Self {
        Self { nid, blk_addr, bytes }
    }

    /// The parsed structure view, including the footer.
    #[must_use]
    pub fn raw(&self) -> F2fsNode {
        F2fsNode::read(&self.bytes)
    }

    /// The parsed footer.
    #[must_use]
    pub fn footer(&self) -> NodeFooter {
        NodeFooter::read(&self.bytes[NODE_BODY_SIZE..])
    }

    /// `IS_INODE`: the node id equals the owning inode number.
    #[must_use]
    pub fn is_inode(&self) -> bool {
        self.footer().is_inode()
    }

    /// `f2fs_has_xattr_block(ofs_of_node)`.
    #[must_use]
    pub fn is_xattr_node(&self) -> bool {
        self.footer().ofs() == XATTR_NODE_OFFSET
    }

    /// The owning inode number.
    #[must_use]
    pub fn ino(&self) -> u32 {
        self.footer().ino
    }

    /// The checkpoint version this node was written under.
    #[must_use]
    pub fn cp_ver(&self) -> u64 {
        self.footer().cp_ver
    }

    /// `ofs_of_node`: the offset packed into the footer flag.
    #[must_use]
    pub fn ofs(&self) -> u32 {
        self.footer().ofs()
    }

    /// `next_blkaddr`: the next node in the same write chain.
    #[must_use]
    pub fn next_blkaddr(&self) -> u32 {
        self.footer().next_blkaddr
    }

    /// Parses the body as an inode.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedInode`] if the node is not an
    /// inode, or if `i_extra_isize` is implausible.
    pub fn inode(&self) -> Result<F2fsInode> {
        if !self.is_inode() {
            return Err(Error::Corrupt(FsError::CorruptedInode));
        }
        let ino = F2fsInode::read(&self.bytes[..NODE_BODY_SIZE]);
        // Validates `i_extra_isize` against the 36-byte attribute cap.  The
        // inline-xattr reservation cannot be checked here because its effective
        // value depends on the volume's FLEXIBLE_INLINE_XATTR feature; that check
        // lives in `InodeLayout::new`.
        ino.extra_isize_bytes()?;
        Ok(ino)
    }

    /// `f2fs_sanity_check_node_footer`: the block really is what was asked for.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::InconsistentFooter`].
    pub fn check(&self, ntype: NodeType) -> Result<()> {
        let is_inode = self.is_inode();
        let is_xnode = self.is_xattr_node();
        let ok = match ntype {
            NodeType::Regular => !(is_inode && is_xnode),
            NodeType::Inode => is_inode && !is_xnode,
            NodeType::Xattr => !is_inode && is_xnode,
            NodeType::NonInode => !is_inode,
            NodeType::NonIxNode => !is_inode && !is_xnode,
        };
        if !ok || self.footer().nid != self.nid {
            return Err(Error::Corrupt(FsError::InconsistentFooter));
        }
        Ok(())
    }

    /// A block pointer from a direct node body (`direct_node.addr[i]`).
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `i` is past the end of the node body.
    pub fn direct_addr(&self, i: usize) -> Result<u32> {
        if i >= DEF_ADDRS_PER_BLOCK {
            return Err(Error::Corrupt(FsError::CorruptedInode));
        }
        Ok(u32::from_le_bytes(
            self.bytes[i * 4..i * 4 + 4].try_into().expect("bounds checked"),
        ))
    }

    /// A node id from an indirect node body (`indirect_node.nid[i]`).
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `i` is past the end of the node body.
    pub fn indirect_nid(&self, i: usize) -> Result<u32> {
        self.direct_addr(i)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::{INLINE_DATA, INLINE_XATTR, NODE_FOOTER_SIZE};

    /// Builds a syntactically valid node block for `nid`.
    pub(crate) fn make_node(nid: u32, ino: u32, ofs: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = alloc::vec![0u8; BLK_SIZE];
        let n = body.len().min(NODE_BODY_SIZE);
        bytes[..n].copy_from_slice(&body[..n]);
        let footer = NodeFooter {
            nid,
            ino,
            flag: ofs << crate::layout::OFFSET_BIT_SHIFT,
            cp_ver: 0x559E_B6B5,
            next_blkaddr: 0,
        };
        footer.write(&mut bytes[NODE_BODY_SIZE..NODE_BODY_SIZE + NODE_FOOTER_SIZE]);
        bytes
    }

    #[test]
    fn inode_nodes_are_recognised_by_nid_equality() {
        let n = Node::from_bytes(3, 4096, make_node(3, 3, 0, &[]));
        assert!(n.is_inode());
        assert!(!n.is_xattr_node());
        assert_eq!(n.ino(), 3);
        assert_eq!(n.cp_ver(), 0x559E_B6B5);
        n.check(NodeType::Inode).unwrap();
        n.check(NodeType::Regular).unwrap();
        assert!(n.check(NodeType::NonInode).is_err());
        assert!(n.check(NodeType::Xattr).is_err());
    }

    #[test]
    fn data_nodes_are_not_inodes() {
        // A direct node: nid != ino, ofs encodes a block address.
        let n = Node::from_bytes(10, 8192, make_node(10, 7, 4096, &[]));
        assert!(!n.is_inode());
        assert_eq!(n.ino(), 7);
        n.check(NodeType::NonInode).unwrap();
        n.check(NodeType::NonIxNode).unwrap();
        assert!(n.check(NodeType::Inode).is_err());

        let mut dn = alloc::vec![0u8; BLK_SIZE];
        let raw = Node::from_bytes(10, 8192, make_node(10, 7, 4096, &[]));
        dn.copy_from_slice(&raw.bytes);
        for i in 0..DEF_ADDRS_PER_BLOCK {
            let v = (5000 + i) as u32;
            dn[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let dn = Node::from_bytes(10, 8192, dn);
        assert_eq!(dn.direct_addr(0).unwrap(), 5000);
        assert_eq!(dn.direct_addr(DEF_ADDRS_PER_BLOCK - 1).unwrap(), 5000 + DEF_ADDRS_PER_BLOCK as u32 - 1);
        assert!(dn.direct_addr(DEF_ADDRS_PER_BLOCK).is_err());
        // `indirect_nid` is the same view of the same bytes.
        assert_eq!(dn.indirect_nid(1).unwrap(), 5001);
    }

    #[test]
    fn xattr_nodes_are_identified_by_the_sentinel_offset() {
        let n = Node::from_bytes(11, 6144, make_node(11, 7, XATTR_NODE_OFFSET, &[]));
        assert!(!n.is_inode());
        assert!(n.is_xattr_node());
        n.check(NodeType::Xattr).unwrap();
        assert!(n.check(NodeType::NonInode).is_ok(), "an xattr node is not an inode");
        assert!(n.check(NodeType::NonIxNode).is_err());
    }

    #[test]
    fn a_mismatched_footer_nid_is_rejected() {
        // A footer naming a different node is the signature of a stale NAT
        // entry -- exactly what reading the wrong copy of a NAT block, or the
        // wrong version-bitmap bit, produces.  `check` must catch it even
        // though the block is otherwise perfectly well-formed.
        let stale = Node::from_bytes(10, 8192, make_node(11, 7, 0, &[]));
        assert_eq!(stale.footer().nid, 11);
        assert_ne!(stale.footer().nid, stale.nid);
        assert!(matches!(
            stale.check(NodeType::Regular),
            Err(Error::Corrupt(FsError::InconsistentFooter))
        ));

        // The matching case is accepted.
        let fresh = Node::from_bytes(11, 8192, make_node(11, 7, 0, &[]));
        fresh.check(NodeType::Regular).unwrap();
    }

    #[test]
    fn inode_body_is_parsed_and_inline_flags_survive() {
        let mut ino = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        ino.i_mode = 0o40755;
        ino.i_links = 3;
        ino.i_size = 4096;
        ino.i_inline = INLINE_XATTR | INLINE_DATA;
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        ino.write(&mut body);
        let n = Node::from_bytes(4, 4096, make_node(4, 4, 0, &body));
        let got = n.inode().unwrap();
        assert_eq!(got.i_mode, 0o40755);
        assert_eq!(got.i_links, 3);
        assert!(got.has_inline_xattr() && got.has_inline_data());
        assert_eq!(got.i_size, 4096);

        // A data node cannot be parsed as an inode.
        let dn = Node::from_bytes(10, 8192, make_node(10, 7, 0, &[]));
        assert!(matches!(dn.inode(), Err(Error::Corrupt(FsError::CorruptedInode))));
    }

    #[test]
    fn implausible_extra_isize_is_rejected() {
        let mut ino = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        ino.i_inline = crate::layout::EXTRA_ATTR;
        // i_extra_isize lives in the low 16 bits of i_addr[0]; 64 is > 36.
        ino.i_addr[0] = 64;
        let mut body = alloc::vec![0u8; NODE_BODY_SIZE];
        ino.write(&mut body);
        let n = Node::from_bytes(4, 4096, make_node(4, 4, 0, &body));
        assert!(matches!(n.inode(), Err(Error::Corrupt(FsError::CorruptedInode))));
    }
}
