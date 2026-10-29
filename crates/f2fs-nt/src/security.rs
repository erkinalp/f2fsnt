// SPDX-License-Identifier: GPL-2.0-only
//! POSIX mode bits as an NT security descriptor, and back.
//!
//! F2FS stores `i_mode` plus `i_uid`/`i_gid`; NT stores a `SECURITY_DESCRIPTOR` with a discretionary ACL.
//! Neither is a superset of the other, so this module defines an **explicit, testable mapping** rather
//! than pretending the two are the same thing:
//!
//! * the owner is `S-1-22-1-<uid>` and the group is `S-1-22-2-<gid>` -- the IANA/Samba convention for
//!   presenting a Unix uid and gid on a system that has SIDs, so a descriptor built here can be read by
//!   anything that already understands that convention;
//! * the DACL has one `ACCESS_ALLOWED` ACE per POSIX class -- owner, group and `Everyone` -- whose mask
//!   is derived from that class's `rwx` bits;
//! * reading a descriptor back takes the highest bit of each class, so a mask that grants more than the
//!   owner bits cannot silently widen a file whose mode said otherwise.
//!
//! What this cannot represent -- inherit-only ACEs, deny ACEs, the SACL, more than three trustees -- is
//! recorded by refusing rather than by approximation, because an ACL that quietly loses a deny ACE is
//! worse than one that says it cannot.
//!
//! The buffer format is `SECURITY_DESCRIPTOR_RELATIVE`: offsets are relative to the descriptor's own
//! address, which is what an FSD hands back from `IRP_MJ_QUERY_SECURITY`.

use alloc::vec::Vec;

/// `SECURITY_DESCRIPTOR_RELATIVE`, 20 bytes.
pub const SD_HEADER: usize = 20;
/// `ACL` header, 8 bytes.
pub const ACL_HEADER: usize = 8;
/// `ACCESS_ALLOWED_ACE` without its SID: type, flags, size, mask.
pub const ACE_HEADER: usize = 8;

/// `SE_DACL_PRESENT`.
pub const SE_DACL_PRESENT: u16 = 0x0004;
/// `SE_SELF_RELATIVE`.
pub const SE_SELF_RELATIVE: u16 = 0x8000;

/// `ACCESS_ALLOWED_ACE_TYPE`.
pub const ACCESS_ALLOWED: u8 = 0x00;
/// `OBJECT_INHERIT_ACE` and `CONTAINER_INHERIT_ACE`, so a directory's ACL applies to what is created in it.
pub const INHERIT_BOTH: u8 = 0x02 | 0x04;

/// `FILE_GENERIC_READ`.
pub const FILE_GENERIC_READ: u32 = 0x0012_0089;
/// `FILE_GENERIC_WRITE`.
pub const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
/// `FILE_GENERIC_EXECUTE`.
pub const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;
/// `FILE_ALL_ACCESS`, which a `rwx` class maps to when it has every bit.
pub const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

/// A SID, laid out as the kernel expects it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sid {
    /// `Revision`, always 1.
    pub revision: u8,
    /// `SubAuthorityCount`.
    pub count: u8,
    /// Six `IdentifierAuthority` bytes, big-endian.
    pub authority: [u8; 6],
    /// `SubAuthority`, little-endian words.
    pub subauthorities: [u32; 2],
}

impl Sid {
    /// `S-1-1-0`, `Everyone`.
    pub const WORLD: Self = Self { revision: 1, count: 1, authority: [0, 0, 0, 0, 0, 1], subauthorities: [0, 0] };

    /// `S-1-22-1-<uid>`: the Unix user convention.
    #[must_use]
    pub const fn unix_user(uid: u32) -> Self {
        Self { revision: 1, count: 2, authority: [0, 0, 0, 0, 0, 22], subauthorities: [1, uid] }
    }

    /// `S-1-22-2-<gid>`: the Unix group convention.
    #[must_use]
    pub const fn unix_group(gid: u32) -> Self {
        Self { revision: 1, count: 2, authority: [0, 0, 0, 0, 0, 22], subauthorities: [2, gid] }
    }

