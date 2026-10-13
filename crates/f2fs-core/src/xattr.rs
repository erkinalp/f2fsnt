// SPDX-License-Identifier: GPL-2.0-only
//! Extended attributes.
//!
//! Xattrs are how F2FS stores anything that is not file content or a
//! directory entry — POSIX ACLs, `SELinux` labels, file capabilities, and (per
//! `docs/nt-integration.md`) the Windows Mark-of-the-Web tag.  So this module is
//! load-bearing for cross-platform round-tripping, not a nicety.
//!
//! # The stream is a *concatenation*, and that is the trap
//!
//! There are two storage regions:
//!
//! * an **inline area** at the tail of `i_addr`, sized
//!   `inline_xattr_addrs * 4` bytes, used when `F2FS_INLINE_XATTR` is set; and
//! * a dedicated **xattr node block** reached through `i_xattr_nid`.
//!
//! `read_all_xattrs()` in `fs/f2fs/xattr.c` does not treat them as alternatives.
//! It copies the inline area first and the node's 4072-byte body immediately
//! after, producing **one logical stream**:
//!
//! ```text
//! txattr_addr = [ inline area (inline_xattr_addrs * 4 bytes) ][ xattr node body (4072) ]
//! ```
//!
//! and the single `f2fs_xattr_header` sits at offset 0 of that stream, with
//! entries starting at offset 24 and running straight across the join.  A reader
//! that walks only the block, or only the inline area, silently loses xattrs
//! whenever the kernel has spilled some of them.
//!
//! # Entry encoding
//!
//! ```text
//! struct f2fs_xattr_entry { e_name_index: u8, e_name_len: u8, e_value_size: u16, e_name[] }
//!     value at   e_name + e_name_len          (NOT 4-byte aligned)
//!     stride  =  align4(4 + e_name_len + e_value_size)
//!     terminator is an entry whose first four bytes are all zero
//! ```
//!
//! The full attribute name is `prefix(index) + e_name`, with no separator; the
//! index→prefix table below is why `index 6 + "selinux"` means
//! `security.selinux`.

use alloc::vec::Vec;

use crate::checkpoint::Checkpoint;
use crate::error::{Error, FsError, Result};
use crate::layout::{F2fsInode, InodeLayout, BLK_SIZE, NODE_BODY_SIZE};
use crate::nat::Nat;
use crate::node::{Node, NodeType};
use crate::superblock::Geometry;
use crate::BlockDevice;

/// `F2FS_XATTR_MAGIC`, stored in the stream's `f2fs_xattr_header`.
pub const XATTR_MAGIC: u32 = 0xF2F5_2011;

/// `sizeof(struct f2fs_xattr_header)`.
///
/// `h_magic` + `h_refcount` + `h_reserved[4]` = 4 + 4 + 16.  The reserved array
/// is four words, not one, so this is **24**, not 12 — a wrong value here shifts
/// every entry and usually still parses as *something*.
pub const XATTR_HDR_SIZE: usize = 24;

/// `VALID_XATTR_BLOCK_SIZE`: the usable part of an xattr node block.
pub const XATTR_BLOCK_SIZE: usize = NODE_BODY_SIZE;

/// `sizeof(struct f2fs_xattr_entry)`.
pub const XATTR_ENTRY_HDR: usize = 4;

/// `F2FS_XATTR_INDEX_USER`.
pub const INDEX_USER: u8 = 1;
/// `F2FS_XATTR_INDEX_POSIX_ACL_ACCESS`.
pub const INDEX_POSIX_ACL_ACCESS: u8 = 2;
/// `F2FS_XATTR_INDEX_POSIX_ACL_DEFAULT`.
pub const INDEX_POSIX_ACL_DEFAULT: u8 = 3;
/// `F2FS_XATTR_INDEX_TRUSTED`.
pub const INDEX_TRUSTED: u8 = 4;
/// `F2FS_XATTR_INDEX_LUSTRE`.
pub const INDEX_LUSTRE: u8 = 5;
/// `F2FS_XATTR_INDEX_SECURITY`.
pub const INDEX_SECURITY: u8 = 6;
/// `F2FS_XATTR_INDEX_ADVISE`.
pub const INDEX_ADVISE: u8 = 7;
/// `F2FS_XATTR_INDEX_ENCRYPTION`.
pub const INDEX_ENCRYPTION: u8 = 9;
/// `F2FS_XATTR_INDEX_VERITY`.
pub const INDEX_VERITY: u8 = 11;

