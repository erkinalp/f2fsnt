// SPDX-License-Identifier: GPL-2.0-only
//! The NT border: NT file names ⇄ F2FS on-disk names.
//!
//! NT paths are UTF-16; an F2FS name is an opaque byte string, conventionally
//! UTF-8, capped at [`F2FS_NAME_LEN`] **bytes**.  Every front end therefore
//! crosses this boundary, and it is where three distinct traps live:
//!
//! 1. **The limit is bytes, not characters.**  A 100-character CJK name is 300
//!    bytes and cannot be stored.  A driver that validates the UTF-16 length
//!    accepts names F2FS cannot hold, and the failure then surfaces as silently
//!    truncated or refused data rather than a clean error.  [`NameError::TooLongBytes`]
//!    carries both lengths so the diagnostic is unambiguous.
//! 2. **Unpaired surrogates are not encodable.**  NT permits them in a path; UTF-8
//!    does not.  Substituting U+FFFD would create a *different* file than the
//!    caller named, so encoding **fails** instead.
//! 3. **Win32-illegal characters are F2FS-legal.**  `\ : * ? " < > |` are
//!    rejected by Win32 path parsing but perfectly valid in a name on disk, so a
//!    Linux-created `colon:name.txt` must stay enumerable and openable.  Those
//!    characters are therefore *allowed* here — the FSD layer is correct and
//!    Win32 callers reach such names only through `\\?\` paths.  Only `/` is
//!    refused, because it is F2FS's own path separator and would make the name
//!    ambiguous.
//!
//! See `docs/nt-integration.md` for the surrounding policy (streams, ACLs, the
//! Mark-of-the-Web tag, and reparse points).

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};
use crate::layout::F2FS_NAME_LEN;

/// On-disk maximum for a name, in bytes.
pub const MAX_NAME_BYTES: usize = F2FS_NAME_LEN;

/// Whether a name is being encoded to look up or to create.
///
/// `.` and `..` exist as real directory entries and must be *reachable*, but are
/// not creatable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Resolving an existing name.
    Lookup,
    /// Creating a new name.
    Create,
}

/// Why a name could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameError {
    /// The name was empty.
    Empty,
    /// A UTF-16 surrogate pair was unterminated, so the name is not encodable.
    UnpairedSurrogate,
    /// The name contained `U+0000`, which cannot appear in an F2FS name.
    EmbeddedNul,
    /// The name contained `/`, F2FS's own path separator.
    PathSeparator,
    /// `.` or `..`, which are reserved and cannot be created.
    ReservedDot,
    /// The encoded name exceeds [`MAX_NAME_BYTES`].
    TooLongBytes {
        /// Encoded length in bytes.
        bytes: usize,
        /// Length in UTF-16 code units, for the diagnostic: these two differing
        /// is the whole point of reporting both.
        utf16_units: usize,
    },
}

impl NameError {
    /// A stable description, used for diagnostics and for mapping to an NT
    /// status by a driver.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty file name",
            Self::UnpairedSurrogate => "name contains an unpaired UTF-16 surrogate",
            Self::EmbeddedNul => "name contains a NUL",
            Self::PathSeparator => "name contains '/'",
            Self::ReservedDot => "'.' and '..' are reserved",
            Self::TooLongBytes { .. } => "name exceeds F2FS_NAME_LEN bytes",
        }
    }

    /// The name of the NT status a driver should return for this error.
    ///
    /// Kept here rather than in the driver so the mapping is stated once: an
    /// unrepresentable name is `STATUS_OBJECT_NAME_INVALID`, while a name that is
    /// simply too long is `STATUS_NAME_TOO_LONG` — callers retry differently.
    #[must_use]
    pub const fn nt_status_name(self) -> &'static str {
        match self {
            Self::TooLongBytes { .. } => "STATUS_NAME_TOO_LONG",
            _ => "STATUS_OBJECT_NAME_INVALID",
        }
    }
}

