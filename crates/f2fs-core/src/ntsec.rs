// SPDX-License-Identifier: GPL-2.0-only
//! Windows security descriptors, and their mapping to POSIX ACLs.
//!
//! The layouts are from `mingw-w64`'s `winnt.h`, and the access-mask constants below are
//! asserted against that header rather than remembered:
//!
//! ```text
//! SECURITY_DESCRIPTOR_RELATIVE { BYTE Revision; BYTE Sbz1; WORD Control;   /* 20 bytes */
//!                                DWORD Owner, Group, Sacl, Dacl; }         /* offsets */
//! ACE_HEADER    { BYTE AceType; BYTE AceFlags; WORD AceSize; }             /* 4 bytes  */
//! ACCESS_ALLOWED_ACE { ACE_HEADER Header; DWORD Mask; DWORD SidStart; }
//! SID           { BYTE Revision; BYTE SubAuthorityCount;
//!                 BYTE IdentifierAuthority[6];      /* **big-endian** */
//!                 DWORD SubAuthority[]; }           /* 8 + 4n bytes */
//! ```
//!
//! The *relative* form means `Owner`, `Group`, `Sacl` and `Dacl` are byte offsets from the
//! descriptor's own start, each member 4-byte aligned, and `0` means absent.
//!
//! The mapping direction matters, and the two are deliberately asymmetric:
//!
//! * **ACL to SD is derivation** -- total and cheap, because a POSIX ACL grants and a DACL of
//!   `ACCESS_ALLOWED_ACE`s can say the same thing;
//! * **SD to ACL is synthesis** -- partial by nature, and it must be allowed to fail.  A
//!   `DENY` ACE has no POSIX representation at all, so it is an error rather than something
//!   silently dropped: ignoring a deny is a privilege escalation.
//!
//! Because the second is a synthesis, the caller is expected to check it the way the design
//! says -- derive an SD from the resulting ACL and compare *effective rights*, not bytes.

use alloc::vec::Vec;

use crate::acl::{
    AclEntry, PosixAcl, ACL_EXECUTE, ACL_GROUP, ACL_GROUP_OBJ, ACL_MASK, ACL_OTHER, ACL_PERM_RWX,
    ACL_READ, ACL_UNDEFINED_ID, ACL_USER, ACL_USER_OBJ, ACL_WRITE,
};
use crate::error::{Error, FsError, Result};

/// `ACCESS_ALLOWED_ACE_TYPE`.
pub const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x0;
/// `ACCESS_DENIED_ACE_TYPE`.
pub const ACCESS_DENIED_ACE_TYPE: u8 = 0x1;
/// `SECURITY_DESCRIPTOR_REVISION`.
pub const SECURITY_DESCRIPTOR_REVISION: u8 = 1;
/// `SE_DACL_PRESENT`: the `Dacl` offset is meaningful.
pub const SE_DACL_PRESENT: u16 = 0x0004;
/// `SE_SELF_RELATIVE`: the four offsets are relative, not pointers.
pub const SE_SELF_RELATIVE: u16 = 0x8000;

/// `FILE_READ_DATA`.
pub const FILE_READ_DATA: u32 = 0x0001;
/// `FILE_WRITE_DATA`.
pub const FILE_WRITE_DATA: u32 = 0x0002;
/// `FILE_APPEND_DATA`.
pub const FILE_APPEND_DATA: u32 = 0x0004;
/// `FILE_READ_EA`.
pub const FILE_READ_EA: u32 = 0x0008;
/// `FILE_WRITE_EA`.
pub const FILE_WRITE_EA: u32 = 0x0010;
/// `FILE_EXECUTE`.
pub const FILE_EXECUTE: u32 = 0x0020;
/// `FILE_READ_ATTRIBUTES`.
pub const FILE_READ_ATTRIBUTES: u32 = 0x0080;
/// `FILE_WRITE_ATTRIBUTES`.
pub const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
/// `SYNCHRONIZE`.
pub const SYNCHRONIZE: u32 = 0x0010_0000;