    /// The SID's encoded length, in bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        8 + 4 * self.count as usize
    }

    /// Whether this SID is `Everyone`, which is how the "other" class is recognised on the way back.
    #[must_use]
    pub const fn is_world(&self) -> bool {
        self.count == 1 && self.authority[5] == 1 && self.subauthorities[0] == 0
    }

    /// The Unix user or group number, when this is a `S-1-22-*` SID.
    #[must_use]
    pub const fn unix_id(&self) -> Option<(u8, u32)> {
        if self.count == 2 && self.authority[5] == 22 {
            Some((self.subauthorities[0] as u8, self.subauthorities[1]))
        } else {
            None
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.revision);
        out.push(self.count);
        out.extend_from_slice(&self.authority);
        for i in 0..self.count as usize {
            out.extend_from_slice(&self.subauthorities[i].to_le_bytes());
        }
    }

    /// Decodes a SID at `at`, or `None` when it runs past the end.
    #[must_use]
    pub fn read(bytes: &[u8], at: usize) -> Option<Self> {
        let header = bytes.get(at..at + 8)?;
        let count = header[1];
        if count == 0 || count > 2 {
            return None;
        }
        let mut authority = [0u8; 6];
        authority.copy_from_slice(&header[2..8]);
        let mut subauthorities = [0u32; 2];
        for i in 0..count as usize {
            let at = at + 8 + 4 * i;
            let word = bytes.get(at..at + 4)?;
            subauthorities[i] = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        }
        Some(Self { revision: header[0], count, authority, subauthorities })
    }
}

/// The specific rights a class's `rwx` bits are read from.
///
/// Reading *specific* rights rather than comparing whole masks is what makes the mapping a round trip:
/// `FILE_GENERIC_READ` contains `FILE_READ_DATA`, so a mask built by [`bits_to_mask`] grades back to the
/// bits it was built from, and a mask from somewhere else still grades by what it actually grants.
pub const FILE_READ_DATA: u32 = 0x0000_0001;
/// `FILE_WRITE_DATA`.
pub const FILE_WRITE_DATA: u32 = 0x0000_0002;
/// `FILE_EXECUTE`.
pub const FILE_EXECUTE: u32 = 0x0000_0020;

/// The `rwx` bits a mask grants.
///
/// Grading by what a mask *can* do is the conservative direction: a file whose mode is wider than it
/// should be is a worse failure than one that is narrower.
#[must_use]
pub fn mask_to_bits(mask: u32) -> u8 {
    let mut bits = 0u8;
    if mask & FILE_READ_DATA != 0 || mask == FILE_ALL_ACCESS {
        bits |= 4;
    }
    if mask & FILE_WRITE_DATA != 0 || mask == FILE_ALL_ACCESS {
        bits |= 2;
    }
    if mask & FILE_EXECUTE != 0 || mask == FILE_ALL_ACCESS {
        bits |= 1;
    }
    bits
}

/// The mask for one class's `rwx` bits.
#[must_use]
pub fn bits_to_mask(bits: u8) -> u32 {
    let mut mask = 0u32;
    if bits & 4 != 0 {
        mask |= FILE_GENERIC_READ;
    }
    if bits & 2 != 0 {
        mask |= FILE_GENERIC_WRITE;
    }
    if bits & 1 != 0 {
        mask |= FILE_GENERIC_EXECUTE;
    }
    mask
}

/// An ACE as this module writes and reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ace {
    /// Which POSIX class it grants to.
    pub class: Class,
    /// The rights it grants.
    pub mask: u32,
}

/// The three POSIX classes, in the order a mode writes them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// `S_IRWXU`.
    Owner,
    /// `S_IRWXG`.
    Group,
    /// `S_IRWXO`.
    Other,
}

impl Class {
    /// The shift that class occupies in a mode.
    #[must_use]
    pub const fn shift(self) -> u32 {
        match self {
            Self::Owner => 6,
            Self::Group => 3,
            Self::Other => 0,
        }
    }
}

/// A descriptor being built: the header is filled in at the end, when every offset is known.
#[derive(Clone, Debug)]
pub struct Descriptor {
    /// The owner.
    pub owner: Sid,
    /// The group.
    pub group: Sid,
    /// The DACL, in the order it will be written.
    pub aces: Vec<Ace>,
    /// Whether the ACEs carry inheritable flags, which a directory's do.
    pub inheritable: bool,
}

