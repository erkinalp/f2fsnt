// SPDX-License-Identifier: GPL-2.0-only
//! Errors and corruption reporting.
//!
//! [`FsError`] mirrors the kernel's `enum f2fs_error` so that a failure can be
//! attributed to the same corruption class the reference implementation (and
//! `fsck.f2fs`) would report, which keeps diagnostics comparable.

use core::fmt;

/// Corruption classes, mirroring `enum f2fs_error` in `include/linux/f2fs_fs.h`.
///
/// The numeric values are *not* on-disk; they are only a shared vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FsError {
    /// A cluster of compressed blocks was inconsistent.
    CorruptedCluster,
    /// Decompression failed.
    FailDecompression,
    /// A block address pointed outside the main area.
    InvalidBlkaddr,
    /// A directory entry was malformed.
    CorruptedDirent,
    /// An inode was malformed.
    CorruptedInode,
    /// A segment summary disagreed with its node.
    InconsistentSummary,
    /// A node footer was inconsistent with the node it belongs to.
    InconsistentFooter,
    /// A summary block held an impossible type byte.
    InconsistentSumType,
    /// The checkpoint NAT/SIT journals were malformed.
    CorruptedJournal,
    /// `valid_node_count` disagreed with the NAT.
    InconsistentNodeCount,
    /// `valid_block_count` disagreed with the SIT.
    InconsistentBlockCount,
    /// A current-segment number was outside the main area.
    InvalidCurseg,
    /// The SIT was internally inconsistent.
    InconsistentSit,
    /// A verity xattr was malformed.
    CorruptedVerityXattr,
    /// An xattr was malformed.
    CorruptedXattr,
    /// A node reference pointed at the wrong node.
    InvalidNodeReference,
    /// The NAT was internally inconsistent.
    InconsistentNat,
    /// The orphan list was malformed.
    InconsistentOrphan,
}

impl FsError {
    /// The `ERROR_*` name used by the kernel and `fsck.f2fs`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CorruptedCluster => "ERROR_CORRUPTED_CLUSTER",
            Self::FailDecompression => "ERROR_FAIL_DECOMPRESSION",
            Self::InvalidBlkaddr => "ERROR_INVALID_BLKADDR",
            Self::CorruptedDirent => "ERROR_CORRUPTED_DIRENT",
            Self::CorruptedInode => "ERROR_CORRUPTED_INODE",
            Self::InconsistentSummary => "ERROR_INCONSISTENT_SUMMARY",
            Self::InconsistentFooter => "ERROR_INCONSISTENT_FOOTER",
            Self::InconsistentSumType => "ERROR_INCONSISTENT_SUM_TYPE",
            Self::CorruptedJournal => "ERROR_CORRUPTED_JOURNAL",
            Self::InconsistentNodeCount => "ERROR_INCONSISTENT_NODE_COUNT",
            Self::InconsistentBlockCount => "ERROR_INCONSISTENT_BLOCK_COUNT",
            Self::InvalidCurseg => "ERROR_INVALID_CURSEG",
            Self::InconsistentSit => "ERROR_INCONSISTENT_SIT",
            Self::CorruptedVerityXattr => "ERROR_CORRUPTED_VERITY_XATTR",
            Self::CorruptedXattr => "ERROR_CORRUPTED_XATTR",
            Self::InvalidNodeReference => "ERROR_INVALID_NODE_REFERENCE",
            Self::InconsistentNat => "ERROR_INCONSISTENT_NAT",
            Self::InconsistentOrphan => "ERROR_INCONSISTENT_ORPHAN",
        }
    }
}

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Transport-level failure classification, host independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IoErrorKind {
    /// Anything the backend could not usefully classify.
    Other,
    /// The request referenced a block or byte past the end of the device.
    OutOfRange,
    /// The backend refused the operation (not permitted / read-only media).
    PermissionDenied,
    /// The medium reported an error (bad sector, checksum, timeout).
    MediaError,
    /// The stream ended before the requested range was delivered.
    UnexpectedEof,
}

/// A host-independent I/O failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoError {
    /// Coarse classification.
    pub kind: IoErrorKind,
    /// Backend-specific code, e.g. an NTSTATUS or `errno`.  Diagnostic only.
    pub code: i64,
}

impl IoError {
    /// Builds an error with the given classification and backend code.
    #[must_use]
    pub const fn new(kind: IoErrorKind, code: i64) -> Self {
        Self { kind, code }
    }

    /// An [`IoErrorKind::Other`] error carrying `code`.
    #[must_use]
    pub const fn other(code: i64) -> Self {
        Self::new(IoErrorKind::Other, code)
    }
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "block device I/O failed ({:?}, code {})", self.kind, self.code)
    }
}