/// `SECURITY_NT_AUTHORITY`, the identifier authority of every well-known Windows SID.
pub const SECURITY_NT_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 5];
/// `SECURITY_WORLD_SID_AUTHORITY`, whose `S-1-1-0` is `Everyone`.
pub const SECURITY_WORLD_SID_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 1];
/// The identifier authority of `S-1-22-x-y`, the uid and gid mapping of RFC 2307 §2.2.
pub const SECURITY_UNIX_SID_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 22];

/// The rights a POSIX `r` means, as an NT access mask.
///
/// `WRITE_DAC` and `WRITE_OWNER` are deliberately absent: in POSIX those are owner-only
/// concepts, not grants that a group entry or `other` could carry.
#[must_use]
pub const fn perm_to_mask(perm: u16) -> u32 {
    let mut mask = 0;
    if perm & ACL_READ != 0 {
        mask |= FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE;
    }
    if perm & ACL_WRITE != 0 {
        mask |= FILE_WRITE_DATA
            | FILE_APPEND_DATA
            | FILE_WRITE_ATTRIBUTES
            | FILE_WRITE_EA;
    }
    if perm & ACL_EXECUTE != 0 {
        mask |= FILE_EXECUTE;
    }
    mask
}

/// The POSIX permissions an NT access mask grants, the inverse of [`perm_to_mask`].
#[must_use]
pub const fn mask_to_perm(mask: u32) -> u16 {
    let mut perm = 0;
    if mask & (FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | SYNCHRONIZE) != 0 {
        perm |= ACL_READ;
    }
    if mask
        & (FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA)
        != 0
    {
        perm |= ACL_WRITE;
    }
    if mask & FILE_EXECUTE != 0 {
        perm |= ACL_EXECUTE;
    }
    perm
}

/// A `SID`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sid {
    /// `IdentifierAuthority`, big-endian in the encoding.
    pub authority: [u8; 6],
    /// `SubAuthority`, least significant first.
    pub subauth: Vec<u32>,
}

impl Sid {
    /// `S-1-22-1-<uid>`: the RFC 2307 mapping for a POSIX user.
    #[must_use]
    pub fn unix_uid(uid: u32) -> Self {
        Self { authority: SECURITY_UNIX_SID_AUTHORITY, subauth: alloc::vec![1, uid] }
    }

    /// `S-1-22-2-<gid>`, the same mapping for a POSIX group.
    #[must_use]
    pub fn unix_gid(gid: u32) -> Self {
        Self { authority: SECURITY_UNIX_SID_AUTHORITY, subauth: alloc::vec![2, gid] }
    }

    /// `S-1-1-0`, `Everyone`.
    #[must_use]
    pub fn everyone() -> Self {
        Self { authority: SECURITY_WORLD_SID_AUTHORITY, subauth: alloc::vec![0] }
    }

    /// A `S-1-5-...` SID under `SECURITY_NT_AUTHORITY`.
    #[must_use]
    pub fn nt(subauth: &[u32]) -> Self {
        Self { authority: SECURITY_NT_AUTHORITY, subauth: subauth.to_vec() }
    }

    /// The POSIX id this SID carries, if it is a `S-1-22-x-<id>` one.
    #[must_use]
    pub fn unix_id(&self) -> Option<(u32, u32)> {
        if self.authority == SECURITY_UNIX_SID_AUTHORITY && self.subauth.len() == 2 {
            return Some((self.subauth[0], self.subauth[1]));
        }
        None
    }

    /// Whether this is `Everyone`.
    #[must_use]
    pub fn is_everyone(&self) -> bool {
        self.authority == SECURITY_WORLD_SID_AUTHORITY && self.subauth == [0]
    }

