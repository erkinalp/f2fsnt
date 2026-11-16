// SPDX-License-Identifier: GPL-2.0-only
//! The mounted filesystem: lookup, enumerate and read.
//!
//! This is the seam the NT front ends consume.  Everything here is expressed in
//! byte-oriented, host-independent terms — names are `&[u8]` UTF-8, offsets are
//! `u64` — so a Windows/ReactOS driver adds only the UTF-16 conversion, the IRP
//! plumbing and the security mapping, and the `FreeLoader` reader adds only the
//! BIOS I/O.

use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use crate::checkpoint::Checkpoint;
use crate::data::{inode_addr_index, node_path};
use crate::dir::{bucket_blocks, dir_block_index, dir_blocks, DentryView, FileType};
use crate::error::{Error, FsError, Result};
// A `pub` field whose type is not reachable from the module that names it is unusable
// outside the crate -- `Inode::layout` could be read but never named, so an outside crate
// could not construct an `Inode` at all.  Re-exporting the type beside the structure that
// uses it is what makes the field's visibility mean what it says.
pub use crate::layout::InodeLayout;

use crate::layout::{
    F2fsInode, BLK_SIZE, COMPRESS_ADDR, F2FS_NAME_LEN, MAX_DIR_HASH_DEPTH,
    NEW_ADDR, NULL_ADDR,
};
use crate::nat::Nat;
use crate::node::{Node, NodeType};
use crate::superblock::{Geometry, Superblock};
use crate::BlockDevice;

/// A decoded inode together with the node block it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inode {
    /// The inode number (also the node id).
    pub ino: u32,
    /// The node block holding this inode.
    pub node: Node,
    /// The decoded inode structure.
    pub i: F2fsInode,
    /// Layout scalars resolved against the volume's feature set.  Never derive
    /// these from `i` alone; see [`InodeLayout`].
    pub layout: InodeLayout,
}

impl Inode {
    /// File size in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.i.i_size
    }

    /// POSIX mode bits.
    #[must_use]
    pub const fn mode(&self) -> u16 {
        self.i.i_mode
    }

    /// `i_blocks` as stored (F2FS counts 4096-byte units here).
    #[must_use]
    pub const fn blocks(&self) -> u64 {
        self.i.i_blocks
    }

    /// Hard-link count.
    #[must_use]
    pub const fn links(&self) -> u32 {
        self.i.i_links
    }

    /// POSIX file type from the mode.
    #[must_use]
    pub const fn file_type(&self) -> FileType {
        match self.i.i_mode & 0o170_000 {
            0o040_000 => FileType::Dir,
            0o100_000 => FileType::RegFile,
            0o120_000 => FileType::Symlink,
            0o020_000 => FileType::ChrDev,
            0o060_000 => FileType::BlkDev,
            0o010_000 => FileType::Fifo,
            0o140_000 => FileType::Sock,
            _ => FileType::Unknown,
        }
    }

    /// Whether this is a directory.
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        matches!(self.file_type(), FileType::Dir)
    }

    /// Whether this is a regular file.
    #[must_use]
    pub const fn is_file(&self) -> bool {
        matches!(self.file_type(), FileType::RegFile)
    }

    /// Whether this is a symbolic link.
    #[must_use]
    pub const fn is_symlink(&self) -> bool {
        matches!(self.file_type(), FileType::Symlink)
    }

    /// Modification time as `(seconds, nanoseconds)` since the epoch.
    #[must_use]
    pub const fn mtime(&self) -> (u64, u32) {
        (self.i.i_mtime, self.i.i_mtime_nsec)
    }

    /// Access time as `(seconds, nanoseconds)` since the epoch.
    #[must_use]
    pub const fn atime(&self) -> (u64, u32) {
        (self.i.i_atime, self.i.i_atime_nsec)
    }

    /// Status-change time as `(seconds, nanoseconds)` since the epoch.
    #[must_use]
    pub const fn ctime(&self) -> (u64, u32) {
        (self.i.i_ctime, self.i.i_ctime_nsec)
    }

    /// Owner uid.
    #[must_use]
    pub const fn uid(&self) -> u32 {
        self.i.i_uid
    }

    /// Owner gid.
    #[must_use]
    pub const fn gid(&self) -> u32 {
        self.i.i_gid
    }

    /// Usable direct data-block pointers for this inode.
    #[must_use]
    pub const fn addrs_per_inode(&self) -> u32 {
        self.layout.addrs_per_inode()
    }

    /// `MAX_INLINE_DATA` for this inode, resolved against the volume features.
    #[must_use]
    pub const fn max_inline_data(&self) -> usize {
        self.layout.max_inline_data()
    }

    /// Whether this inode is one of F2FS's special file types.
    ///
    /// These have no Windows equivalent, so a front end must *preserve* them
    /// rather than represent them; see `docs/nt-integration.md`, "Special
    /// files".
    #[must_use]
    pub const fn is_special(&self) -> bool {
        matches!(
            self.file_type(),
            FileType::ChrDev | FileType::BlkDev | FileType::Fifo | FileType::Sock
        )
    }

    /// The device number of a special inode.
    ///
    /// F2FS keeps `rdev` in the inode's **first two data-pointer slots**, offset
    /// by the dnode base, and picks the encoding from the value's range
    /// (`__get_inode_rdev()` in `fs/f2fs/inode.c`):
    ///
    /// * `i_addr[base] != 0` → the legacy encoding, 8-bit major and minor.
    /// * otherwise → the modern encoding in `i_addr[base + 1]`.
    ///
    /// Returning this explicitly is what lets the write path promise not to
    /// clobber those slots: they are *not* block pointers for a special file.
    #[must_use]
    pub fn rdev(&self) -> Option<DeviceNumber> {
        if !self.is_special() {
            return None;
        }
        let base = self.layout.extra_isize_units as usize;
        let low = *self.i.i_addr.get(base)?;
        let high = self.i.i_addr.get(base + 1).copied().unwrap_or(0);
        Some(if low != 0 {
            old_decode_dev(low)
        } else {
            new_decode_dev(high)
        })
    }
}

