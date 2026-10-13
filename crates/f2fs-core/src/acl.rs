// SPDX-License-Identifier: GPL-2.0-only
//! POSIX ACLs, as F2FS stores them.
//!
//! An F2FS ACL is an extended attribute with a fixed blob inside it: a version word and a
//! list of entries.  The layout is not F2FS's -- it is the kernel's, shared with every other
//! filesystem -- and comes from `include/uapi/linux/posix_acl_xattr.h`:
//!
//! ```text
//! struct posix_acl_xattr_header { __le32 a_version; };            /* 4 bytes, value 2 */
//! struct posix_acl_xattr_entry  { __le16 e_tag, e_perm;           /* 8 bytes          */
//!                                 __le32 e_id; };
//! ```
//!
//! so a four-entry ACL is 4 + 4 * 8 = 36 bytes, with no alignment or terminator: the entry
//! count is the blob's length divided by eight.  The *name* it lives under is one of the two
//! index-only names, `system.posix_acl_access` or `system.posix_acl_default`, whose `e_name`
//! is empty because the prefix is the whole name.

use alloc::vec::Vec;

use crate::error::{Error, FsError, Result};

/// `POSIX_ACL_XATTR_VERSION`: the only version this format has.
pub const POSIX_ACL_XATTR_VERSION: u32 = 0x0002;

/// `ACL_UNDEFINED_ID`, which every entry that names no user or group carries.
pub const ACL_UNDEFINED_ID: u32 = 0xFFFF_FFFF;

/// `ACL_USER_OBJ`: the file's owner, one entry, always present.
pub const ACL_USER_OBJ: u16 = 0x01;
/// `ACL_USER`: a named user, one entry each, in ascending id order.
pub const ACL_USER: u16 = 0x02;
/// `ACL_GROUP_OBJ`: the file's group, one entry, always present.
pub const ACL_GROUP_OBJ: u16 = 0x04;
/// `ACL_GROUP`: a named group, one entry each, in ascending id order.
pub const ACL_GROUP: u16 = 0x08;
/// `ACL_MASK`: the upper bound on named entries, present when any exists.
pub const ACL_MASK: u16 = 0x10;
/// `ACL_OTHER`: everyone else, one entry, always present.
pub const ACL_OTHER: u16 = 0x20;

/// `ACL_READ`.
pub const ACL_READ: u16 = 0x04;
/// `ACL_WRITE`.
pub const ACL_WRITE: u16 = 0x02;
/// `ACL_EXECUTE`.
pub const ACL_EXECUTE: u16 = 0x01;

/// The permissions a mode field can express.
pub const ACL_PERM_RWX: u16 = ACL_READ | ACL_WRITE | ACL_EXECUTE;

/// One `struct posix_acl_xattr_entry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AclEntry {
    /// `e_tag`.
    pub tag: u16,
    /// `e_perm`.
    pub perm: u16,
    /// `e_id`, [`ACL_UNDEFINED_ID`] for the owner, group and other entries.
    pub id: u32,
}

impl AclEntry {
    /// An entry that names a user or a group.
    #[must_use]
    pub const fn named(tag: u16, perm: u16, id: u32) -> Self {
        Self { tag, perm, id }
    }
}

/// A decoded ACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PosixAcl {
    /// The entries, in the order the blob lists them: owner, named users, group, named
    /// groups, mask, other.
    pub entries: Vec<AclEntry>,
}