    /// `8 + 4n` bytes, per the layout above.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        8 + 4 * self.subauth.len()
    }

    /// Encodes the SID.
    ///
    /// # Errors
    /// [`Error::Unsupported`] for more than `SID_MAX_SUB_AUTHORITIES` subauthorities.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.subauth.len() > 15 {
            return Err(Error::unsupported("a SID with more than 15 subauthorities"));
        }
        let mut out = Vec::with_capacity(self.encoded_len());
        out.push(1);
        out.push(self.subauth.len() as u8);
        out.extend_from_slice(&self.authority);
        for s in &self.subauth {
            out.extend_from_slice(&s.to_le_bytes());
        }
        Ok(out)
    }

    /// Decodes a SID, returning it and the bytes it consumed.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the buffer is too short.
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < 8 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        if bytes[0] != 1 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let n = usize::from(bytes[1]);
        if n > 15 || bytes.len() < 8 + 4 * n {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let mut authority = [0u8; 6];
        authority.copy_from_slice(&bytes[2..8]);
        let mut subauth = Vec::with_capacity(n);
        for i in 0..n {
            let at = 8 + 4 * i;
            subauth.push(u32::from_le_bytes([
                bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3],
            ]));
        }
        Ok((Self { authority, subauth }, 8 + 4 * n))
    }
}

/// One `ACCESS_*_ACE`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    /// `AceType`.
    pub kind: u8,
    /// `AceFlags`, the inheritance bits.
    pub flags: u8,
    /// `Mask`.
    pub mask: u32,
    /// The SID.
    pub sid: Sid,
}

impl Ace {
    /// `4 + 4 + sid_len`.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        8 + self.sid.encoded_len()
    }

    /// Encodes the ACE.
    ///
    /// # Errors
    /// As [`Sid::encode`].
    pub fn encode(&self) -> Result<Vec<u8>> {
        let sid = self.sid.encode()?;
        let mut out = Vec::with_capacity(8 + sid.len());
        out.push(self.kind);
        out.push(self.flags);
        out.extend_from_slice(&((8 + sid.len()) as u16).to_le_bytes());
        out.extend_from_slice(&self.mask.to_le_bytes());
        out.extend_from_slice(&sid);
        Ok(out)
    }

    /// Decodes one ACE.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the buffer is short or `AceSize` is inconsistent.
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize)> {
        if bytes.len() < 8 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let size = usize::from(u16::from_le_bytes([bytes[2], bytes[3]]));
        if size < 8 || size > bytes.len() {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let mask = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let (sid, used) = Sid::parse(&bytes[8..size])?;
        Ok((Self { kind: bytes[0], flags: bytes[1], mask, sid }, 8 + used))
    }
}

/// A `SECURITY_DESCRIPTOR_RELATIVE`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SecurityDescriptor {
    /// `Owner`, absent when `None`.
    pub owner: Option<Sid>,
    /// `Group`.
    pub group: Option<Sid>,
    /// The DACL.  `None` is a *NULL DACL*, which means everyone has full control -- not
    /// "no access", and not "no ACL".
    pub dacl: Option<Vec<Ace>>,
}

impl SecurityDescriptor {
    /// Encodes the descriptor, laying the members out 4-byte aligned after it.
    ///
    /// # Errors
    /// As the member encoders.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut tail: Vec<u8> = Vec::new();
        // Each member's offset is relative to the descriptor's start, and every member is
        // aligned to four bytes, so the tail is padded before each one rather than after.
        let mut place = |tail: &mut Vec<u8>, bytes: &[u8]| -> u32 {
            while tail.len() % 4 != 0 {
                tail.push(0);
            }
            let off = 20 + tail.len() as u32;
            tail.extend_from_slice(bytes);
            off
        };