/// Whether an index's prefix is its whole name, so `e_name` must be empty.
///
/// `system.posix_acl_access`, `system.posix_acl_default` and `system.advise` are the three
/// in F2FS's index space; for every other index the suffix is part of the name.
#[must_use]
pub const fn prefix_only(index: u8) -> bool {
    index == INDEX_POSIX_ACL_ACCESS || index == INDEX_POSIX_ACL_DEFAULT || index == INDEX_ADVISE
}

/// `XATTR_ALIGN`: entry stride rounding.
#[must_use]
pub const fn align4(size: usize) -> usize {
    (size + 3) & !3
}

/// The name prefix for an on-disk `e_name_index`.
///
/// F2FS's index space matches ext2/ext4's **numbering** but must be taken from
/// `fs/f2fs/xattr.h`, not assumed: `TRUSTED` is 4 and `SECURITY` is 6.
///
/// Returns `None` for an index the kernel would also refuse to list.  Indices
/// [`INDEX_ENCRYPTION`] and [`INDEX_VERITY`] cannot appear on a volume this
/// implementation mounts — `READ_SUPPORTED_FEATURES` excludes both features — so
/// they are reported structurally rather than named.
#[must_use]
pub const fn prefix_for(index: u8) -> Option<&'static str> {
    Some(match index {
        INDEX_USER => "user.",
        INDEX_POSIX_ACL_ACCESS => "system.posix_acl_access",
        INDEX_POSIX_ACL_DEFAULT => "system.posix_acl_default",
        INDEX_TRUSTED => "trusted.",
        INDEX_LUSTRE => "lustre.",
        INDEX_SECURITY => "security.",
        // `F2FS_SYSTEM_ADVISE_NAME` is the whole name; `e_name` is empty.
        INDEX_ADVISE => "system.advise",
        // Present on disk but unreachable for a volume we mount: an encrypted or
        // verity volume is refused at mount by the feature mask.
        _ => return None,
    })
}

/// A decoded xattr entry, borrowing from the assembled stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XattrEntry<'a> {
    /// On-disk `e_name_index`.
    pub index: u8,
    /// The on-disk name suffix (`e_name`).
    pub e_name: &'a [u8],
    /// The attribute value.
    pub value: &'a [u8],
    /// Whether the value was truncated by the caller's buffer (always false
    /// here; present so callers can mirror the kernel's `ERANGE` contract).
    pub truncated: bool,
}

impl XattrEntry<'_> {
    /// The full attribute name, `prefix(index) + e_name`.
    ///
    /// Returns `None` for an index with no prefix, matching the kernel's
    /// `if (!prefix) continue;`.
    #[must_use]
    pub fn full_name(&self) -> Option<Vec<u8>> {
        let p = prefix_for(self.index)?;
        let mut out = Vec::with_capacity(p.len() + self.e_name.len());
        out.extend_from_slice(p.as_bytes());
        out.extend_from_slice(self.e_name);
        Some(out)
    }
}

/// The assembled xattr stream of one inode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XattrStream {
    bytes: Vec<u8>,
    /// Bytes contributed by the inline area, i.e. the offset at which the xattr
    /// node body begins.
    inline_size: usize,
    /// Whether an xattr node contributed bytes.
    has_block: bool,
}

impl XattrStream {
    /// The logical size the stream *should* be, per `XATTR_SIZE(inode)`:
    /// the inline area plus, when `i_xattr_nid` is set, one node body.
    #[must_use]
    pub fn expected_size(inode: &F2fsInode, layout: &InodeLayout) -> usize {
        layout.inline_xattr_size() + if inode.i_xattr_nid != 0 { XATTR_BLOCK_SIZE } else { 0 }
    }

    /// Whether this inode can hold xattrs at all.
    #[must_use]
    pub fn is_present(inode: &F2fsInode, layout: &InodeLayout) -> bool {
        layout.inline_xattr_size() > 0 || inode.i_xattr_nid != 0
    }