/// A Linux `dev_t` split into its parts, as an F2FS inode stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceNumber {
    /// Device major number.
    pub major: u32,
    /// Device minor number.
    pub minor: u32,
}

/// `old_decode_dev()`: the legacy encoding, 8 bits of major and minor.
#[must_use]
pub const fn old_decode_dev(val: u32) -> DeviceNumber {
    DeviceNumber { major: (val >> 8) & 0xFF, minor: val & 0xFF }
}

/// `new_decode_dev()`: the modern encoding, 12 + 20 bits.
#[must_use]
pub const fn new_decode_dev(dev: u32) -> DeviceNumber {
    DeviceNumber {
        major: (dev & 0x000F_FF00) >> 8,
        minor: (dev & 0xFF) | ((dev >> 12) & 0x000F_FF00),
    }
}

/// `old_valid_dev()`: whether `dev` fits the legacy encoding.
#[must_use]
pub const fn old_valid_dev(dev: DeviceNumber) -> bool {
    dev.major < 256 && dev.minor < 256
}

/// `old_encode_dev()`.
#[must_use]
pub const fn old_encode_dev(dev: DeviceNumber) -> u32 {
    ((dev.major & 0xFF) << 8) | (dev.minor & 0xFF)
}

/// `new_encode_dev()`.
#[must_use]
pub const fn new_encode_dev(dev: DeviceNumber) -> u32 {
    (dev.minor & 0xFF) | ((dev.major & 0xFFF) << 8) | ((dev.minor & !0xFF) << 12)
}

/// The identity of a data block's pointer: where it is, which node points at it,
/// and at which index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRef {
    /// The block address, or `NULL_ADDR` for a hole.
    pub blkaddr: u32,
    /// The node holding the pointer: the inode for a level-0 mapping, else the
    /// direct node.  This is the `nid` an SSA summary records.
    pub holder_nid: u32,
    /// The index within that node.  This is the `ofs_in_node` an SSA summary
    /// records.
    pub ofs_in_node: u32,
}

/// One directory entry as returned by [`F2fs::readdir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Slot index inside its dentry block, for diagnostics.
    pub slot: usize,
    /// The stored hash code.
    pub hash_code: u32,
    /// Target inode number.
    pub ino: u32,
    /// File type from the entry.
    pub file_type: FileType,
    /// Raw on-disk name bytes (UTF-8 by convention).
    pub name: Vec<u8>,
}

/// A mounted F2FS volume.
pub struct F2fs<'d> {
    dev: &'d dyn BlockDevice,
    sb: Superblock,
    ck: Checkpoint,
    nat: Nat,
}