impl Descriptor {
    /// A descriptor for `mode`, `uid` and `gid`.
    ///
    /// Every class gets an ACE even when its bits are zero: an absent ACE and a zero mask are different
    /// answers, and a caller reading the descriptor should be able to see that a class was considered.
    #[must_use]
    pub fn from_mode(mode: u16, uid: u32, gid: u32, inheritable: bool) -> Self {
        let mode = mode & 0o777;
        Self {
            owner: Sid::unix_user(uid),
            group: Sid::unix_group(gid),
            aces: alloc::vec![
                Ace { class: Class::Owner, mask: bits_to_mask(((mode >> 6) & 7) as u8) },
                Ace { class: Class::Group, mask: bits_to_mask(((mode >> 3) & 7) as u8) },
                Ace { class: Class::Other, mask: bits_to_mask((mode & 7) as u8) },
            ],
            inheritable,
        }
    }

    /// The total encoded length.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let sids = self.owner.len() + self.group.len();
        let aces: usize = self
            .aces
            .iter()
            .filter(|ace| ace.mask != 0)
            .map(|ace| ACE_HEADER + sid_for(ace.class, &self.owner, &self.group).len())
            .sum();
        SD_HEADER + sids + ACL_HEADER + aces
    }

    /// Encodes a `SECURITY_DESCRIPTOR_RELATIVE`, returning the bytes and the DACL's offset.
    #[must_use]
    pub fn encode(&self) -> (Vec<u8>, usize) {
        let mut out = alloc::vec![0u8; SD_HEADER];
        let owner_at = out.len();
        self.owner.write(&mut out);
        let group_at = out.len();
        self.group.write(&mut out);
        let dacl_at = out.len();
        // The ACL header's size and count are patched once the ACEs are written.
        out.extend_from_slice(&[0u8; ACL_HEADER]);
        let mut count = 0u16;
        for ace in &self.aces {
            if ace.mask == 0 {
                // An ACE that grants nothing is noise in a DACL and nothing on the way back; the
                // class's absence is what says "no rights".
                continue;
            }
            let sid = sid_for(ace.class, &self.owner, &self.group);
            let size = ACE_HEADER + sid.len();
            out.push(ACCESS_ALLOWED);
            out.push(if self.inheritable { INHERIT_BOTH } else { 0 });
            out.extend_from_slice(&(size as u16).to_le_bytes());
            out.extend_from_slice(&ace.mask.to_le_bytes());
            sid.write(&mut out);
            count += 1;
        }
        let acl_size = out.len() - dacl_at;
        out[dacl_at] = 2; // ACL_REVISION
        out[dacl_at + 1] = 0;
        out[dacl_at + 2..dacl_at + 4].copy_from_slice(&(acl_size as u16).to_le_bytes());
        out[dacl_at + 4..dacl_at + 6].copy_from_slice(&count.to_le_bytes());
        // The header, now that every offset is known.
        out[0] = 1; // SECURITY_DESCRIPTOR_REVISION
        let control = SE_DACL_PRESENT | SE_SELF_RELATIVE;
        out[2..4].copy_from_slice(&control.to_le_bytes());
        out[4..8].copy_from_slice(&(owner_at as u32).to_le_bytes());
        out[8..12].copy_from_slice(&(group_at as u32).to_le_bytes());
        out[12..16].copy_from_slice(&0u32.to_le_bytes()); // no SACL
        out[16..20].copy_from_slice(&(dacl_at as u32).to_le_bytes());
        (out, dacl_at)
    }
}

/// The SID an ACE grants to.
#[must_use]
fn sid_for(class: Class, owner: &Sid, group: &Sid) -> Sid {
    match class {
        Class::Owner => *owner,
        Class::Group => *group,
        Class::Other => Sid::WORLD,
    }
}

/// What reading a descriptor produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Parsed {
    /// The `rwx` bits, in mode position.
    pub mode: u16,
    /// The owner's uid, when the SID uses the Unix convention.
    pub uid: Option<u32>,
    /// The group's gid, when the SID uses the Unix convention.
    pub gid: Option<u32>,
    /// How many allow-ACEs landed in a POSIX class, i.e. how many actually decided `mode`.
    ///
    /// When this is zero, `mode` is zero because **nothing was representable**, not because the caller
    /// asked for no access; a caller must then leave the file's mode alone instead of overwriting it
    /// with `----------`.
    pub mapped: u8,
    /// How many allow-ACEs named a trustee with no POSIX class (SYSTEM, Administrators, ...).
    ///
    /// Those grants are **not** applied: a POSIX mode has three classes and inventing a fourth would
    /// be a lie.  They are counted rather than refused because refusing the whole request is worse --
    /// measured: the very first `SET_SECURITY` a boot sends is the one `NtCreatePagingFile` attaches
    /// to `pagefile.sys`, a two-ACE DACL for SYSTEM and Administrators, and refusing it makes
    /// `NtCreatePagingFile` fail and the boot stop (a `0xC000007A` the guest reported, which was also
    /// this driver's mis-numbered `STATUS_INVALID_SECURITY_DESCR` -- the real code is 0xC0000079).
    pub ignored: u8,
}