impl PosixAcl {
    /// Decodes a blob.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the version is not [`POSIX_ACL_XATTR_VERSION`] or the length is
    /// not a whole number of eight-byte entries.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 4 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if version != POSIX_ACL_XATTR_VERSION {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let body = &bytes[4..];
        if body.len() % 8 != 0 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let mut entries = Vec::with_capacity(body.len() / 8);
        for e in body.chunks_exact(8) {
            entries.push(AclEntry {
                tag: u16::from_le_bytes([e[0], e[1]]),
                perm: u16::from_le_bytes([e[2], e[3]]),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            });
        }
        Ok(Self { entries })
    }

    /// Encodes a blob: version, then eight bytes per entry, with no padding.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.entries.len() * 8);
        out.extend_from_slice(&POSIX_ACL_XATTR_VERSION.to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.tag.to_le_bytes());
            out.extend_from_slice(&e.perm.to_le_bytes());
            out.extend_from_slice(&e.id.to_le_bytes());
        }
        out
    }

    /// The entry carrying `tag`, if there is exactly one.
    #[must_use]
    pub fn entry(&self, tag: u16) -> Option<&AclEntry> {
        self.entries.iter().find(|e| e.tag == tag)
    }

    /// Whether the ACL says anything the mode's nine bits do not.
    ///
    /// An "extended" ACL has named entries or a mask; the classic case is a plain
    /// `rwxr-xr-x` file, whose ACL is exactly owner/group/other and is stored in the mode
    /// alone.  The kernel's `posix_acl_equiv_mode` is this test.
    #[must_use]
    pub fn is_extended(&self) -> bool {
        self.entries
            .iter()
            .any(|e| matches!(e.tag, ACL_USER | ACL_GROUP | ACL_MASK))
    }

    /// The ACL a mode alone expresses: owner, group, other, in that order.
    #[must_use]
    pub fn from_mode(mode: u32) -> Self {
        let bit = |shift: u32| ((mode >> shift) & 0o7) as u16;
        Self {
            entries: alloc::vec![
                AclEntry::named(ACL_USER_OBJ, bit(6), ACL_UNDEFINED_ID),
                AclEntry::named(ACL_GROUP_OBJ, bit(3), ACL_UNDEFINED_ID),
                AclEntry::named(ACL_OTHER, bit(0), ACL_UNDEFINED_ID),
            ],
        }
    }

    /// The mode an ACL implies, or `None` if it is extended.
    ///
    /// For a non-extended ACL the mode is the three permission triples; for an extended one
    /// the mask replaces the group bits in the file's mode, which is why the kernel can only
    /// derive the mode when the ACL is equivalent.
    #[must_use]
    pub fn to_mode_if_equivalent(&self) -> Option<u32> {
        if self.is_extended() {
            return None;
        }
        let user = u32::from(self.entry(ACL_USER_OBJ)?.perm & ACL_PERM_RWX);
        let group = u32::from(self.entry(ACL_GROUP_OBJ)?.perm & ACL_PERM_RWX);
        let other = u32::from(self.entry(ACL_OTHER)?.perm & ACL_PERM_RWX);
        Some((user << 6) | (group << 3) | other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The blob is exactly what the kernel's uapi says: a version word and eight bytes per
    /// entry, no padding and no terminator, so the byte count is the whole story.
    #[test]
    fn a_blob_is_a_version_and_eight_bytes_per_entry() {
        let acl = PosixAcl {
            entries: alloc::vec![
                AclEntry::named(ACL_USER_OBJ, ACL_READ | ACL_WRITE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_USER, ACL_READ, 1000),
                AclEntry::named(ACL_GROUP_OBJ, ACL_READ | ACL_EXECUTE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_GROUP, ACL_READ, 100),
                AclEntry::named(ACL_MASK, ACL_READ | ACL_WRITE | ACL_EXECUTE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_OTHER, ACL_READ, ACL_UNDEFINED_ID),
            ],
        };
        let bytes = acl.encode();
        assert_eq!(bytes.len(), 4 + 6 * 8);
        // The version, little-endian, and then the first entry field by field.
        assert_eq!(&bytes[..4], &[0x02, 0x00, 0x00, 0x00]);
        assert_eq!(&bytes[4..6], &ACL_USER_OBJ.to_le_bytes());
        assert_eq!(&bytes[6..8], &(ACL_READ | ACL_WRITE).to_le_bytes());
        assert_eq!(&bytes[8..12], &ACL_UNDEFINED_ID.to_le_bytes());
        // The named user's id: entries start at 4 and are eight bytes, so entry 1 runs
        // 12..20 and its `e_id` is 16..20.
        assert_eq!(&bytes[16..20], &1000u32.to_le_bytes());
        assert_eq!(&bytes[12..14], &ACL_USER.to_le_bytes());
        assert_eq!(PosixAcl::parse(&bytes).unwrap(), acl);
    }

    /// A wrong version or a ragged length is corruption, not a short ACL.
    #[test]
    fn a_malformed_blob_is_rejected() {
        assert!(PosixAcl::parse(&[]).is_err());
        assert!(PosixAcl::parse(&[1, 0, 0, 0]).is_err(), "version 1");
        let mut good = PosixAcl::from_mode(0o644).encode();
        assert!(PosixAcl::parse(&good).is_ok());
        good.push(0);
        assert!(PosixAcl::parse(&good).is_err(), "not a whole entry");
    }

    /// A mode's ACL is three entries and no mask; anything with named entries is extended.
    #[test]
    fn a_mode_is_equivalent_but_a_named_entry_is_not() {
        let acl = PosixAcl::from_mode(0o754);
        assert!(!acl.is_extended());
        assert_eq!(acl.to_mode_if_equivalent(), Some(0o754));
        assert_eq!(acl.entries.len(), 3);

        let mut extended = acl.clone();
        extended.entries.insert(1, AclEntry::named(ACL_USER, ACL_READ | ACL_WRITE, 1000));
        extended.entries.insert(4, AclEntry::named(ACL_MASK, ACL_PERM_RWX, ACL_UNDEFINED_ID));
        assert!(extended.is_extended(), "a named user makes it extended");
        assert_eq!(extended.to_mode_if_equivalent(), None, "the mode cannot express it");
    }
}