impl<'d> F2fs<'d> {
    /// Mounts the volume on `dev`: superblock, checkpoint and NAT journal.
    ///
    /// # Errors
    /// [`Error::UnsupportedFeature`] if the volume carries feature bits whose
    /// meaning this implementation does not implement, plus any error from
    /// [`Superblock::read`] or [`Checkpoint::read`].
    pub fn mount(dev: &'d dyn BlockDevice) -> Result<Self> {
        let sb = Superblock::read(dev)?;
        let unsupported = sb.unsupported_features();
        if unsupported != 0 {
            return Err(Error::UnsupportedFeature { feature: unsupported });
        }
        let ck = Checkpoint::read(dev, &sb)?;
        // A cleanly unmounted volume has an empty NAT journal; replaying it when
        // present is what makes a dirty volume readable without fsck.
        let journal = ck.nat_journal(dev)?;
        Ok(Self { dev, sb, ck, nat: Nat::new(journal) })
    }

    /// Mounts the volume **over a NAT the caller already has**, instead of loading one.
    ///
    /// This is what lets a read see writes that have not been checkpointed.  A [`Writer`](crate::mutate::Writer)
    /// keeps the node table it has been changing in memory; a fresh [`mount`](Self::mount) would load the
    /// table from the checkpoint and know nothing of them, which is why an uncommitted write is invisible to
    /// the next mount (measured, see `f2fs-nt`'s `an_uncommitted_write_is_NOT_replayed_by_the_next_mount`).
    /// Handing the live table in is the whole difference between the two views.
    ///
    pub fn mount_with_nat(dev: &'d dyn BlockDevice, nat: Nat) -> Result<Self> {
        let sb = Superblock::read(dev)?;
        let unsupported = sb.unsupported_features();
        if unsupported != 0 {
            return Err(Error::UnsupportedFeature { feature: unsupported });
        }
        let ck = Checkpoint::read(dev, &sb)?;
        Ok(Self { dev, sb, ck, nat })
    }

    /// Builds a view from parts the caller already validated.
    ///
    /// A [`Writer`](crate::mutate::Writer) holds the superblock and checkpoint it opened with, so a view of
    /// its live node table needs **no device reads** -- the difference between a read that re-mounts the
    /// volume (nine block reads measured) and one that reads the file.
    pub(crate) fn from_parts(dev: &'d dyn BlockDevice, sb: Superblock, ck: Checkpoint, nat: Nat) -> Self {
        Self { dev, sb, ck, nat }
    }

    /// The validated superblock.
    #[must_use]
    pub const fn superblock(&self) -> &Superblock {
        &self.sb
    }

    /// The active checkpoint.
    #[must_use]
    pub const fn checkpoint(&self) -> &Checkpoint {
        &self.ck
    }

    /// The derived geometry.
    #[must_use]
    pub const fn geometry(&self) -> &Geometry {
        &self.sb.geometry
    }

    /// The root inode number (always 3 on a valid volume).
    #[must_use]
    pub const fn root_ino(&self) -> u32 {
        self.sb.geometry.root_ino
    }