    /// Assembles the stream for `inode`.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedXattr`] if the xattr node is
    /// not an xattr node or carries an implausible header magic.
    pub fn assemble(
        dev: &dyn BlockDevice,
        nat: &Nat,
        geo: &Geometry,
        ck: &Checkpoint,
        inode: &F2fsInode,
        node_body: &[u8],
        layout: &InodeLayout,
    ) -> Result<Self> {
        let inline_size = layout.inline_xattr_size();
        let mut bytes = Vec::with_capacity(Self::expected_size(inode, layout));

        if inline_size > 0 {
            let off = layout.inline_xattr_offset();
            let end = off
                .checked_add(inline_size)
                .ok_or(Error::Corrupt(FsError::CorruptedXattr))?;
            if end > node_body.len() {
                return Err(Error::Corrupt(FsError::CorruptedXattr));
            }
            bytes.extend_from_slice(&node_body[off..end]);
        }

        let has_block = inode.i_xattr_nid != 0;
        if has_block {
            let xnode = Node::read(dev, nat, geo, ck, inode.i_xattr_nid)?;
            // An xattr node is an indirect-node-shaped block whose footer offset
            // is XATTR_NODE_OFFSET; `NodeType::Xattr` is exactly that predicate.
            xnode.check(NodeType::Xattr)?;
            bytes.extend_from_slice(&xnode.bytes[..XATTR_BLOCK_SIZE]);
        }

        Ok(Self { bytes, inline_size, has_block })
    }

    /// Wraps pre-assembled bytes (used by unit tests and by tools that already
    /// hold the node).
    #[must_use]
    pub fn from_parts(bytes: Vec<u8>, inline_size: usize, has_block: bool) -> Self {
        Self { bytes, inline_size, has_block }
    }

    /// Bytes contributed by the inline area.
    #[must_use]
    pub const fn inline_size(&self) -> usize {
        self.inline_size
    }

    /// Whether an xattr node contributed bytes.
    #[must_use]
    pub const fn has_block(&self) -> bool {
        self.has_block
    }

    /// The total assembled length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the stream is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The `h_magic` of the stream header, if there is room for one.
    #[must_use]
    pub fn magic(&self) -> Option<u32> {
        self.bytes
            .get(..4)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    }

    /// `h_refcount` of the stream header.
    #[must_use]
    pub fn refcount(&self) -> Option<u32> {
        self.bytes
            .get(4..8)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
    }

    /// Validates the header.
    ///
    /// A stream whose first word is zero is empty rather than corrupt, which is
    /// what an inode with an allocated-but-unused inline area looks like.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedXattr`] for a foreign magic.
    pub fn check_header(&self) -> Result<()> {
        match self.magic() {
            None => Ok(()),
            Some(0) => Ok(()),
            Some(XATTR_MAGIC) => Ok(()),
            Some(_) => Err(Error::Corrupt(FsError::CorruptedXattr)),
        }
    }

    /// Iterates the entries in stream order.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedXattr`] if an entry claims a
    /// name or value that runs past the end of the stream.
    pub fn entries(&self) -> Result<Vec<XattrEntry<'_>>> {
        let mut out = Vec::new();
        let mut pos = XATTR_HDR_SIZE;
        while pos + XATTR_ENTRY_HDR <= self.bytes.len() {
            // The terminator is an entry whose first four bytes are all zero.
            if self.bytes[pos..pos + XATTR_ENTRY_HDR].iter().all(|&b| b == 0) {
                break;
            }
            let index = self.bytes[pos];
            let name_len = usize::from(self.bytes[pos + 1]);
            let value_len = usize::from(u16::from_le_bytes([
                self.bytes[pos + 2],
                self.bytes[pos + 3],
            ]));
            let name_off = pos + XATTR_ENTRY_HDR;
            let value_off = name_off
                .checked_add(name_len)
                .ok_or(Error::Corrupt(FsError::CorruptedXattr))?;
            let end = value_off
                .checked_add(value_len)
                .ok_or(Error::Corrupt(FsError::CorruptedXattr))?;
            if end > self.bytes.len() {
                return Err(Error::Corrupt(FsError::CorruptedXattr));
            }
            let next = align4(end);
            if next <= pos {
                return Err(Error::Corrupt(FsError::CorruptedXattr));
            }
            out.push(XattrEntry {
                index,
                e_name: &self.bytes[name_off..value_off],
                value: &self.bytes[value_off..end],
                truncated: false,
            });
            pos = next;
        }
        Ok(out)
    }

    /// `f2fs_listxattr`: the full names of every listable attribute.
    ///
    /// # Errors
    /// As [`Self::entries`].
    pub fn list(&self) -> Result<Vec<(Vec<u8>, usize)>> {
        let mut out = Vec::new();
        for e in self.entries()? {
            if let Some(name) = e.full_name() {
                out.push((name, e.value.len()));
            }
        }
        Ok(out)
    }

    /// `f2fs_getxattr`: the value of `name`, by full attribute name.
    ///
    /// # Errors
    /// As [`Self::entries`].
    pub fn get(&self, name: &[u8]) -> Result<Option<&[u8]>> {
        for e in self.entries()? {
            if e.full_name().as_deref() == Some(name) {
                return Ok(Some(e.value));
            }
        }
        Ok(None)
    }

    /// Looks up by on-disk `(index, e_name)` pair, which avoids depending on the
    /// prefix table and is what a caller that already has the index wants.
    ///
    /// # Errors
    /// As [`Self::entries`].
    pub fn get_by_index(&self, index: u8, e_name: &[u8]) -> Result<Option<&[u8]>> {
        for e in self.entries()? {
            if e.index == index && e.e_name == e_name {
                return Ok(Some(e.value));
            }
        }
        Ok(None)
    }
}