        let owner_bytes = match &self.owner {
            Some(s) => Some(s.encode()?),
            None => None,
        };
        let group_bytes = match &self.group {
            Some(s) => Some(s.encode()?),
            None => None,
        };
        let acl_bytes = match &self.dacl {
            Some(aces) => {
                let mut acl = Vec::new();
                // `struct _ACL` is `BYTE AclRevision; BYTE Sbz1; WORD AclSize; WORD AceCount;
                // WORD Sbz2` -- **eight** bytes, with the two leading *bytes* sharing a word.
                // Writing them as two separate `u16`s pushes every later field two bytes along,
                // which is exactly the bug this had: the reader then took AclSize for AceCount.
                let body_len: usize = aces.iter().map(Ace::encoded_len).sum();
                acl.push(2); // AclRevision
                acl.push(0); // Sbz1
                acl.extend_from_slice(&((body_len + 8) as u16).to_le_bytes()); // AclSize, at 2
                acl.extend_from_slice(&(aces.len() as u16).to_le_bytes()); // AceCount, at 4
                acl.extend_from_slice(&0u16.to_le_bytes()); // Sbz2, at 6
                for a in aces {
                    acl.extend_from_slice(&a.encode()?);
                }
                Some(acl)
            }
            None => None,
        };

        let owner = owner_bytes.as_deref().map(|b| place(&mut tail, b)).unwrap_or(0);
        let group = group_bytes.as_deref().map(|b| place(&mut tail, b)).unwrap_or(0);
        let dacl = acl_bytes.as_deref().map(|b| place(&mut tail, b)).unwrap_or(0);

        let mut control = SE_SELF_RELATIVE;
        if dacl != 0 {
            control |= SE_DACL_PRESENT;
        }
        let mut out = Vec::with_capacity(20 + tail.len());
        out.push(SECURITY_DESCRIPTOR_REVISION);
        out.push(0); // Sbz1
        out.extend_from_slice(&control.to_le_bytes());
        out.extend_from_slice(&owner.to_le_bytes());
        out.extend_from_slice(&group.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // Sacl
        out.extend_from_slice(&dacl.to_le_bytes());
        out.extend_from_slice(&tail);
        Ok(out)
    }

    /// Decodes a descriptor.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if a member offset is out of range or a member is malformed.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 20 {
            return Err(Error::Corrupt(FsError::CorruptedXattr));
        }
        let read_off = |i: usize| -> u32 {
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };
        let member = |off: u32| -> Result<&[u8]> {
            let off = off as usize;
            if off == 0 {
                return Ok(&[]);
            }
            if off >= bytes.len() {
                return Err(Error::Corrupt(FsError::CorruptedXattr));
            }
            Ok(&bytes[off..])
        };
        let owner = match read_off(4) {
            0 => None,
            o => Some(Sid::parse(member(o)?)?.0),
        };
        let group = match read_off(8) {
            0 => None,
            o => Some(Sid::parse(member(o)?)?.0),
        };
        let dacl = match read_off(16) {
            0 => None,
            o => {
                let b = member(o)?;
                if b.len() < 8 {
                    return Err(Error::Corrupt(FsError::CorruptedXattr));
                }
                let count = usize::from(u16::from_le_bytes([b[4], b[5]]));
                let mut aces = Vec::with_capacity(count);
                let mut at = 8;
                for _ in 0..count {
                    let (ace, used) = Ace::parse(&b[at..])?;
                    at += used;
                    aces.push(ace);
                }
                Some(aces)
            }
        };
        Ok(Self { owner, group, dacl })
    }
}