/// Everything that can go wrong while interpreting an F2FS volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Neither superblock copy had the F2FS magic.
    NoValidSuperblock,
    /// A superblock copy was structurally rejected.
    BadSuperblock {
        /// Short human-readable reason.
        reason: &'static str,
    },
    /// The volume uses a feature this implementation does not implement.
    UnsupportedFeature {
        /// The offending feature bits.
        feature: u32,
    },
    /// The block size is not one this implementation handles.
    UnsupportedBlockSize {
        /// `log_blocksize` read from the superblock.
        log_blocksize: u32,
    },
    /// The volume is inconsistent in a way that a **loss-free** repair can fix by rewriting derived
    /// state (the checkpoint's counters) to match the observed areas.
    ///
    /// Distinct from [`Error::Corrupt`]: a caller on a boot path may answer this by repairing and
    /// mounting read-write, whereas corruption means "mount read-only and run a tool".
    NeedsRepair {
        /// Short human-readable reason.
        what: &'static str,
    },
    /// No checkpoint pack passed validation.
    NoValidCheckpoint,
    /// A checkpoint pack was structurally rejected.
    BadCheckpoint {
        /// Short human-readable reason.
        reason: &'static str,
    },
    /// A stored CRC did not match the recomputed one.
    ChecksumMismatch {
        /// What was being checksummed, e.g. `"checkpoint"`.
        what: &'static str,
    },
    /// The image is corrupt in the named way.
    Corrupt(FsError),
    /// A referenced inode or node does not exist.
    NotFound,
    /// A path component was not a directory.
    NotADirectory,
    /// A directory operation was attempted on a non-directory.
    IsADirectory,
    /// A name was longer than [`F2FS_NAME_LEN`](crate::layout::F2FS_NAME_LEN).
    NameTooLong,
    /// A directory still holds entries, so removing it would orphan them.
    ///
    /// `rmdir` is the operation that gives a directory's blocks back, and the only way it can do that
    /// safely is when nothing is left in it.  NT reports this as `STATUS_DIRECTORY_NOT_EMPTY`, and a
    /// caller that gets it is expected to empty the directory first rather than to retry.
    NotEmpty,
    /// A byte range or block index was out of range for the volume.
    OutOfRange,
    /// A structurally valid but unsupported construct was encountered.
    Unsupported {
        /// Short human-readable description.
        what: &'static str,
    },
    /// The operation cannot be performed on a read-only handle.
    ReadOnly,
    /// The volume has no free space.
    NoSpace,
    /// The underlying block device failed.
    Io(IoError),
}

impl Error {
    /// Convenience constructor for [`Error::Corrupt`].
    #[must_use]
    pub const fn corrupt(kind: FsError) -> Self {
        Self::Corrupt(kind)
    }

    /// Convenience constructor for [`Error::BadSuperblock`].
    #[must_use]
    pub const fn bad_superblock(reason: &'static str) -> Self {
        Self::BadSuperblock { reason }
    }

    /// Convenience constructor for [`Error::BadCheckpoint`].
    #[must_use]
    pub const fn bad_checkpoint(reason: &'static str) -> Self {
        Self::BadCheckpoint { reason }
    }

    /// Convenience constructor for [`Error::NeedsRepair`].
    #[must_use]
    pub const fn needs_repair(what: &'static str) -> Self {
        Self::NeedsRepair { what }
    }

    /// Convenience constructor for [`Error::Unsupported`].
    #[must_use]
    pub const fn unsupported(what: &'static str) -> Self {
        Self::Unsupported { what }
    }
}

impl From<IoError> for Error {
    fn from(e: IoError) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoValidSuperblock => f.write_str("no superblock copy carries the F2FS magic"),
            Self::NeedsRepair { what } => write!(f, "loss-free repair available: {what}"),
            Self::BadSuperblock { reason } => write!(f, "bad superblock: {reason}"),
            Self::UnsupportedFeature { feature } => {
                write!(f, "unsupported on-disk feature bits {feature:#010x}")
            }
            Self::UnsupportedBlockSize { log_blocksize } => {
                write!(f, "unsupported log_blocksize {log_blocksize}")
            }
            Self::NoValidCheckpoint => f.write_str("no checkpoint pack passed validation"),
            Self::BadCheckpoint { reason } => write!(f, "bad checkpoint: {reason}"),
            Self::ChecksumMismatch { what } => write!(f, "{what} checksum mismatch"),
            Self::Corrupt(k) => write!(f, "corrupt filesystem: {k}"),
            Self::NotFound => f.write_str("not found"),
            Self::NotADirectory => f.write_str("not a directory"),
            Self::IsADirectory => f.write_str("is a directory"),
            Self::NameTooLong => f.write_str("name too long"),
            Self::NotEmpty => f.write_str("directory is not empty"),
            Self::OutOfRange => f.write_str("offset out of range"),
            Self::Unsupported { what } => write!(f, "unsupported: {what}"),
            Self::ReadOnly => f.write_str("filesystem is mounted read-only"),
            Self::NoSpace => f.write_str("no space left on device"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

/// `Result` specialised to [`Error`].
pub type Result<T> = core::result::Result<T, Error>;