/// Convenience: is `index` one of the two POSIX ACL attributes?
#[must_use]
pub const fn is_acl(index: u8) -> bool {
    index == INDEX_POSIX_ACL_ACCESS || index == INDEX_POSIX_ACL_DEFAULT
}

/// A dangling offset that must stay in step with `BLK_SIZE`.
const _: () = assert!(XATTR_BLOCK_SIZE + crate::layout::NODE_FOOTER_SIZE == BLK_SIZE);

/// Serialises a stream: the 24-byte header, the entries in order, and the terminator.
///
/// The exact inverse of [`XattrStream::entries`]: stride `align4(4 + name + value)`, and a
/// zero entry terminating.  Rounding either differently still parses as *something*.
///
/// # Errors
/// [`Error::Unsupported`] for a name or value that cannot be encoded, or entries that do
/// not fit one node body.
pub fn build(entries: &[(u8, &[u8], &[u8])]) -> Result<Vec<u8>> {
    let mut needed = XATTR_HDR_SIZE + XATTR_ENTRY_HDR;
    for (index, name, value) in entries {
        // An empty `e_name` is legal, and required, for the indices whose prefix *is* the
        // whole name: `system.posix_acl_access`, `system.posix_acl_default` and
        // `system.advise`.  Rejecting it made ACLs unwritable, which is how this was found.
        if name.len() > u8::MAX as usize {
            return Err(Error::unsupported("an xattr name of at most 255 bytes"));
        }
        if name.is_empty() && !crate::xattr::prefix_only(*index) {
            return Err(Error::unsupported("an xattr whose name is its prefix only"));
        }
        if value.len() > u16::MAX as usize {
            return Err(Error::unsupported("an xattr value of at most 65535 bytes"));
        }
        needed += align4(XATTR_ENTRY_HDR + name.len() + value.len());
    }
    if needed > XATTR_BLOCK_SIZE {
        return Err(Error::unsupported("xattrs that do not fit in one node block"));
    }
    let mut out = alloc::vec![0u8; needed];
    out[..4].copy_from_slice(&XATTR_MAGIC.to_le_bytes());
    // One inode references the node, so its refcount is one.
    out[4..8].copy_from_slice(&1u32.to_le_bytes());
    let mut pos = XATTR_HDR_SIZE;
    for (index, name, value) in entries {
        out[pos] = *index;
        out[pos + 1] = name.len() as u8;
        out[pos + 2..pos + 4].copy_from_slice(&(value.len() as u16).to_le_bytes());
        out[pos + XATTR_ENTRY_HDR..pos + XATTR_ENTRY_HDR + name.len()].copy_from_slice(name);
        let voff = pos + XATTR_ENTRY_HDR + name.len();
        out[voff..voff + value.len()].copy_from_slice(value);
        pos = align4(voff + value.len());
    }
    // The tail is already zero, which *is* the terminator entry.
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a stream from `(index, name, value)` triples, with a real header.
    fn stream(entries: &[(u8, &[u8], &[u8])]) -> Vec<u8> {
        let mut b = alloc::vec![0u8; XATTR_HDR_SIZE];
        b[..4].copy_from_slice(&XATTR_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        for (index, name, value) in entries {
            let mut e = alloc::vec![*index, name.len() as u8];
            e.extend_from_slice(&(value.len() as u16).to_le_bytes());
            e.extend_from_slice(name);
            e.extend_from_slice(value);
            e.resize(align4(e.len()), 0);
            b.extend_from_slice(&e);
        }
        // terminator
        b.extend_from_slice(&[0u8; XATTR_ENTRY_HDR]);
        b
    }

    #[test]
    fn header_size_is_twenty_four_not_twelve() {
        // h_reserved is four words.  Getting this wrong shifts every entry by 12
        // bytes, which usually still parses as *some* entry.
        assert_eq!(XATTR_HDR_SIZE, 4 + 4 + 16);
    }

    #[test]
    fn parses_entries_and_reconstructs_full_names() {
        let bytes = stream(&[
            (INDEX_SECURITY, b"selinux", b"u:object_r:probe_file:s0"),
            (INDEX_USER, b"mime_type", b"text/plain"),
        ]);
        let s = XattrStream::from_parts(bytes, 0, true);
        s.check_header().unwrap();
        assert_eq!(s.magic(), Some(XATTR_MAGIC));

        let entries = s.entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, INDEX_SECURITY);
        assert_eq!(entries[0].e_name, b"selinux");
        // The value starts immediately after the name, unaligned.
        assert_eq!(entries[0].value, b"u:object_r:probe_file:s0");
        assert_eq!(
            entries[0].full_name().as_deref(),
            Some(&b"security.selinux"[..]),
            "index 6 is security., not trusted."
        );
        assert_eq!(
            entries[1].full_name().as_deref(),
            Some(&b"user.mime_type"[..])
        );

        assert_eq!(
            s.get(b"security.selinux").unwrap(),
            Some(&b"u:object_r:probe_file:s0"[..])
        );
        assert_eq!(s.get(b"user.mime_type").unwrap(), Some(&b"text/plain"[..]));
        assert_eq!(s.get(b"user.absent").unwrap(), None);
        assert_eq!(s.get_by_index(INDEX_USER, b"mime_type").unwrap(), Some(&b"text/plain"[..]));

        let listed: Vec<_> = s.list().unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(listed, alloc::vec![b"security.selinux".to_vec(), b"user.mime_type".to_vec()]);
    }

    /// The index space is F2FS's own.  `trusted` and `security` are 4 and 6, and
    /// assuming ext4's numbering here is a silent mislabel, not a parse failure.
    #[test]
    fn index_space_matches_f2fs_not_ext4() {
        assert_eq!(INDEX_USER, 1);
        assert_eq!(INDEX_POSIX_ACL_ACCESS, 2);
        assert_eq!(INDEX_POSIX_ACL_DEFAULT, 3);
        assert_eq!(INDEX_TRUSTED, 4);
        assert_eq!(INDEX_LUSTRE, 5);
        assert_eq!(INDEX_SECURITY, 6);
        assert_eq!(INDEX_ADVISE, 7);
        assert_eq!(prefix_for(INDEX_TRUSTED), Some("trusted."));
        assert_eq!(prefix_for(INDEX_SECURITY), Some("security."));
        assert_eq!(prefix_for(INDEX_ADVISE), Some("system.advise"));
        assert_eq!(prefix_for(INDEX_POSIX_ACL_ACCESS), Some("system.posix_acl_access"));
        assert!(is_acl(INDEX_POSIX_ACL_ACCESS) && is_acl(INDEX_POSIX_ACL_DEFAULT));
        assert!(!is_acl(INDEX_SECURITY));
        // Unreachable indices are reported as unnamed rather than mislabelled.
        assert_eq!(prefix_for(INDEX_ENCRYPTION), None);
        assert_eq!(prefix_for(INDEX_VERITY), None);
    }

    #[test]
    fn empty_and_headerless_streams_are_not_corruption() {
        let empty = XattrStream::from_parts(alloc::vec![0u8; XATTR_HDR_SIZE], 0, false);
        empty.check_header().unwrap();
        assert_eq!(empty.magic(), Some(0));
        assert!(empty.entries().unwrap().is_empty());
        assert!(empty.list().unwrap().is_empty());

        let none = XattrStream::from_parts(Vec::new(), 0, false);
        assert_eq!(none.magic(), None);
        none.check_header().unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn a_foreign_magic_is_corruption() {
        let mut bytes = stream(&[(INDEX_USER, b"a", b"b")]);
        bytes[..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        let s = XattrStream::from_parts(bytes, 0, true);
        assert!(matches!(s.check_header(), Err(Error::Corrupt(FsError::CorruptedXattr))));
    }

    #[test]
    fn a_truncated_last_value_is_corruption_not_a_short_read() {
        let mut bytes = stream(&[(INDEX_USER, b"name", b"0123456789")]);
        // Cut the stream inside the value.
        bytes.truncate(XATTR_HDR_SIZE + XATTR_ENTRY_HDR + 4 + 5);
        let s = XattrStream::from_parts(bytes, 0, true);
        assert!(matches!(s.entries(), Err(Error::Corrupt(FsError::CorruptedXattr))));
    }

    /// The entry stride is 4-aligned, so a name+value of 6 bytes occupies 12.
    #[test]
    fn entry_stride_is_four_byte_aligned() {
        assert_eq!(align4(0), 0);
        assert_eq!(align4(1), 4);
        assert_eq!(align4(4), 4);
        assert_eq!(align4(5), 8);
        // 4 (header) + 1 (name) + 1 (value) = 6 -> stride 8
        let one = stream(&[(INDEX_USER, b"a", b"b")]);
        let s = XattrStream::from_parts(one.clone(), 0, true);
        assert_eq!(s.entries().unwrap().len(), 1);
        // A second entry therefore begins at 24 + 8.
        let two = stream(&[(INDEX_USER, b"a", b"b"), (INDEX_USER, b"c", b"d")]);
        let s2 = XattrStream::from_parts(two, 0, true);
        assert_eq!(s2.entries().unwrap().len(), 2);
        assert_eq!(s2.entries().unwrap()[1].e_name, b"c");
    }

    /// The stream can cross from the inline area into the xattr node.  The
    /// kernel assembles them into one buffer, so an entry that *begins* in the
    /// inline area must still be readable.
    #[test]
    fn an_entry_that_crosses_the_inline_block_join() {
        let bytes = stream(&[
            (INDEX_SECURITY, b"selinux", b"u:object_r:x:s0"),
            (INDEX_USER, b"second", b"value2"),
        ]);
        // Claim the first 40 bytes came from the inline area and the rest from a
        // node; parsing must be unaffected because the stream is one buffer.
        let s = XattrStream::from_parts(bytes, 40, true);
        assert_eq!(s.inline_size(), 40);
        assert!(s.has_block());
        let names: Vec<_> = s
            .entries()
            .unwrap()
            .iter()
            .filter_map(super::XattrEntry::full_name)
            .collect();
        assert_eq!(names.len(), 2);
        assert_eq!(names[0], b"security.selinux".to_vec());
        assert_eq!(names[1], b"user.second".to_vec());
    }

    #[test]
    fn expected_size_and_presence_follow_the_inode() {
        use crate::layout::{F2fsInode, INLINE_XATTR, NODE_BODY_SIZE};
        let layout_none = InodeLayout { extra_isize_units: 0, inline_xattr_addrs: 0 };
        let mut inode = F2fsInode::read(&[0u8; NODE_BODY_SIZE]);
        assert!(!XattrStream::is_present(&inode, &layout_none));
        assert_eq!(XattrStream::expected_size(&inode, &layout_none), 0);

        // Inline area only.
        let layout_inline = InodeLayout { extra_isize_units: 0, inline_xattr_addrs: 50 };
        inode.i_inline = INLINE_XATTR;
        assert!(XattrStream::is_present(&inode, &layout_inline));
        assert_eq!(XattrStream::expected_size(&inode, &layout_inline), 200);

        // Inline area plus a node.
        inode.i_xattr_nid = 7;
        assert_eq!(
            XattrStream::expected_size(&inode, &layout_inline),
            200 + XATTR_BLOCK_SIZE
        );
        // A node with no inline area is also valid (and is what the oracle image
        // produces for its root directory).
        assert_eq!(
            XattrStream::expected_size(&inode, &layout_none),
            XATTR_BLOCK_SIZE
        );
    }
}