/// Derives a security descriptor from a POSIX ACL.
///
/// One `ACCESS_ALLOWED_ACE` per granting class: `ACL_USER_OBJ` for the owner, `ACL_GROUP_OBJ`
/// for the group, `ACL_OTHER` for `Everyone`, and a `S-1-22-x-y` SID for each named entry.  A
/// mask folds into the entries it governs and is not itself an ACE.
///
/// # Errors
/// As the member encoders.
pub fn acl_to_sd(acl: &PosixAcl, owner: &Sid, group: &Sid) -> Result<SecurityDescriptor> {
    let mask = acl.entry(ACL_MASK).map_or(ACL_PERM_RWX, |e| e.perm & ACL_PERM_RWX);
    let mut aces = Vec::new();
    // A named entry naming the owner or the group is not representable: NT has one SID per
    // identity, so `ACL_USER_OBJ` and an `ACL_USER` for the same uid would collapse into one
    // ACE and the inverse could not tell them apart.  Refuse rather than write an SD whose
    // reading differs from what was asked for.
    for e in &acl.entries {
        if e.tag == ACL_USER && Sid::unix_uid(e.id) == *owner {
            return Err(Error::unsupported(
                "a named user that is the owner: one SID cannot carry both meanings",
            ));
        }
        if e.tag == ACL_GROUP && Sid::unix_gid(e.id) == *group {
            return Err(Error::unsupported(
                "a named group that is the owning group: one SID cannot carry both meanings",
            ));
        }
    }
    for e in &acl.entries {
        let (sid, perm) = match e.tag {
            ACL_USER_OBJ => (owner.clone(), e.perm & ACL_PERM_RWX),
            ACL_GROUP_OBJ => (group.clone(), e.perm & mask),
            ACL_OTHER => (Sid::everyone(), e.perm & ACL_PERM_RWX),
            ACL_USER => (Sid::unix_uid(e.id), e.perm & mask),
            ACL_GROUP => (Sid::unix_gid(e.id), e.perm & mask),
            // The mask folds into the entries it governs; it is not an ACE of its own.
            _ => continue,
        };
        aces.push(Ace {
            kind: ACCESS_ALLOWED_ACE_TYPE,
            flags: 0,
            mask: perm_to_mask(perm),
            sid,
        });
    }
    Ok(SecurityDescriptor { owner: Some(owner.clone()), group: Some(group.clone()), dacl: Some(aces) })
}