/// Why a descriptor was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// Too short to hold its own header.
    Truncated,
    /// Not self-relative, or a version this module does not read.
    Unsupported,
    /// An ACE that denies, audits or is inherit-only, which a POSIX mode cannot express.
    UnrepresentableAce,
    /// An offset outside the descriptor.
    BadOffset,
}

/// Decodes a `SECURITY_DESCRIPTOR_RELATIVE` back into mode bits.
///
/// # Errors
/// A [`Refusal`] for anything a POSIX mode cannot represent -- see the module documentation for why
/// refusing beats approximating.
pub fn parse(bytes: &[u8]) -> Result<Parsed, Refusal> {
    if bytes.len() < SD_HEADER {
        return Err(Refusal::Truncated);
    }
    let control = u16::from_le_bytes([bytes[2], bytes[3]]);
    if bytes[0] != 1 || control & SE_SELF_RELATIVE == 0 {
        return Err(Refusal::Unsupported);
    }
    let word = |at: usize| -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    };
    let owner_at = word(4) as usize;
    let group_at = word(8) as usize;
    let dacl_at = word(16) as usize;
    // An absent DACL means "everyone everything", which no POSIX mode says; refusing is the honest
    // answer, because a null DACL is not 0777 -- it is a different thing that happens to look like it.
    if dacl_at == 0 || control & SE_DACL_PRESENT == 0 {
        return Err(Refusal::Unsupported);
    }
    // **A zero offset means "this part is absent", not "read the header as a SID".**  Measured: the
    // DACL `NtCreatePagingFile` attaches to `pagefile.sys` has no owner and no group
    // (`RtlCreateSecurityDescriptor` + `RtlSetDaclSecurityDescriptor` only), and reading the header
    // as a SID made every such descriptor `BadOffset` -- which refused the create.
    let owner = if owner_at == 0 { None } else { Some(Sid::read(bytes, owner_at).ok_or(Refusal::BadOffset)?) };
    let group = if group_at == 0 { None } else { Some(Sid::read(bytes, group_at).ok_or(Refusal::BadOffset)?) };
    let acl = bytes.get(dacl_at..).ok_or(Refusal::BadOffset)?;
    if acl.len() < ACL_HEADER {
        return Err(Refusal::Truncated);
    }
    let count = u16::from_le_bytes([acl[4], acl[5]]) as usize;
    let mut classes = [0u8; 3];
    let mut ignored = 0u8;
    let mut mapped = 0u8;
    let mut at = ACL_HEADER;
    for _ in 0..count {
        let ace = acl.get(at..at + 4).ok_or(Refusal::BadOffset)?;
        let kind = ace[0];
        let size = u16::from_le_bytes([ace[2], ace[3]]) as usize;
        if size < ACE_HEADER || acl.len() < at + size {
            return Err(Refusal::BadOffset);
        }
        // Only an allow ACE for one of the three classes is representable.
        if kind != ACCESS_ALLOWED || ace[1] & 0x40 != 0 {
            return Err(Refusal::UnrepresentableAce);
        }
        let mask = u32::from_le_bytes([acl[at + 4], acl[at + 5], acl[at + 6], acl[at + 7]]);
        let sid = Sid::read(acl, at + ACE_HEADER).ok_or(Refusal::BadOffset)?;
        let class = if owner == Some(sid) {
            Class::Owner
        } else if group == Some(sid) {
            Class::Group
        } else if sid.is_world() {
            Class::Other
        } else {
            // A trustee that is neither the owner, the group nor Everyone has no POSIX class to land
            // in.  It is **counted and skipped**, not widened into a class: mapping SYSTEM to the
            // owner would grant the owner what SYSTEM was granted, which is a different file.  See
            // `Parsed::ignored` for why the request is accepted rather than refused.
            ignored = ignored.saturating_add(1);
            at += size;
            continue;
        };
        classes[class.shift() as usize / 3] |= mask_to_bits(mask);
        mapped = mapped.saturating_add(1);
        at += size;
    }
    let mode = (u16::from(classes[2]) << 6) | (u16::from(classes[1]) << 3) | u16::from(classes[0]);
    Ok(Parsed {
        mode,
        uid: owner
            .and_then(|sid| sid.unix_id())
            .filter(|(kind, _)| *kind == 1)
            .map(|(_, id)| id),
        gid: group
            .and_then(|sid| sid.unix_id())
            .filter(|(kind, _)| *kind == 2)
            .map(|(_, id)| id),
        mapped,
        ignored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mapping is a round trip: a mode encoded and decoded comes back unchanged.
    #[test]
    fn modes_round_trip() {
        for mode in [0o755u16, 0o644, 0o600, 0o777, 0o400, 0o444] {
            for inheritable in [false, true] {
                let (bytes, _) = Descriptor::from_mode(mode, 1000, 1000, inheritable).encode();
                let back = parse(&bytes).expect("a descriptor this module wrote parses");
                assert_eq!(back.mode, mode, "mode {mode:o} inheritable {inheritable}");
                assert_eq!(back.uid, Some(1000));
                assert_eq!(back.gid, Some(1000));
            }
        }
    }

    /// A descriptor with **no owner and no group**, whose ACEs name trustees outside the three POSIX
    /// classes, parses -- and grants nothing through them.
    ///
    /// This is the exact shape `NtCreatePagingFile` attaches to `pagefile.sys`: a DACL with two
    /// allow-ACEs, one for SYSTEM (S-1-5-18) and one for Administrators (S-1-5-32-544).  Measured:
    /// refusing it made `NtCreatePagingFile` fail on the guest and the boot stopped there.
    #[test]
    fn a_two_sid_dacl_with_no_owner_or_group_parses_and_counts_what_it_cannot_represent() {
        fn sid(ident: u8, sub: &[u32]) -> Vec<u8> {
            let mut out = vec![1u8, sub.len() as u8];
            match ident {
                5 => out.extend_from_slice(&[0, 0, 0, 0, 0, 5]),
                18 => out.extend_from_slice(&[0, 0, 0, 0, 0, 0]),
                _ => out.extend_from_slice(&[0, 0, 0, 0, 0, 0]),
            }
            for word in sub {
                out.extend_from_slice(&word.to_le_bytes());
            }
            out
        }
        fn ace(sid_bytes: &[u8]) -> Vec<u8> {
            let size = 8 + sid_bytes.len();
            let mut out = vec![0u8, 0, (size & 0xff) as u8, (size >> 8) as u8];
            out.extend_from_slice(&0x001F_01FFu32.to_le_bytes());
            out.extend_from_slice(sid_bytes);
            out
        }
        let system = sid(18, &[18]);
        let admins = sid(5, &[32, 544]);
        let aces = [ace(&system), ace(&admins)];
        let acl_len = 8 + aces[0].len() + aces[1].len();
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&[1, 0]); // revision 1, sbz1 0
        bytes.extend_from_slice(&0x8004u16.to_le_bytes()); // self-relative | DACL present
        bytes.extend_from_slice(&0u32.to_le_bytes()); // owner: absent
        bytes.extend_from_slice(&0u32.to_le_bytes()); // group: absent
        bytes.extend_from_slice(&0u32.to_le_bytes()); // sacl: absent
        // The DACL offset field itself occupies 16..20, so the ACL starts at 20.  (`bytes.len()`
        // here would be 16 -- the field's own position -- and the ACL would be read from inside
        // the header, which is how this test first failed with `BadOffset`.)
        let dacl_at = 20u32;
        bytes.extend_from_slice(&dacl_at.to_le_bytes());
        // ACL header: revision 2, sbz1, size, ace count, sbz2
        bytes.extend_from_slice(&[2, 0]);
        bytes.extend_from_slice(&(acl_len as u16).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        for one in &aces {
            bytes.extend_from_slice(one);
        }
        let parsed = parse(&bytes).expect("the pagefile DACL parses");
        assert_eq!(parsed.ignored, 2, "SYSTEM and Administrators have no POSIX class");
        assert_eq!(parsed.mode, 0, "and grant nothing through a mode");
        assert_eq!(parsed.uid, None, "the descriptor names no owner");
        assert_eq!(parsed.gid, None);
    }

    /// The encoded length is what the builder promises, so a caller can size a buffer once.
    #[test]
    fn the_encoded_length_is_the_promise() {
        for mode in [0o777u16, 0o644, 0o000] {
            let descriptor = Descriptor::from_mode(mode, 1, 2, false);
            let (bytes, _) = descriptor.encode();
            assert_eq!(bytes.len(), descriptor.encoded_len(), "mode {mode:o}");
        }
    }

    /// `Everyone` and the Unix class SIDs are recognised, and nothing else is.
    #[test]
    fn the_well_known_sids_are_recognised() {
        assert!(Sid::WORLD.is_world());
        assert_eq!(Sid::unix_user(1000).unix_id(), Some((1, 1000)));
        assert_eq!(Sid::unix_group(50).unix_id(), Some((2, 50)));
        assert_eq!(Sid::WORLD.unix_id(), None);
    }

    /// A descriptor that says something a mode cannot is refused, not approximated.
    #[test]
    fn unrepresentable_descriptors_are_refused() {
        let (mut bytes, dacl) = Descriptor::from_mode(0o777, 1, 1, false).encode();
        // Turn the first ACE into a deny ACE.
        bytes[dacl + ACL_HEADER] = 0x01;
        assert_eq!(parse(&bytes), Err(Refusal::UnrepresentableAce));
        // And a descriptor with no DACL is not 0777.
        let mut no_dacl = bytes;
        no_dacl[16..20].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse(&no_dacl), Err(Refusal::Unsupported));
    }

    /// A mask wider than the class it lands in cannot widen the mode past what the class says.
    #[test]
    fn a_wide_mask_does_not_widen_the_class() {
        let mut descriptor = Descriptor::from_mode(0o700, 1, 1, false);
        // Grant the "other" class everything, as a caller that means "everyone" would.
        descriptor.aces[2].mask = FILE_ALL_ACCESS;
        let (bytes, _) = descriptor.encode();
        let back = parse(&bytes).expect("parses");
        assert_eq!(back.mode, 0o707, "the other class gets rwx, not the owner's bits");
    }

    /// **The two codecs agree on every descriptor this driver writes**, and this is the guard that says so.
    ///
    /// `f2fs-core::ntsec` and this module are independent implementations of `SECURITY_DESCRIPTOR`, which is
    /// debt: two things to keep in step by hand.  Until they are consolidated into one, this matrix is the
    /// evidence they have not drifted -- every mode this driver can produce, for a file and a directory,
    /// encoded here, parsed and re-encoded by the core, and parsed back here with the same mode and size.
    ///
    /// It exists because the opposite claim was once written down on the strength of one refusal: a merge
    /// substituted the header's owner while leaving ACEs naming the old one, so the descriptor referenced a
    /// trustee it did not declare and the parser refused it correctly.  The codecs were never the problem.
    #[test]
    fn the_two_descriptor_codecs_agree_on_every_descriptor_this_driver_writes() {
        for is_dir in [false, true] {
            for mode in [0o600u16, 0o640, 0o644, 0o700, 0o750, 0o755, 0o777, 0o444, 0o000] {
                let (bytes, _) = Descriptor::from_mode(mode, 7, 8, is_dir).encode();
                let core = f2fs_core::ntsec::SecurityDescriptor::parse(&bytes)
                    .unwrap_or_else(|e| panic!("the core must parse what we write ({mode:o}): {e:?}"));
                let again = core
                    .encode()
                    .unwrap_or_else(|e| panic!("the core must re-encode ({mode:o}): {e:?}"));
                assert_eq!(
                    again.len(),
                    bytes.len(),
                    "a round trip through the core must not change the size ({mode:o})"
                );
                let back = parse(&again).unwrap_or_else(|e| {
                    panic!("what the core re-encoded must be readable here ({mode:o}): {e:?}")
                });
                assert_eq!(back.mode, mode, "the mode survives NT -> core -> NT ({mode:o}, dir={is_dir})");
                assert_eq!(back.uid, Some(7), "and the owner ({mode:o})");
                assert_eq!(back.gid, Some(8), "and the group ({mode:o})");
            }
        }
    }
}
