// SPDX-License-Identifier: GPL-2.0-only
//! The NT-facing surface that is testable off Windows.
//!
//! A filesystem driver contains three kinds of code: the host plumbing (IRPs,
//! device objects) which can only run on NT, the *policy* (what to advertise,
//! how to resolve a name, whether to claim a volume) which is pure logic, and the
//! format itself.  Only the first is untestable here, so the policy lives in the
//! core where it is exercised against real images, and `f2fs.sys` is left as
//! glue.
//!
//! Three things are specified here:
//!
//! * [`probe_volume`] — the decision an FSD must make on `IRP_MN_MOUNT_VOLUME`.
//!   The I/O manager offers *every* volume to *every* registered filesystem, so
//!   this must return a verdict for arbitrary bytes and must never panic or
//!   propagate an error the driver would have to invent a status for.
//! * [`nt_attributes`] — F2FS mode and flags to `FILE_ATTRIBUTE_*`.
//! * [`volume_flags`] — the `FileFsAttributeInformation` capability mask.
//!   This is the honest part: it advertises only what is implemented, so it
//!   changes when a capability lands rather than when a document is edited.
//!   In particular it does **not** claim `FILE_NAMED_STREAMS` or
//!   `FILE_PERSISTENT_ACLS` yet, because the write path that would honour them
//!   does not exist.
//!
//! See `docs/nt-integration.md` for the surrounding design.

use alloc::vec::Vec;

use crate::error::{Error, FsError};
use crate::fs::{F2fs, Inode};
use crate::layout::{F2FS_IMMUTABLE_FL, F2FS_APPEND_FL};
use crate::nt::{encode_name, Purpose};
use crate::superblock::Superblock;
use crate::BlockDevice;

// ---------------------------------------------------------------------------
// Volume probing
// ---------------------------------------------------------------------------

/// The verdict of examining a volume, mirroring what an FSD needs to decide
/// whether to claim it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProbeOutcome {
    /// A mountable F2FS volume.
    Mountable {
        /// Total 4 KiB blocks the superblock claims.
        block_count: u64,
        /// First block of the main area.
        main_blkaddr: u32,
        /// Segments in the main area.
        segment_count_main: u32,
    },
    /// Not an F2FS volume.  This is the expected answer for most volumes and is
    /// not a failure: the FSD declines and the I/O manager tries the next one.
    NotF2fs,
    /// A real F2FS volume using a feature this implementation does not implement.
    UnsupportedFeature(u32),
    /// A real F2FS volume that is structurally damaged; the driver must not
    /// mount it read-write.
    Damaged(&'static str),
    /// The device itself failed, which is a hardware fault rather than a format
    /// mismatch and must not be reported as "not our filesystem".
    DeviceFailed,
}

impl ProbeOutcome {
    /// Whether the driver should mount.
    #[must_use]
    pub const fn is_mountable(self) -> bool {
        matches!(self, Self::Mountable { .. })
    }

    /// The NT status name a driver should return.
    ///
    /// *Declining* is `STATUS_UNRECOGNIZED_VOLUME`; a damaged volume is
    /// `STATUS_FILE_CORRUPT_ERROR`; a device fault is the device's own status,
    /// which the driver must propagate rather than disguise.
    #[must_use]
    pub const fn nt_status_name(self) -> &'static str {
        match self {
            Self::Mountable { .. } => "STATUS_SUCCESS",
            Self::NotF2fs => "STATUS_UNRECOGNIZED_VOLUME",
            Self::UnsupportedFeature(_) => "STATUS_UNRECOGNIZED_VOLUME",
            Self::Damaged(_) => "STATUS_FILE_CORRUPT_ERROR",
            Self::DeviceFailed => "STATUS_IO_DEVICE_ERROR",
        }
    }

    /// A short explanation for the driver's debug output.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Mountable { .. } => "f2fs",
            Self::NotF2fs => "no f2fs superblock magic",
            Self::UnsupportedFeature(_) => "f2fs with unsupported features",
            Self::Damaged(why) => why,
            Self::DeviceFailed => "device read failed",
        }
    }
}