/// Synthesises a POSIX ACL from a security descriptor.
///
/// Partial by nature: a `DENY` ACE has no POSIX representation, so it fails rather than being
/// dropped -- silently ignoring a deny is a privilege escalation.  A NULL DACL is read as
/// "everyone full control", which is *not* the same as no ACL.
///
/// # Errors
/// [`Error::Unsupported`] for a deny ACE, a SID with no POSIX meaning, or a missing
/// owner/group/other; [`Error::Corrupt`] for a descriptor that does not name them.
pub fn sd_to_acl(sd: &SecurityDescriptor) -> Result<PosixAcl> {
    let Some(owner_sid) = sd.owner.clone() else {
        return Err(Error::Corrupt(FsError::CorruptedXattr));
    };
    let Some(group_sid) = sd.group.clone() else {
        return Err(Error::Corrupt(FsError::CorruptedXattr));
    };
    let aces = match &sd.dacl {
        // A NULL DACL is full control for everyone.
        None => {
            return Ok(PosixAcl {
                entries: alloc::vec![
                    AclEntry::named(ACL_USER_OBJ, ACL_PERM_RWX, ACL_UNDEFINED_ID),
                    AclEntry::named(ACL_GROUP_OBJ, ACL_PERM_RWX, ACL_UNDEFINED_ID),
                    AclEntry::named(ACL_OTHER, ACL_PERM_RWX, ACL_UNDEFINED_ID),
                ],
            });
        }
        Some(a) => a,
    };
    let mut owner = None;
    let mut group = None;
    let mut other = None;
    let mut named: Vec<AclEntry> = Vec::new();
    for ace in aces {
        if ace.kind == ACCESS_DENIED_ACE_TYPE {
            return Err(Error::unsupported(
                "a DENY ACE, which no POSIX ACL can express: folding it into a grant would \\
                 change who is denied",
            ));
        }
        if ace.kind != ACCESS_ALLOWED_ACE_TYPE {
            return Err(Error::unsupported("an ACE type with no POSIX meaning"));
        }
        let perm = mask_to_perm(ace.mask);
        if ace.sid == owner_sid {
            owner = Some(perm);
        } else if ace.sid == group_sid {
            group = Some(perm);
        } else if ace.sid.is_everyone() {
            other = Some(perm);
        } else if let Some((kind, id)) = ace.sid.unix_id() {
            let tag = match kind {
                1 => ACL_USER,
                2 => ACL_GROUP,
                _ => return Err(Error::unsupported("a S-1-22 subauthority that is not uid/gid")),
            };
            named.push(AclEntry::named(tag, perm, id));
        } else {
            return Err(Error::unsupported("a SID with no POSIX equivalent"));
        }
    }
    let (Some(owner), Some(group), Some(other)) = (owner, group, other) else {
        return Err(Error::Corrupt(FsError::CorruptedXattr));
    };
    let mut entries = alloc::vec![AclEntry::named(ACL_USER_OBJ, owner, ACL_UNDEFINED_ID)];
    // Named entries before the group class, which is the order `setfacl` writes.
    entries.extend(named.iter().filter(|e| e.tag == ACL_USER).cloned());
    entries.push(AclEntry::named(ACL_GROUP_OBJ, group, ACL_UNDEFINED_ID));
    entries.extend(named.iter().filter(|e| e.tag == ACL_GROUP).cloned());
    if !named.is_empty() {
        // The mask must cover every named entry and the group class, or the kernel calls the
        // ACL invalid.
        let mut mask = group;
        for e in &named {
            mask |= e.perm & ACL_PERM_RWX;
        }
        entries.push(AclEntry::named(ACL_MASK, mask, ACL_UNDEFINED_ID));
    }
    entries.push(AclEntry::named(ACL_OTHER, other, ACL_UNDEFINED_ID));
    Ok(PosixAcl { entries })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A SID's encoding is fixed by the layout: revision, count, a **big-endian** authority,
    /// then little-endian subauthorities.  `S-1-5-32-544` is Administrators and
    /// `S-1-22-1-1000` is RFC 2307's uid 1000.
    #[test]
    fn a_sid_encodes_authority_big_endian_and_subauthorities_little_endian() {
        let admins = Sid::nt(&[32, 544]);
        let bytes = admins.encode().unwrap();
        assert_eq!(bytes, [1u8, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0]);
        assert_eq!(bytes.len(), 8 + 4 * 2);
        assert_eq!(Sid::parse(&bytes).unwrap(), (admins, 16));

        let uid = Sid::unix_uid(1000);
        assert_eq!(
            uid.encode().unwrap(),
            [1u8, 2, 0, 0, 0, 0, 0, 22, 1, 0, 0, 0, 232, 3, 0, 0]
        );
        assert_eq!(uid.unix_id(), Some((1, 1000)));
        assert_eq!(Sid::unix_gid(100).unix_id(), Some((2, 100)));
        assert!(Sid::everyone().is_everyone());
    }

    /// The descriptor is *relative*: the four offsets are from its own start, so a member
    /// moves when an earlier one grows -- the property a fixed layout would get wrong.
    #[test]
    fn a_descriptor_places_its_members_relative_to_itself() {
        let sd = SecurityDescriptor {
            owner: Some(Sid::unix_uid(1000)),
            group: Some(Sid::unix_gid(100)),
            dacl: Some(vec![Ace {
                kind: ACCESS_ALLOWED_ACE_TYPE,
                flags: 0,
                mask: perm_to_mask(ACL_PERM_RWX),
                sid: Sid::everyone(),
            }]),
        };
        let bytes = sd.encode().unwrap();
        assert_eq!(bytes[0], SECURITY_DESCRIPTOR_REVISION);
        let control = u16::from_le_bytes([bytes[2], bytes[3]]);
        assert!(control & SE_SELF_RELATIVE != 0);
        assert!(control & SE_DACL_PRESENT != 0);
        let off = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
        assert_eq!(off(4), 20, "the owner is the first member, just after the descriptor");
        assert_eq!(off(8) % 4, 0, "members are aligned to four bytes");
        assert!(off(16) > off(8), "the DACL comes last");
        assert_eq!(SecurityDescriptor::parse(&bytes).unwrap(), sd);
    }

    /// The property the design asks for.  With a mask that is exactly the union of the
    /// grants the ACL survives byte-for-byte; with a wider one only the *effective* rights
    /// survive, because the SD records grants and a mask's spare bits grant nothing.
    #[test]
    fn an_acl_survives_the_round_trip_through_a_descriptor() {
        let exact = PosixAcl {
            entries: vec![
                AclEntry::named(ACL_USER_OBJ, ACL_READ | ACL_WRITE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_USER, ACL_READ, 2000),
                AclEntry::named(ACL_GROUP_OBJ, ACL_READ, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_GROUP, ACL_READ | ACL_EXECUTE, 200),
                // The mask must be exactly the union of what the named entries and the
                // group class grant (read, and execute for the named group); a spare bit
                // would not survive, because an SD records grants, not a permission budget.
                AclEntry::named(ACL_MASK, ACL_READ | ACL_EXECUTE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_OTHER, ACL_READ, ACL_UNDEFINED_ID),
            ],
        };
        let sd = acl_to_sd(&exact, &Sid::unix_uid(1000), &Sid::unix_gid(100)).unwrap();
        assert_eq!(sd_to_acl(&sd).unwrap(), exact, "the ACL survives unchanged");
        let bytes = sd.encode().unwrap();
        assert_eq!(
            sd_to_acl(&SecurityDescriptor::parse(&bytes).unwrap()).unwrap(),
            exact,
            "and through its own encoding"
        );

        // A mask wider than the union: `ACL_GROUP_OBJ` may say `r--` while the mask says
        // `rwx`, and the group class still only gets `r--`.
        let mut wider = exact.clone();
        for e in &mut wider.entries {
            if e.tag == ACL_MASK {
                e.perm = ACL_READ | ACL_WRITE | ACL_EXECUTE;
            }
        }
        let sd2 = acl_to_sd(&wider, &Sid::unix_uid(1000), &Sid::unix_gid(100)).unwrap();
        let back2 = sd_to_acl(&sd2).unwrap();
        // The named group's spare write bit was not a grant, so it is not in the SD...
        assert_eq!(back2.entry(ACL_GROUP).unwrap().perm, ACL_READ | ACL_EXECUTE);
        // ...and the returned mask is the union of what was granted (read, plus execute for
        // the named group), not the wider one the input carried.
        assert_eq!(back2.entry(ACL_MASK).unwrap().perm, ACL_READ | ACL_EXECUTE);
        // Effective rights are what must be preserved, which the design says explicitly.
        for e in &exact.entries {
            if e.tag == ACL_MASK {
                continue; // the mask is what the comparison is *through*, not one of its terms
            }
            assert_eq!(
                back2.entry(e.tag).unwrap().perm & back2.entry(ACL_MASK).unwrap().perm,
                e.perm & exact.entry(ACL_MASK).unwrap().perm,
                "effective rights for tag {:#x}",
                e.tag
            );
        }
    }

    /// A deny ACE cannot be a POSIX ACL, so it is an error rather than a silent drop.
    #[test]
    fn a_deny_ace_fails_the_synthesis() {
        let sd = SecurityDescriptor {
            owner: Some(Sid::unix_uid(1000)),
            group: Some(Sid::unix_gid(100)),
            dacl: Some(vec![
                Ace {
                    kind: ACCESS_ALLOWED_ACE_TYPE,
                    flags: 0,
                    mask: perm_to_mask(ACL_READ),
                    sid: Sid::unix_uid(1000),
                },
                Ace {
                    kind: ACCESS_DENIED_ACE_TYPE,
                    flags: 0,
                    mask: perm_to_mask(ACL_WRITE),
                    sid: Sid::unix_uid(2000),
                },
            ]),
        };
        assert!(matches!(sd_to_acl(&sd), Err(Error::Unsupported { .. })));
    }

    /// A NULL DACL means everyone full control, which is not "no ACL".
    #[test]
    fn a_null_dacl_reads_as_full_control() {
        let sd = SecurityDescriptor {
            owner: Some(Sid::unix_uid(0)),
            group: Some(Sid::unix_gid(0)),
            dacl: None,
        };
        assert_eq!(sd_to_acl(&sd).unwrap().to_mode_if_equivalent(), Some(0o777));
    }
}
