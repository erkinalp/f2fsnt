// SPDX-License-Identifier: GPL-2.0-only
//! # f2fs-core
//!
//! A from-scratch, platform-independent implementation of the F2FS on-disk
//! format, written to be mountable by an NT filesystem driver.
//!
//! ## Design
//!
//! * `no_std` + `alloc`: the crate must build for an NT kernel driver, so it
//!   depends on nothing outside `core` and `alloc`.  Nothing here touches the
//!   host filesystem or the network.
//! * Zero dependencies.  Everything from the CRC to the TEA directory hash is
//!   implemented here, because a kernel driver cannot link a user-space crate
//!   graph.
//! * `forbid(unsafe_code)`: on-disk parsing is the classic place where an
//!   out-of-bounds read becomes a privilege escalation, so the parser is built
//!   from checked slice operations only.
//! * Host interaction is confined to [`blockdev::BlockDevice`].  The NT and
//!   POSIX front ends differ only in how they implement that trait.
//!
//! ## Provenance
//!
//! F2FS is GPL-2.0 (Copyright (c) 2012 Samsung Electronics Co., Ltd.).  This is
//! a port of that specification: the on-disk layout, the checksum, the
//! directory hash and the block-mapping algorithm are implemented to match
//! `fs/f2fs/` and `f2fs-tools` byte for byte.  See `NOTICE`.
//!
//! # The reuse seam
//!
//! A **second, differently-architected NT-compatible target is expected**, so the
//! boundary matters more than any one host.  Two qualifications, both worth stating
//! before anyone relies on the seam:
//!
//! * It is a seam for a **Rust** host.  A host in another language cannot link this
//!   crate at all; it would have to reimplement the format.
//! * **This crate is GPL-2.0-only**, because it is a port of GPL-2.0-only code, so
//!   it cannot be linked into a GPLv3 or `LGPLv3` tree.  That rules out the Greentea
//!   OS components, whose Tofita and Caramel are LGPL-3.0.  See `NOTICE`; this is a
//!   licence boundary rather than an oversight, and it is not something a licence
//!   line can be edited out of.
//!
//! Everything host-specific is behind one trait:
//!
//! * [`BlockDevice`] — `block_count`, `read_block`, and optionally `write_block`,
//!   `is_writable`, `flush`, `read_blocks`.  That is the whole contract: a kernel
//!   driver, a user-mode server, a Windows device handle or a file on Linux is a
//!   `BlockDevice` and nothing else.
//! * The **policy API** — [`probe_volume`], [`resolve_nt_path`],
//!   [`nt_attributes`], [`volume_flags`] — is platform-neutral *logic*, decided here
//!   so it can be tested against real images on any host.
//!
//! NT-specific *concepts* live only in [`nt`] and [`vfs`]: the `STATUS_*` names,
//! `FILE_ATTRIBUTE_*`, and the IRP codes.  Nothing in the format code knows what
//! Windows is, this crate has **no dependencies at all**, and it is `no_std` apart
//! from `alloc`.  A new host implements `BlockDevice` and calls the same functions;
//! it must not need to change anything below it.

#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![warn(clippy::pedantic)]

extern crate alloc;

#[cfg(any(test, feature = "std"))]
extern crate std;

pub mod ntsec;
pub mod acl;
pub mod bit;
pub mod blockdev;
pub mod checkpoint;
pub mod crc32;
pub mod data;
pub mod dir;
pub mod error;
pub mod format;
pub mod fs;
pub mod hash;
pub mod layout;
pub mod mutate;
pub mod nat;
pub mod node;
pub mod nt;
pub mod pod;
pub mod sit;
pub mod ssa;
pub mod superblock;
pub mod vfs;
pub mod xattr;

pub use blockdev::BlockDevice;
pub use error::{Error, FsError, IoError, IoErrorKind, Result};
pub use layout::BLK_SIZE;
pub use checkpoint::Checkpoint;
pub use hash::{dentry_hash, tea_hash_name};
pub use mutate::RepairReport;
pub use mutate::{max_inline_content, Writer};
pub use nat::Nat;
pub use layout::{NAT_ENTRY_PER_BLOCK};
pub use layout::F2fsNatEntry;
pub use layout::DENTRY_OFF;
pub use layout::F2FS_SLOT_LEN;

/// `i_addr`'s byte offset in an inode block, asserted in the layout test.
pub const I_ADDR_OFFSET: usize = 360;
/// `i_links`'s byte offset in an inode block, asserted in the layout test beside its measured neighbours.
pub const I_LINKS_OFFSET: usize = 12;
pub use dir::FileType;
pub use format::{format, FormatOptions, FormatReport};
pub use fs::{BlockRef, DirEntry, F2fs, Inode};
pub use node::{Node, NodeType};
pub use nt::{decode_name, encode_name, NameError, Purpose};
pub use sit::Sit;
pub use ssa::{SummaryBlock, summary_addr};
pub use superblock::{Geometry, Superblock};
pub use vfs::{nt_attributes, probe_volume, resolve_nt_path, volume_flags, ProbeOutcome};
pub use xattr::{XattrEntry, XattrStream};

/// The volume label F2FS stores, decoded from its UTF-16 storage.
///
/// F2FS stores `volume_name` as `MAX_VOLUME_NAME` UTF-16 code units, and
/// `mkfs.f2fs` pads with NULs.
#[must_use]
pub fn decode_volume_name(raw: &[u16]) -> alloc::string::String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let mut s = alloc::string::String::with_capacity(end);
    for c in &raw[..end] {
        // A surrogate or an out-of-range unit cannot be represented; the label
        // is diagnostic only, so substitute rather than fail.
        s.push(char::from_u32(u32::from(*c)).unwrap_or('\u{FFFD}'));
    }
    s
}

/// Decodes a NUL-padded byte field such as `init_version` as lossy UTF-8.
#[must_use]
pub fn decode_nul_padded_utf8(raw: &[u8]) -> alloc::string::String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let mut s = alloc::string::String::with_capacity(end);
    for chunk in raw[..end].utf8_chunks() {
        s.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            s.push('\u{FFFD}');
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_name_stops_at_first_nul() {
        let mut raw = [0u16; 512];
        for (i, c) in "f2fsnt".encode_utf16().enumerate() {
            raw[i] = c;
        }
        assert_eq!(decode_volume_name(&raw), "f2fsnt");
        assert_eq!(decode_volume_name(&[0u16; 512]), "");
    }

    #[test]
    fn nul_padded_utf8_is_trimmed_and_lossy() {
        let mut raw = [0u8; 256];
        raw[..6].copy_from_slice(b"3.15.0");
        assert_eq!(decode_nul_padded_utf8(&raw), "3.15.0");
        raw[6] = 0xFF;
        assert_eq!(decode_nul_padded_utf8(&raw), "3.15.0\u{FFFD}");
    }
}