/// Classifies a volume without mounting it.
///
/// Never panics and never propagates an error: an FSD has to answer for
/// arbitrary bytes, including a truncated device, a zeroed one, and one holding
/// some other filesystem.
#[must_use]
pub fn probe_volume(dev: &dyn BlockDevice) -> ProbeOutcome {
    // Boxed: the caller's frame holds a pointer, and the 3 KB of on-disk structure stays inside
    // `Superblock::read_boxed`.  A dispatch handler has 12 KB of stack in total (see
    // `docs/nt-integration.md`), and holding the value here then calling into the parse nested two.
    match Superblock::read_boxed(dev) {
        Err(Error::NoValidSuperblock | Error::BadSuperblock { .. } | Error::UnsupportedBlockSize { .. }) => {
            ProbeOutcome::NotF2fs
        }
        // An out-of-range read means the device is too small for an F2FS
        // superblock, which is a format mismatch; anything else is the device's
        // fault and must not be disguised as "not our filesystem".
        Err(Error::Io(crate::error::IoError {
            kind: crate::error::IoErrorKind::OutOfRange,
            ..
        })) => ProbeOutcome::NotF2fs,
        Err(Error::Io(_)) => ProbeOutcome::DeviceFailed,
        Err(Error::UnsupportedFeature { feature }) => ProbeOutcome::UnsupportedFeature(feature),
        Err(Error::Corrupt(_)) => ProbeOutcome::Damaged("superblock is inconsistent"),
        Err(Error::NoValidCheckpoint | Error::BadCheckpoint { .. }) => {
            ProbeOutcome::Damaged("no valid checkpoint")
        }
        Err(Error::ChecksumMismatch { .. }) => ProbeOutcome::Damaged("checksum mismatch"),
        Err(_) => ProbeOutcome::NotF2fs,
        Ok(sb) => {
            let unsupported = sb.unsupported_features();
            if unsupported != 0 {
                return ProbeOutcome::UnsupportedFeature(unsupported);
            }
            // The superblock alone is not enough to mount: a volume with no valid
            // checkpoint is damaged, not absent.
            match crate::checkpoint::Checkpoint::read(dev, &sb) {
                Ok(_) => ProbeOutcome::Mountable {
                    block_count: sb.geometry.block_count,
                    main_blkaddr: sb.geometry.main_blkaddr,
                    segment_count_main: sb.geometry.segment_count_main,
                },
                Err(Error::Io(crate::error::IoError {
                    kind: crate::error::IoErrorKind::OutOfRange,
                    ..
                })) => ProbeOutcome::Damaged("device is smaller than the main area"),
                Err(Error::Io(_)) => ProbeOutcome::DeviceFailed,
                Err(Error::Corrupt(FsError::InvalidCurseg)) => {
                    ProbeOutcome::Damaged("checkpoint names a bad current segment")
                }
                Err(Error::NoValidCheckpoint) => ProbeOutcome::Damaged("no valid checkpoint"),
                Err(_) => ProbeOutcome::Damaged("checkpoint failed validation"),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Attributes
// ---------------------------------------------------------------------------

/// `FILE_ATTRIBUTE_READONLY`.
pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
/// `FILE_ATTRIBUTE_HIDDEN`.
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
/// `FILE_ATTRIBUTE_SYSTEM`.
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
/// `FILE_ATTRIBUTE_DIRECTORY`.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// `FILE_ATTRIBUTE_ARCHIVE`.
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
/// `FILE_ATTRIBUTE_NORMAL`.
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
/// `FILE_ATTRIBUTE_REPARSE_POINT`.
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Maps an F2FS inode's mode and flags to `FILE_ATTRIBUTE_*`.
///
/// `i_flags` matters as much as the mode: F2FS's immutable and append-only flags
/// have no NT equivalent, so they must surface as `READONLY` or a caller that
/// opens the file for writing will be told it succeeded and then fail.
#[must_use]
pub fn nt_attributes(inode: &Inode) -> u32 {
    let mut a = 0u32;
    if inode.is_dir() {
        a |= FILE_ATTRIBUTE_DIRECTORY;
    } else {
        a |= FILE_ATTRIBUTE_ARCHIVE;
    }
    if inode.is_symlink() {
        a |= FILE_ATTRIBUTE_REPARSE_POINT;
    }
    // A file nobody may write is read-only in the NT sense.  This uses the
    // permission bits rather than the owner, because NT's READONLY attribute is
    // a property of the file, not of the caller.
    if inode.mode() & 0o222 == 0 {
        a |= FILE_ATTRIBUTE_READONLY;
    }
    // F2FS's immutable and append-only flags.
    if inode.i.i_flags & (F2FS_IMMUTABLE_FL | F2FS_APPEND_FL) != 0 {
        a |= FILE_ATTRIBUTE_READONLY;
    }
    // The Unix convention, which NT's HIDDEN matches closely enough.
    if inode.i.i_namelen > 0 && inode.i.i_name[0] == b'.' {
        a |= FILE_ATTRIBUTE_HIDDEN;
    }
    a
}

// ---------------------------------------------------------------------------
// Volume capability advertisement
// ---------------------------------------------------------------------------

/// `FILE_CASE_SENSITIVE_SEARCH`.
pub const FILE_CASE_SENSITIVE_SEARCH: u32 = 0x0000_0001;
/// `FILE_CASE_PRESERVED_NAMES`.
pub const FILE_CASE_PRESERVED_NAMES: u32 = 0x0000_0002;
/// `FILE_UNICODE_ON_DISK`.
pub const FILE_UNICODE_ON_DISK: u32 = 0x0000_0004;
/// `FILE_PERSISTENT_ACLS`.
pub const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
/// `FILE_FILE_COMPRESSION`.
pub const FILE_FILE_COMPRESSION: u32 = 0x0000_0010;
/// `FILE_VOLUME_QUOTAS`.
pub const FILE_VOLUME_QUOTAS: u32 = 0x0000_0020;
/// `FILE_SUPPORTS_SPARSE_FILES`.
pub const FILE_SUPPORTS_SPARSE_FILES: u32 = 0x0000_0040;
/// `FILE_SUPPORTS_REPARSE_POINTS`.
pub const FILE_SUPPORTS_REPARSE_POINTS: u32 = 0x0000_0080;
/// `FILE_SUPPORTS_OBJECT_IDS`.
pub const FILE_SUPPORTS_OBJECT_IDS: u32 = 0x0001_0000;
/// `FILE_SUPPORTS_ENCRYPTION`.
pub const FILE_SUPPORTS_ENCRYPTION: u32 = 0x0002_0000;
/// `FILE_NAMED_STREAMS`.
pub const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
/// `FILE_READ_ONLY_VOLUME`.
pub const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;
/// `FILE_SUPPORTS_HARD_LINKS`.
pub const FILE_SUPPORTS_HARD_LINKS: u32 = 0x0040_0000;
/// `FILE_SUPPORTS_EXTENDED_ATTRIBUTES`.
pub const FILE_SUPPORTS_EXTENDED_ATTRIBUTES: u32 = 0x0080_0000;
/// `FILE_SUPPORTS_OPEN_BY_FILE_ID`.
pub const FILE_SUPPORTS_OPEN_BY_FILE_ID: u32 = 0x0100_0000;
/// `FILE_SUPPORTS_USN_JOURNAL`.
pub const FILE_SUPPORTS_USN_JOURNAL: u32 = 0x0200_0000;

/// The capability mask to publish in `FileFsAttributeInformation`.
///
/// Deliberately conservative, and each omission is a statement about
/// implementation state rather than about F2FS:
///
/// * `CASE_PRESERVED_NAMES` and `UNICODE_ON_DISK` — names are stored verbatim as
///   UTF-8 and converted at the boundary.
/// * `SUPPORTS_REPARSE_POINTS` — symlinks are served as
///   `IO_REPARSE_TAG_SYMLINK` and `IO_REPARSE_TAG_MOUNT_POINT`.
/// * `SUPPORTS_HARD_LINKS` — `i_links` is a real link count.
/// * **not** `CASE_SENSITIVE_SEARCH` — NT callers and most of `\WINDOWS` assume
///   a case-insensitive search, which the driver performs; claiming F2FS's real
///   case sensitivity would break far more than it fixes, and a casefold volume
///   that genuinely wants it is an opt-in.
/// * **not** `NAMED_STREAMS` — the xattrs that would back streams are readable
///   but not yet writable, so claiming streams would let a caller create a
///   `:Zone.Identifier` stream that silently vanishes.
/// * **not** `PERSISTENT_ACLS` — POSIX ACLs are readable, but a security
///   descriptor cannot yet be written back, so a caller setting an ACL would be
///   misled.
/// * **not** `EXTENDED_ATTRIBUTES`, `ENCRYPTION`, `OBJECT_IDS`, `USN_JOURNAL`,
///   `VOLUME_QUOTAS`, `SPARSE_FILES`, `FILE_COMPRESSION` — no implementation.
#[must_use]
pub const fn volume_flags(read_only: bool) -> u32 {
    let mut f = FILE_CASE_PRESERVED_NAMES
        | FILE_UNICODE_ON_DISK
        | FILE_SUPPORTS_REPARSE_POINTS
        | FILE_SUPPORTS_HARD_LINKS;
    if read_only {
        f |= FILE_READ_ONLY_VOLUME;
    }
    f
}

/// Whether `flags` is a subset of what [`volume_flags`] advertises.
///
/// Used by tests to keep the mask honest: a capability cannot be advertised
/// without naming the code that implements it.
#[must_use]
pub const fn advertises(flags: u32, capability: u32) -> bool {
    flags & capability == capability
}

// ---------------------------------------------------------------------------
// Path resolution
// ---------------------------------------------------------------------------

/// Errors specific to resolving an NT path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathError {
    /// A component was not encodable as an F2FS name.
    BadComponent(crate::nt::NameError),
    /// A component did not exist.
    Missing,
    /// A component of the path was not a directory.
    NotADirectory,
}

impl PathError {
    /// The NT status name a driver should return.
    #[must_use]
    pub const fn nt_status_name(self) -> &'static str {
        match self {
            Self::BadComponent(e) => e.nt_status_name(),
            Self::Missing => "STATUS_OBJECT_NAME_NOT_FOUND",
            Self::NotADirectory => "STATUS_OBJECT_PATH_INVALID",
        }
    }
}

/// Splits an NT path into components.
///
/// Handles a leading separator, repeated separators, a trailing separator, and
/// both `\` and `/` (NT accepts either).  `.` is dropped; `..` is returned as a
/// component so the caller can walk to `i_pino`.
#[must_use]
pub fn split_nt_path(path: &[u16]) -> Vec<&[u16]> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, &c) in path.iter().enumerate() {
        let is_sep = c == u16::from(b'\\') || c == u16::from(b'/');
        if is_sep {
            if let Some(s) = start.take() {
                out.push(&path[s..i]);
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        out.push(&path[s..]);
    }
    out.retain(|c| !(c.len() == 1 && c[0] == u16::from(b'.')));
    out
}

/// Resolves an NT path against a mounted volume.
///
/// `..` walks to the parent recorded in `i_pino`, which F2FS stores, rather than
/// to a synthetic parent — so a hard-linked directory behaves correctly.
///
/// # Errors
/// [`PathError::BadComponent`] for an unencodable component,
/// [`PathError::Missing`] for a component that does not exist, and
/// [`PathError::NotADirectory`] if an intermediate component is not a directory.
pub fn resolve_nt_path(
    fs: &F2fs<'_>,
    path: &[u16],
    case_insensitive: bool,
) -> core::result::Result<Inode, PathError> {
    let mut cur = fs.inode(fs.root_ino()).map_err(|_| PathError::Missing)?;
    for component in split_nt_path(path) {
        if component == [u16::from(b'.'), u16::from(b'.')] {
            // The root's `i_pino` is 0, which would address nid 0; stay put.
            if cur.ino != fs.root_ino() && cur.i.i_pino != 0 {
                cur = fs.inode(cur.i.i_pino).map_err(|_| PathError::Missing)?;
            }
            continue;
        }
        if !cur.is_dir() {
            return Err(PathError::NotADirectory);
        }
        let name = encode_name(component, Purpose::Lookup).map_err(PathError::BadComponent)?;
        let ino = fs
            .lookup(&cur, &name, case_insensitive)
            .map_err(|_| PathError::Missing)?
            .ok_or(PathError::Missing)?;
        cur = fs.inode(ino).map_err(|_| PathError::Missing)?;
    }
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::{String, ToString};
    use crate::blockdev::VecDevice;
    use crate::format::{format, FormatOptions};

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn path_splitting_handles_the_awkward_shapes() {
        let cases: [(&str, &[&str]); 7] = [
            (r"\WINDOWS\system32", &["WINDOWS", "system32"]),
            ("WINDOWS\\system32", &["WINDOWS", "system32"]),
            (r"\\a\\\b\\", &["a", "b"]),
            (r"\", &[]),
            ("", &[]),
            (r"a\..\b", &["a", "..", "b"]),
            (r".\a\..\..\b", &["a", "..", "..", "b"]),
        ];
        for (input, want) in cases {
            let p = utf16(input);
            let got: Vec<String> = split_nt_path(&p)
                .into_iter()
                .map(String::from_utf16_lossy)
                .collect();
            let want: Vec<String> = want.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(got, want, "splitting {input:?}");
        }
    }

    #[test]
    fn a_volume_we_formatted_probes_as_mountable() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let outcome = probe_volume(&dev);
        assert!(outcome.is_mountable(), "{outcome:?}");
        match outcome {
            ProbeOutcome::Mountable { block_count, main_blkaddr, segment_count_main } => {
                assert_eq!(block_count, 16384);
                assert_eq!(main_blkaddr, 4096);
                assert_eq!(segment_count_main, 24);
            }
            _ => unreachable!(),
        }
        assert_eq!(outcome.nt_status_name(), "STATUS_SUCCESS");
    }

    /// The FSD is offered every volume, so the probe must classify arbitrary
    /// bytes without panicking and without claiming them.
    #[test]
    fn arbitrary_volumes_are_declined_not_claimed() {
        // All zeros.
        let zero = VecDevice::zeroed(4096);
        assert_eq!(probe_volume(&zero), ProbeOutcome::NotF2fs);
        assert_eq!(probe_volume(&zero).nt_status_name(), "STATUS_UNRECOGNIZED_VOLUME");

        // A plausible-looking but wrong magic.
        let mut data = alloc::vec![0u8; 512 * 4096];
        data[1024..1028].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let wrong = VecDevice::new(data).unwrap();
        assert_eq!(probe_volume(&wrong), ProbeOutcome::NotF2fs);

        // A foreign filesystem's first bytes.
        let mut ext = alloc::vec![0u8; 512 * 4096];
        ext[1080..1082].copy_from_slice(&0x53EFu16.to_le_bytes()); // ext magic
        let ext = VecDevice::new(ext).unwrap();
        assert_eq!(probe_volume(&ext), ProbeOutcome::NotF2fs);

        // Too small to hold a superblock at all.
        let tiny = VecDevice::zeroed(1);
        assert_eq!(probe_volume(&tiny), ProbeOutcome::NotF2fs);
    }

    /// A real F2FS superblock with no checkpoint must be reported as damaged,
    /// not declined: mounting it read-write would be worse than refusing.
    #[test]
    fn a_damaged_volume_is_distinguished_from_a_foreign_one() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        // Destroy both checkpoint packs.
        let zero = alloc::vec![0u8; crate::layout::BLK_SIZE];
        for blk in [512u64, 513, 1024, 1025] {
            dev.write_block(blk, &zero).unwrap();
        }
        let outcome = probe_volume(&dev);
        assert!(!outcome.is_mountable());
        assert!(!matches!(outcome, ProbeOutcome::NotF2fs), "must not look like a foreign volume");
        assert_eq!(outcome.nt_status_name(), "STATUS_FILE_CORRUPT_ERROR");
    }

    #[test]
    fn attributes_reflect_type_and_writeability() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let root = fs.inode(fs.root_ino()).unwrap();
        let a = nt_attributes(&root);
        assert_ne!(a & FILE_ATTRIBUTE_DIRECTORY, 0);
        assert_eq!(a & FILE_ATTRIBUTE_ARCHIVE, 0, "directories are not archive");
        assert_eq!(a & FILE_ATTRIBUTE_READONLY, 0, "mode 0755 is writable by owner");

        // A mode with no write bit anywhere is read-only in the NT sense.
        let mut ro = root.clone();
        ro.i.i_mode = 0o040555;
        assert_ne!(nt_attributes(&ro) & FILE_ATTRIBUTE_READONLY, 0);

        // The immutable and append-only flags must surface as read-only, because
        // NT has no equivalent and a caller must not be told it can write.
        let mut imm = root.clone();
        imm.i.i_mode = 0o100644;
        imm.i.i_flags = F2FS_IMMUTABLE_FL;
        assert_ne!(nt_attributes(&imm) & FILE_ATTRIBUTE_READONLY, 0);
        imm.i.i_flags = F2FS_APPEND_FL;
        assert_ne!(nt_attributes(&imm) & FILE_ATTRIBUTE_READONLY, 0);

        // A symlink is a reparse point, not a directory or a plain file.
        let mut link = root.clone();
        link.i.i_mode = 0o120777;
        link.i.i_flags = 0;
        let la = nt_attributes(&link);
        assert_ne!(la & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        assert_eq!(la & FILE_ATTRIBUTE_DIRECTORY, 0);
    }

    /// The advertised mask must match what is implemented.  This is the test
    /// that stops the mask from drifting ahead of the code.
    #[test]
    fn the_capability_mask_advertises_only_implemented_capabilities() {
        let ro = volume_flags(true);
        let rw = volume_flags(false);
        assert!(advertises(rw, FILE_CASE_PRESERVED_NAMES));
        assert!(advertises(rw, FILE_UNICODE_ON_DISK));
        assert!(advertises(rw, FILE_SUPPORTS_REPARSE_POINTS));
        assert!(advertises(rw, FILE_SUPPORTS_HARD_LINKS));
        assert!(!advertises(rw, FILE_READ_ONLY_VOLUME));
        assert!(advertises(ro, FILE_READ_ONLY_VOLUME), "a read-only volume says so");

        // Deliberately withheld, each for a stated reason.
        for cap in [
            FILE_CASE_SENSITIVE_SEARCH, // NT callers assume case-insensitive search
            FILE_NAMED_STREAMS,         // xattr-backed streams are readable, not writable
            FILE_PERSISTENT_ACLS,       // a security descriptor cannot be written back
            FILE_SUPPORTS_EXTENDED_ATTRIBUTES,
            FILE_SUPPORTS_ENCRYPTION,
            FILE_SUPPORTS_OBJECT_IDS,
            FILE_SUPPORTS_USN_JOURNAL,
            FILE_VOLUME_QUOTAS,
            FILE_SUPPORTS_SPARSE_FILES,
            FILE_FILE_COMPRESSION,
        ] {
            assert!(!advertises(rw, cap), "must not advertise {cap:#x} yet");
        }
    }

    #[test]
    fn path_resolution_walks_a_real_tree() {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let fs = F2fs::mount(&dev).unwrap();

        // The root, by several spellings.
        for p in ["", r"\", ".", r"\."] {
            let i = resolve_nt_path(&fs, &utf16(p), false).unwrap();
            assert_eq!(i.ino, fs.root_ino(), "path {p:?}");
        }
        // A missing component is Missing, not a panic.
        assert_eq!(
            resolve_nt_path(&fs, &utf16(r"\absent"), false).unwrap_err(),
            PathError::Missing
        );
        // Past the root, `..` stays at the root rather than addressing nid 0.
        let i = resolve_nt_path(&fs, &utf16(r"\..\..\.."), false).unwrap();
        assert_eq!(i.ino, fs.root_ino());
        // `/` is a separator to the splitter, so it can never appear *inside* a
        // component: `\a/b` is two components, and the first is simply absent.
        assert_eq!(
            resolve_nt_path(&fs, &utf16(r"\a/b"), false).unwrap_err(),
            PathError::Missing
        );
        // An unencodable component is reported as such rather than as Missing.
        // A lone surrogate reaches the encoder, which refuses it; the
        // PathSeparator variant is therefore only reachable when a driver hands
        // over a name directly, as a rename does.
        assert!(matches!(
            resolve_nt_path(&fs, &[0xD83D], false).unwrap_err(),
            PathError::BadComponent(crate::nt::NameError::UnpairedSurrogate)
        ));
    }
}