impl core::fmt::Display for NameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooLongBytes { bytes, utf16_units } => write!(
                f,
                "name is {bytes} bytes ({} UTF-16 units); the limit is {MAX_NAME_BYTES} bytes",
                utf16_units
            ),
            other => f.write_str(other.as_str()),
        }
    }
}

impl From<NameError> for Error {
    fn from(_: NameError) -> Self {
        // The core's error type has one "name" failure; the detail stays in
        // `NameError`, which front ends use directly when they need the status.
        Error::NameTooLong
    }
}

/// Encodes an NT name into its on-disk byte form.
///
/// # Errors
/// Returns the specific [`NameError`] rather than a generic failure, because a
/// driver maps them to different statuses.
pub fn encode_name(utf16: &[u16], purpose: Purpose) -> core::result::Result<Vec<u8>, NameError> {
    if utf16.is_empty() {
        return Err(NameError::Empty);
    }
    let mut out = Vec::with_capacity(utf16.len());
    let mut buf = [0u8; 4];
    for decoded in char::decode_utf16(utf16.iter().copied()) {
        let c = decoded.map_err(|_| NameError::UnpairedSurrogate)?;
        match c {
            '\0' => return Err(NameError::EmbeddedNul),
            '/' => return Err(NameError::PathSeparator),
            // `\ : * ? " < > |` and other control characters are deliberately
            // allowed: they are legal on disk and must round-trip.
            _ => {}
        }
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    if out.len() > MAX_NAME_BYTES {
        return Err(NameError::TooLongBytes {
            bytes: out.len(),
            utf16_units: utf16.len(),
        });
    }
    if purpose == Purpose::Create && (out == b"." || out == b"..") {
        return Err(NameError::ReservedDot);
    }
    Ok(out)
}

/// Decodes an on-disk name into UTF-16 for NT.
///
/// Invalid UTF-8 is replaced with U+FFFD rather than failing, so that a directory
/// containing a name Linux could store but Windows cannot represent still
/// enumerates — losing one entry would be worse than showing a replacement
/// character.  [`name_is_lossless`] reports which names those are, so tooling can
/// flag them.
#[must_use]
pub fn decode_name(bytes: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(bytes).encode_utf16().collect()
}

/// Whether an on-disk name decodes to UTF-16 without substitution.
#[must_use]
pub fn name_is_lossless(bytes: &[u8]) -> bool {
    core::str::from_utf8(bytes).is_ok()
}

/// Whether an on-disk name is one of the reserved dot entries.
#[must_use]
pub fn is_dot_entry(bytes: &[u8]) -> bool {
    matches!(bytes, b"." | b"..")
}

impl crate::fs::F2fs<'_> {
    /// Looks up an NT (UTF-16) name in a directory.
    ///
    /// # Errors
    /// [`Error::NameTooLong`] for a name F2FS cannot store, [`Error::NotADirectory`]
    /// if `dir` is not a directory, and the usual corruption/I/O errors.
    pub fn lookup_utf16(
        &self,
        dir: &crate::fs::Inode,
        name: &[u16],
        case_insensitive: bool,
    ) -> Result<Option<u32>> {
        let bytes = encode_name(name, Purpose::Lookup).map_err(Error::from)?;
        self.lookup(dir, &bytes, case_insensitive)
    }

    /// Enumerates a directory, returning names in NT form.
    ///
    /// `.` and `..` are included, because F2FS stores them and the NT object
    /// manager expects a directory listing to contain them; a front end that
    /// synthesises its own must skip these to avoid duplicates.
    ///
    /// # Errors
    /// As [`crate::fs::F2fs::readdir`].
    pub fn readdir_utf16(
        &self,
        dir: &crate::fs::Inode,
        mut f: impl FnMut(&[u16], crate::fs::DirEntry) -> Result<()>,
    ) -> Result<()> {
        let mut pending = Vec::new();
        self.readdir(dir, |e| {
            pending.push(e);
            Ok(())
        })?;
        for e in pending {
            f(&decode_name(&e.name), e)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(s: &str, p: Purpose) -> core::result::Result<Vec<u8>, NameError> {
        encode_name(&s.encode_utf16().collect::<Vec<_>>(), p)
    }

    #[test]
    fn ascii_names_round_trip() {
        for s in ["hello.txt", "a", "file0000", "a.b.c"] {
            let b = enc(s, Purpose::Lookup).unwrap();
            assert_eq!(b, s.as_bytes());
            assert_eq!(decode_name(&b), s.encode_utf16().collect::<Vec<_>>());
        }
    }

    #[test]
    fn non_ascii_names_round_trip() {
        // The fixture contains exactly this name.
        let s = "dosya-ığüşöç.txt";
        let b = enc(s, Purpose::Lookup).unwrap();
        assert_eq!(b, s.as_bytes());
        assert_eq!(decode_name(&b), s.encode_utf16().collect::<Vec<_>>());
        assert!(name_is_lossless(&b));
        // And a name outside the BMP, i.e. a genuine surrogate pair.
        let s = "emoji-😀.txt";
        let b = enc(s, Purpose::Lookup).unwrap();
        assert_eq!(decode_name(&b), s.encode_utf16().collect::<Vec<_>>());
        // 4 UTF-8 bytes from 2 UTF-16 units: the ratio trap.
        assert_eq!(encode_name(&[0xD83D, 0xDE00], Purpose::Lookup).unwrap().len(), 4);
    }

    /// The limit is bytes.  This is the trap that a UTF-16 length check misses.
    #[test]
    fn the_length_limit_is_measured_in_bytes_not_utf16_units() {
        // 255 UTF-16 units of 'a' -> 255 bytes: exactly at the limit.
        let at = "a".repeat(MAX_NAME_BYTES);
        let b = encode_name(&at.encode_utf16().collect::<Vec<_>>(), Purpose::Lookup).unwrap();
        assert_eq!(b.len(), MAX_NAME_BYTES);
        assert_eq!(b.len(), at.len(), "ASCII: units and bytes coincide");

        // ONE UTF-16 unit past the limit.
        let over = "a".repeat(MAX_NAME_BYTES + 1);
        assert!(matches!(
            encode_name(&over.encode_utf16().collect::<Vec<_>>(), Purpose::Lookup),
            Err(NameError::TooLongBytes { .. })
        ));

        // 100 CJK characters is only 100 UTF-16 units but 300 bytes: refused,
        // and the error must report both numbers.
        let cjk = "漢".repeat(100);
        let units: Vec<u16> = cjk.encode_utf16().collect();
        assert_eq!(units.len(), 100);
        match encode_name(&units, Purpose::Lookup) {
            Err(NameError::TooLongBytes { bytes, utf16_units }) => {
                assert_eq!(bytes, 300);
                assert_eq!(utf16_units, 100);
            }
            other => panic!("expected TooLongBytes, got {other:?}"),
        }
        // 85 CJK characters is 255 bytes and fits.
        let fits = "漢".repeat(85);
        assert_eq!(encode_name(&fits.encode_utf16().collect::<Vec<_>>(), Purpose::Lookup).unwrap().len(), 255);
        // 86 characters is 258 bytes and does not.
        let no = "漢".repeat(86);
        assert!(matches!(
            encode_name(&no.encode_utf16().collect::<Vec<_>>(), Purpose::Lookup),
            Err(NameError::TooLongBytes { .. })
        ));
    }

    #[test]
    fn an_unpaired_surrogate_is_refused_rather_than_substituted() {
        // A lone high surrogate, then a lone low surrogate: neither is encodable.
        assert_eq!(
            encode_name(&[0xD83D], Purpose::Lookup),
            Err(NameError::UnpairedSurrogate)
        );
        assert_eq!(
            encode_name(&[0xDE00], Purpose::Lookup),
            Err(NameError::UnpairedSurrogate)
        );
        // A properly paired surrogate is fine.
        assert!(encode_name(&[0xD83D, 0xDE00], Purpose::Lookup).is_ok());
        // A surrogate encoded as UTF-8 (CESU-8) is not valid UTF-8, so decoding
        // replaces it rather than producing a surrogate.  Note it replaces per
        // invalid byte, not per invalid sequence: three bad bytes give three
        // U+FFFD.  The count matters only for display width.
        assert_eq!(
            decode_name(&[0xED, 0xA0, 0xBD]),
            alloc::vec![0xFFFD, 0xFFFD, 0xFFFD]
        );
        // A four-byte sequence that is invalid for a different reason (here an
        // out-of-range scalar) is likewise replaced, not dropped.
        assert_eq!(decode_name(&[0xF5, 0x80, 0x80, 0x80]).len(), 4);
    }

    /// Win32 rejects these characters; F2FS and the FSD must not, or a
    /// Linux-created name becomes unreachable.
    #[test]
    fn win32_illegal_characters_are_allowed() {
        for s in ["colon:name.txt", r"back\slash", "star*", "question?", "quote\"", "angle<>", "pipe|"] {
            let units: Vec<u16> = s.encode_utf16().collect();
            let b = encode_name(&units, Purpose::Lookup).unwrap();
            assert_eq!(b, s.as_bytes(), "{s} must round-trip");
        }
        // The fixture contains exactly this one.
        assert_eq!(enc("colon:name.txt", Purpose::Lookup).unwrap(), b"colon:name.txt");
    }

    #[test]
    fn structural_separators_and_dots_are_handled() {
        assert_eq!(enc("", Purpose::Lookup), Err(NameError::Empty));
        assert_eq!(enc("", Purpose::Create), Err(NameError::Empty));
        assert_eq!(enc("a/b", Purpose::Lookup), Err(NameError::PathSeparator));
        assert_eq!(enc("a\0b", Purpose::Lookup), Err(NameError::EmbeddedNul));
        // `.` and `..` are reachable but not creatable.
        assert!(enc(".", Purpose::Lookup).is_ok());
        assert!(enc("..", Purpose::Lookup).is_ok());
        assert_eq!(enc(".", Purpose::Create), Err(NameError::ReservedDot));
        assert_eq!(enc("..", Purpose::Create), Err(NameError::ReservedDot));
        assert!(is_dot_entry(b".") && is_dot_entry(b"..") && !is_dot_entry(b"..."));
    }

    #[test]
    fn length_failures_map_to_name_too_long_and_others_to_name_invalid() {
        let too_long = NameError::TooLongBytes { bytes: 300, utf16_units: 100 };
        assert_eq!(too_long.nt_status_name(), "STATUS_NAME_TOO_LONG");
        assert_eq!(NameError::UnpairedSurrogate.nt_status_name(), "STATUS_OBJECT_NAME_INVALID");
        assert_eq!(NameError::EmbeddedNul.nt_status_name(), "STATUS_OBJECT_NAME_INVALID");
        // The message must name both numbers, since that is the diagnosis.
        let msg = alloc::format!("{too_long}");
        assert!(msg.contains("300"), "{msg}");
        assert!(msg.contains("100"), "{msg}");
    }

    #[test]
    fn lossy_decoding_is_reported_rather_than_hidden() {
        // Valid UTF-8 decodes cleanly.
        assert!(name_is_lossless("dosya-ığüşöç.txt".as_bytes()));
        // A lone invalid byte does not, and decodes to a replacement character so
        // the entry is still visible.
        let bad = b"latin1-\xE9.txt";
        assert!(!name_is_lossless(bad));
        let u = decode_name(bad);
        assert!(u.contains(&0xFFFD), "an unrepresentable byte becomes U+FFFD");
        // But an entry with such a name is not silently dropped.
        assert!(!u.is_empty());
    }
}