    /// Whether the volume must be treated as read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.sb.created_read_only() || !self.dev.is_writable()
    }

    /// Reads the inode for `ino`.
    ///
    /// # Errors
    /// [`Error::NotFound`] if the inode is unallocated, or the corruption errors
    /// from [`Node::read`].
    pub fn inode(&self, ino: u32) -> Result<Inode> {
        let node = Node::read(self.dev, &self.nat, &self.sb.geometry, &self.ck, ino)?;
        node.check(NodeType::Inode)?;
        let i = node.inode()?;
        let layout = InodeLayout::new(&i, self.sb.geometry.feature)?;
        Ok(Inode { ino, node, i, layout })
    }

    /// The block address backing file block `block` of `inode`.
    ///
    /// `0` (`NULL_ADDR`) means a hole.  For an inline-data inode this returns
    /// [`COMPRESS_ADDR`] for block 0, matching how the reference marks "content
    /// lives in the inode".
    ///
    /// # Errors
    /// [`Error::OutOfRange`] past the addressable space, or the corruption errors
    /// from reading intermediate nodes.
    pub fn data_blkaddr(&self, inode: &Inode, block: u64) -> Result<u32> {
        Ok(self.data_block_ref(inode, block)?.blkaddr)
    }

    /// Where a data block's pointer lives: the block address, the node that
    /// holds the pointer, and the index within that node.
    ///
    /// These three are exactly what the SSA summary records for a data block
    /// (`nid` and `ofs_in_node`), which is what makes the summary area
    /// verifiable against the node tree instead of merely parseable.  Two
    /// details are load-bearing:
    ///
    /// * For a level-0 mapping the **holder is the inode itself**, and
    ///   `ofs_in_node` is the *logical* index without the extra-attribute shift,
    ///   because a reader re-applies that shift via `get_dnode_addr()`.
    /// * For levels 1-3 the holder is the **direct node**, not the indirect node
    ///   above it — the reference sets `dn->nid` to the node whose address array
    ///   actually contains the pointer.
    ///
    /// # Errors
    /// As [`Self::data_blkaddr`].
    pub fn data_block_ref(&self, inode: &Inode, block: u64) -> Result<BlockRef> {
        if inode.i.has_inline_data() {
            return Ok(BlockRef {
                blkaddr: if block == 0 { COMPRESS_ADDR } else { NULL_ADDR },
                holder_nid: inode.ino,
                ofs_in_node: 0,
            });
        }
        let geo = &self.sb.geometry;
        let path = node_path(inode.layout.addrs_per_inode(), block).ok_or(Error::OutOfRange)?;

        // Read a node only if the id is non-null; a null id is a hole, and a hole
        // still reports the holder the pointer *would* have lived in.
        let child = |nid: u32| -> Result<Option<Node>> {
            if nid == 0 {
                return Ok(None);
            }
            let n = Node::read(self.dev, &self.nat, geo, &self.ck, nid)?;
            n.check(NodeType::NonIxNode)?;
            Ok(Some(n))
        };

        match path.level {
            0 => {
                let idx = inode_addr_index(&inode.i, path.offsets[0])
                    .ok_or(Error::Corrupt(FsError::CorruptedInode))?;
                Ok(BlockRef {
                    blkaddr: inode.i.i_addr[idx],
                    holder_nid: inode.ino,
                    ofs_in_node: path.offsets[0],
                })
            }
            1 => {
                let first = inode.i.i_nid_for(path.first())?;
                match child(first)? {
                    None => Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: first,
                        ofs_in_node: path.offsets[1],
                    }),
                    Some(dn) => Ok(BlockRef {
                        blkaddr: dn.direct_addr(path.offsets[1] as usize)?,
                        holder_nid: first,
                        ofs_in_node: path.offsets[1],
                    }),
                }
            }
            2 => {
                let first = inode.i.i_nid_for(path.first())?;
                let Some(ind) = child(first)? else {
                    return Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: first,
                        ofs_in_node: path.offsets[2],
                    });
                };
                let dnid = ind.indirect_nid(path.offsets[1] as usize)?;
                match child(dnid)? {
                    None => Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: dnid,
                        ofs_in_node: path.offsets[2],
                    }),
                    Some(dn) => Ok(BlockRef {
                        blkaddr: dn.direct_addr(path.offsets[2] as usize)?,
                        holder_nid: dnid,
                        ofs_in_node: path.offsets[2],
                    }),
                }
            }
            3 => {
                let first = inode.i.i_nid_for(path.first())?;
                let Some(l1) = child(first)? else {
                    return Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: first,
                        ofs_in_node: path.offsets[3],
                    });
                };
                let nid2 = l1.indirect_nid(path.offsets[1] as usize)?;
                let Some(l2) = child(nid2)? else {
                    return Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: nid2,
                        ofs_in_node: path.offsets[3],
                    });
                };
                let dnid = l2.indirect_nid(path.offsets[2] as usize)?;
                match child(dnid)? {
                    None => Ok(BlockRef {
                        blkaddr: NULL_ADDR,
                        holder_nid: dnid,
                        ofs_in_node: path.offsets[3],
                    }),
                    Some(dn) => Ok(BlockRef {
                        blkaddr: dn.direct_addr(path.offsets[3] as usize)?,
                        holder_nid: dnid,
                        ofs_in_node: path.offsets[3],
                    }),
                }
            }
            _ => Err(Error::Corrupt(FsError::CorruptedInode)),
        }
    }

    /// Reads up to `buf.len()` bytes at `off` from `inode`.
    ///
    /// Holes and reads past EOF behave the way a POSIX read does: a hole is
    /// zero-filled and a short read past EOF is returned as-is.
    ///
    /// # Errors
    /// I/O and corruption errors.
    pub fn read(&self, inode: &Inode, off: u64, buf: &mut [u8]) -> Result<usize> {
        let size = inode.i.i_size;
        if off >= size {
            return Ok(0);
        }
        let want = usize::try_from(size - off).unwrap_or(usize::MAX).min(buf.len());
        let out = &mut buf[..want];

        if inode.i.has_inline_data() {
            self.read_inline(inode, off, out)?;
            return Ok(want);
        }

        let mut done = 0usize;
        while done < want {
            let pos = off + done as u64;
            let in_block = (pos & (BLK_SIZE as u64 - 1)) as usize;
            let n = (BLK_SIZE - in_block).min(want - done);
            let addr = self.data_blkaddr(inode, pos >> 12)?;
            if addr == NULL_ADDR || addr == NEW_ADDR {
                out[done..done + n].fill(0);
            } else {
                let mut block = alloc::vec![0u8; BLK_SIZE];
                self.dev.read_block(u64::from(addr), &mut block).map_err(Error::Io)?;
                out[done..done + n].copy_from_slice(&block[in_block..in_block + n]);
            }
            done += n;
        }
        Ok(done)
    }

    /// Reads the inline-data payload of an inode.
    fn read_inline(&self, inode: &Inode, off: u64, out: &mut [u8]) -> Result<()> {
        out.fill(0);
        // `F2FS_DATA_EXIST` clear means the inline area is allocated but empty.
        if !inode.i.has_data_exist() {
            return Ok(());
        }
        let base = inode.layout.inline_data_offset();
        let avail = inode.layout.max_inline_data().min(inode.i.i_size as usize);
        if base + avail > inode.node.bytes.len() {
            return Err(Error::Corrupt(FsError::CorruptedInode));
        }
        let src = &inode.node.bytes[base..base + avail];
        for (k, b) in out.iter_mut().enumerate() {
            let pos = usize::try_from(off).unwrap_or(usize::MAX) + k;
            if pos < src.len() {
                *b = src[pos];
            }
        }
        Ok(())
    }

    /// Reads the whole file into memory.
    ///
    /// # Errors
    /// I/O and corruption errors.
    pub fn read_all(&self, inode: &Inode) -> Result<Vec<u8>> {
        let len = usize::try_from(inode.i.i_size).map_err(|_| Error::OutOfRange)?;
        let mut out = alloc::vec![0u8; len];
        let mut off = 0usize;
        while off < len {
            let n = self.read(inode, off as u64, &mut out[off..])?;
            if n == 0 {
                break;
            }
            off += n;
        }
        Ok(out)
    }

    /// Reads a symbolic link's target.
    ///
    /// Fast symlinks keep the target in the inode (handled by
    /// [`Self::read`]'s inline path); slow symlinks keep it in a data block.
    /// Both are just file content, so this is [`Self::read_all`] with a
    /// type check.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the inode is not a symlink.
    pub fn readlink(&self, inode: &Inode) -> Result<Vec<u8>> {
        if !inode.is_symlink() {
            return Err(Error::Corrupt(FsError::CorruptedInode));
        }
        self.read_all(inode)
    }

    /// Looks up `name` in directory `dir`.
    ///
    /// With `case_insensitive` set, a hash-gated miss falls back to a linear
    /// byte-case-insensitive scan — the mechanism a Windows front end needs,
    /// since NT callers assume case-insensitive lookup.  This mirrors the
    /// reference's linear fallback for casefolded directories.
    ///
    /// # Errors
    /// [`Error::NameTooLong`] for an over-long name, [`Error::NotADirectory`]
    /// if `dir` is not a directory, and corruption/IO errors.
    pub fn lookup(
        &self,
        dir: &Inode,
        name: &[u8],
        case_insensitive: bool,
    ) -> Result<Option<u32>> {
        Ok(self.lookup_name(dir, name, case_insensitive)?.map(|(ino, _)| ino))
    }

    /// [`Self::lookup`], plus the **on-disk spelling** of the entry it found.
    ///
    /// The spelling is not a convenience: F2FS stores the case it was given, while NT may open,
    /// delete or rename a file by any case.  A handle opened as `FOO` on an entry stored `foo` has
    /// to remove or rename the *stored* bytes, because the writer's name lookup is exact.  Without
    /// this, a folded open succeeds and the following delete fails with
    /// `STATUS_OBJECT_NAME_NOT_FOUND` on a file the caller is holding.
    ///
    /// # Errors
    /// As [`Self::lookup`].
    pub fn lookup_name(
        &self,
        dir: &Inode,
        name: &[u8],
        case_insensitive: bool,
    ) -> Result<Option<(u32, Vec<u8>)>> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        if name.is_empty() || name.len() > F2FS_NAME_LEN {
            return Err(Error::NameTooLong);
        }
        let hash = crate::hash::dentry_hash(name);

        // The inode and the stored name of one slot.  A closure rather than a copy at each of the
        // success points: a name read from the wrong offset is the kind of defect this project
        // refuses to duplicate.
        let matched = |view: &DentryView<'_>, slot: usize| -> Result<(u32, Vec<u8>)> {
            let entry = view.entry(slot)?;
            let stored = view.name(slot, usize::from(entry.name_len))?;
            Ok((entry.ino, stored.to_vec()))
        };

        // Inline directories have exactly one dentry area.
        if dir.i.has_inline_dentry() {
            let view = self.inline_view(dir)?;
            if let Some(slot) = view.find(hash, name, true)?.0 {
                return Ok(Some(matched(&view, slot)?));
            }
            if case_insensitive && let Some(slot) = view.find(hash, name, false)?.0 {
                return Ok(Some(matched(&view, slot)?));
            }
            return Ok(None);
        }

        let npages = dir_blocks(dir.i.i_size);
        if npages == 0 {
            return Ok(None);
        }

        // 1) Hashed lookup, level by level, exactly as the reference does.
        let max_depth = dir.i.i_current_depth.min(MAX_DIR_HASH_DEPTH);
        for level in 0..max_depth {
            if let Some(found) = self.find_in_level(dir, level, hash, name)? {
                return Ok(Some(found));
            }
        }
        if !case_insensitive {
            return Ok(None);
        }

        // 2) Linear fallback over every dentry block.  The on-disk name is
        //    compared case-insensitively because F2FS preserves the case it was
        //    given, while the NT caller may not.
        for b in 0..npages {
            if let Some(block) = self.dir_block(dir, b)? {
                let view = DentryView::block(&block);
                if let Some(slot) = find_ci(&view, name)? {
                    return Ok(Some(matched(&view, slot)?));
                }
            }
        }
        Ok(None)
    }

    /// The dentry view for an inline directory.
    fn inline_view<'a>(&self, dir: &'a Inode) -> Result<DentryView<'a>> {
        let base = dir.layout.inline_data_offset();
        let n = dir.layout.max_inline_data();
        if base + n > dir.node.bytes.len() {
            return Err(Error::Corrupt(FsError::CorruptedInode));
        }
        Ok(DentryView::inline(&dir.layout, &dir.node.bytes[base..base + n]))
    }

    /// Reads dentry block `bidx` of `dir`, or `None` for a hole.
    ///
    /// # Errors
    /// Corruption errors from [`Self::data_blkaddr`], or I/O errors.
    pub fn dir_block(&self, dir: &Inode, bidx: u64) -> Result<Option<Vec<u8>>> {
        let addr = self.data_blkaddr(dir, bidx)?;
        if addr == NULL_ADDR || addr == NEW_ADDR {
            return Ok(None);
        }
        let mut block = alloc::vec![0u8; BLK_SIZE];
        self.dev.read_block(u64::from(addr), &mut block).map_err(Error::Io)?;
        Ok(Some(block))
    }

    /// One hashed bucket search at `level`, mirroring `find_in_level()`.
    ///
    /// Returns the inode **and the stored name**, for the same reason [`Self::lookup_name`] does:
    /// the caller may have spelled the name in another case, and the writer works in stored bytes.
    fn find_in_level(
        &self,
        dir: &Inode,
        level: u32,
        hash: u32,
        name: &[u8],
    ) -> Result<Option<(u32, Vec<u8>)>> {
        let dir_level = i32::from(dir.i.i_dir_level);
        let nbucket = crate::dir::dir_buckets(level, dir_level);
        if nbucket == 0 {
            return Ok(None);
        }
        let nblock = bucket_blocks(level);
        let bucket_no = hash % nbucket;
        let start = dir_block_index(level, dir_level, bucket_no);
        for b in start..start + u64::from(nblock) {
            if let Some(block) = self.dir_block(dir, b)? {
                let view = DentryView::block(&block);
                if let Some(slot) = view.find(hash, name, true)?.0 {
                    let entry = view.entry(slot)?;
                    let stored = view.name(slot, usize::from(entry.name_len))?;
                    return Ok(Some((entry.ino, stored.to_vec())));
                }
            }
        }
        Ok(None)
    }

    /// Enumerates the entries of a directory.
    ///
    /// Counts the inodes reachable from the root, following the directory tree.
    ///
    /// This is the **derivation** a repair uses for `valid_inode_count`: the checkpoint's number is a
    /// claim, and this walk is what a reader can actually reach.  Distinct inode numbers are counted
    /// once, so a hard link adds nothing; `.` and `..` name inodes already in the set.
    ///
    /// # Errors
    /// A dentry pointing at an inode that cannot be read, plus the usual corruption and I/O errors.
    /// A repair that gets an error here leaves the checkpoint's claim alone -- a walk that cannot
    /// finish is not a derivation.
    pub fn count_reachable_inodes(&self) -> Result<u32> {
        let mut seen = BTreeSet::new();
        let mut stack = Vec::new();
        let root_ino = self.root_ino();
        seen.insert(root_ino);
        stack.push(self.inode(root_ino)?);
        while let Some(dir) = stack.pop() {
            if !dir.is_dir() {
                continue;
            }
            let mut children = Vec::new();
            self.readdir(&dir, |entry| {
                children.push(entry.ino);
                Ok(())
            })?;
            for ino in children {
                if seen.insert(ino) {
                    stack.push(self.inode(ino)?);
                }
            }
        }
        Ok(u32::try_from(seen.len()).unwrap_or(u32::MAX))
    }

    /// Blocks are visited in index order.  Directory enumeration order is
    /// unspecified by POSIX, so this is not a deviation from the reference —
    /// only a different (and stable) order.
    ///
    /// **`.` and `..` are returned.**  F2FS stores them as real dentries, and
    /// the kernel does *not* synthesise them (`dir_emit_dots` appears nowhere in
    /// `fs/f2fs/dir.c` or `fs/f2fs/inline.c`), so the VFS layer skips them.
    /// A front end that recurses over this output must skip them too, or it will
    /// walk a directory into itself.
    ///
    /// # Errors
    /// [`Error::NotADirectory`], plus corruption and I/O errors.
    pub fn readdir(&self, dir: &Inode, mut f: impl FnMut(DirEntry) -> Result<()>) -> Result<()> {
        if !dir.is_dir() {
            return Err(Error::NotADirectory);
        }
        if dir.i.has_inline_dentry() {
            let view = self.inline_view(dir)?;
            view.for_each(|slot, de, name| {
                f(DirEntry {
                    slot,
                    hash_code: de.hash_code,
                    ino: de.ino,
                    file_type: FileType::from_raw(de.file_type).unwrap_or(FileType::Unknown),
                    name: Vec::from(name),
                })
            })?;
            return Ok(());
        }
        let npages = dir_blocks(dir.i.i_size);
        for b in 0..npages {
            let Some(block) = self.dir_block(dir, b)? else {
                continue;
            };
            let view = DentryView::block(&block);
            view.for_each(|slot, de, name| {
                f(DirEntry {
                    slot,
                    hash_code: de.hash_code,
                    ino: de.ino,
                    file_type: FileType::from_raw(de.file_type).unwrap_or(FileType::Unknown),
                    name: Vec::from(name),
                })
            })?;
        }
        Ok(())
    }

    /// Assembles `inode`'s extended-attribute stream, if it has one.
    ///
    /// # Errors
    /// [`Error::Corrupt`] with [`FsError::CorruptedXattr`] for a malformed
    /// xattr node or header, plus I/O errors.
    pub fn xattr_stream(&self, inode: &Inode) -> Result<Option<crate::xattr::XattrStream>> {
        if !crate::xattr::XattrStream::is_present(&inode.i, &inode.layout) {
            return Ok(None);
        }
        let s = crate::xattr::XattrStream::assemble(
            self.dev,
            &self.nat,
            &self.sb.geometry,
            &self.ck,
            &inode.i,
            &inode.node.bytes,
            &inode.layout,
        )?;
        s.check_header()?;
        Ok(Some(s))
    }

    /// `f2fs_listxattr`: full names and value sizes of every listable attribute.
    ///
    /// # Errors
    /// As [`Self::xattr_stream`].
    pub fn list_xattr(&self, inode: &Inode) -> Result<Vec<(Vec<u8>, usize)>> {
        match self.xattr_stream(inode)? {
            None => Ok(Vec::new()),
            Some(s) => s.list(),
        }
    }

    /// `f2fs_getxattr`: the value of one attribute, by full name.
    ///
    /// `name` is the assembled form (`security.selinux`,
    /// `system.posix_acl_access`), not the on-disk suffix.
    ///
    /// # Errors
    /// As [`Self::xattr_stream`].
    pub fn xattr(&self, inode: &Inode, name: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.xattr_stream(inode)? {
            None => Ok(None),
            Some(s) => Ok(s.get(name)?.map(Vec::from)),
        }
    }

    /// The file's DOS attribute word, if the volume carries one.
    ///
    /// See [`crate::mutate::Writer::set_dos_attributes`] for why it lives in a user xattr.  `None` means the file
    /// has none stored, and the caller then reports only the attributes it can derive (directory, readonly,
    /// archive) -- which is exactly what a file created by another operating system looks like.
    ///
    /// # Errors
    /// As [`Self::xattr`].
    pub fn dos_attributes(&self, inode: &Inode) -> Result<Option<u32>> {
        let Some(value) = self.xattr(inode, b"user.dos_attributes")? else {
            return Ok(None);
        };
        // A word of the wrong size is not one this driver wrote; reporting nothing is honest, and inventing a
        // truncation from it would be a silent guess.
        let bytes: [u8; 4] = match value.as_slice() {
            [a, b, c, d] => [*a, *b, *c, *d],
            _ => return Ok(None),
        };
        Ok(Some(u32::from_le_bytes(bytes)))
    }

    /// Resolves `name` inside `dir` to an inode, following one level.
    ///
    /// # Errors
    /// Corruption and I/O errors.
    pub fn lookup_inode(&self, dir: &Inode, name: &[u8]) -> Result<Option<Inode>> {
        match self.lookup(dir, name, false)? {
            None => Ok(None),
            Some(ino) => Ok(Some(self.inode(ino)?)),
        }
    }

    /// [`lookup_inode`](Self::lookup_inode) with NT's case-insensitive matching.
    ///
    /// NT file systems match names case-insensitively and preserve the on-disk case; a driver that
    /// only matches exactly fails an open whose path is spelled differently from the directory
    /// entry.  Measured on the guest: a system root whose tree carries `REACTOS`/`system32` is
    /// opened by ReactOS as `ReactOS`/`System32`, `ZwOpenFile` returns
    /// `STATUS_OBJECT_NAME_NOT_FOUND` for files that are on the volume, and the boot stops.
    ///
    /// # Errors
    /// Corruption and I/O errors.
    pub fn lookup_inode_ci(&self, dir: &Inode, name: &[u8]) -> Result<Option<Inode>> {
        match self.lookup(dir, name, true)? {
            None => Ok(None),
            Some(ino) => Ok(Some(self.inode(ino)?)),
        }
    }

    /// Walks an absolute, `/`-separated path from the root.
    ///
    /// # Errors
    /// [`Error::NotFound`] if a component does not exist.
    pub fn lookup_path(&self, path: &str) -> Result<Inode> {
        let mut cur = self.inode(self.root_ino())?;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let next = self
                .lookup(&cur, comp.as_bytes(), false)?
                .ok_or(Error::NotFound)?;
            cur = self.inode(next)?;
        }
        Ok(cur)
    }

    /// [`lookup_path`](Self::lookup_path) with NT's case-insensitive matching.
    ///
    /// This is the walk a Windows caller expects: every component is matched exactly first and, if
    /// that misses, case-insensitively, with the stored name left untouched.
    ///
    /// # Errors
    /// [`Error::NotFound`] if a component does not exist.
    pub fn lookup_path_ci(&self, path: &str) -> Result<Inode> {
        let mut cur = self.inode(self.root_ino())?;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let next = self
                .lookup(&cur, comp.as_bytes(), true)?
                .ok_or(Error::NotFound)?;
            cur = self.inode(next)?;
        }
        Ok(cur)
    }
}

/// Case-insensitive linear search over one dentry view.
fn find_ci(view: &DentryView<'_>, name: &[u8]) -> Result<Option<usize>> {
    let mut found = Ok(None);
    view.for_each(|slot, _de, stored| {
        if stored.len() == name.len() && ascii_eq_ignore_case(stored, name) {
            found = Ok(Some(slot));
            return Err(Error::NotFound); // short-circuit; mapped back below
        }
        Ok(())
    })
    .or_else(|e| if e == Error::NotFound { Ok(()) } else { Err(e) })?;
    found
}

/// ASCII case-insensitive comparison.
///
/// F2FS names are byte strings; only ASCII case insensitivity is attempted here
/// because full Unicode casefolding requires the volume's `s_encoding` tables and
/// the `casefold` feature.  A volume that needs it is caught at mount time by the
/// feature mask.
#[must_use]
pub(crate) fn ascii_eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Re-export for front ends that need the raw entry width.
pub use crate::dir::FileType as DirFileType;

/// The raw on-disk directory entry, for front ends that need the stored hash.
pub use crate::layout::F2fsDirEntry as RawDirEntry;
