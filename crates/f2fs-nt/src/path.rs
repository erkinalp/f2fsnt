// SPDX-License-Identifier: GPL-2.0-only
//! NT's names, and the paths they denote.
//!
//! A create request carries a `FILE_OBJECT` whose `FileName` is a counted UTF-16 buffer, relative
//! to `RelatedFileObject` or to the volume root, using `\` as its separator.  `f2fs-core` looks up
//! `/`-rooted byte paths.  The conversion between the two is small and every part of it is a place
//! where being casual is a defect:
//!
//! * a `\` that is not translated is a name that does not resolve, and a `/` that reaches a name
//!   is one NT forbids -- `/` is not a separator there, it is an illegal character in a component;
//! * a `..` component means "the parent of the directory this handle is open on", and resolving it
//!   against the volume root instead is how a filesystem hands a caller a file it did not open.
//!   This driver refuses it, with a status, until the related-file walk exists;
//! * an **empty** name is not an error: it is how a caller opens the volume itself, and it maps to
//!   the root.
//!
//! The UTF-16 conversion is lossy in the same sense [`crate::dirquery::name_utf16`] is, and for the
//! same reason: F2FS stores names as bytes, a volume can hold a name that is not valid UTF-8, and a
//! driver that refuses to open a file it can list is worse than one that opens it with a
//! substitution.

use alloc::string::String;
use alloc::vec::Vec;

use crate::status;

/// The F2FS path a `FILE_OBJECT` name denotes.
///
/// # Errors
/// [`status::STATUS_OBJECT_NAME_INVALID`] for a name containing `/` or NUL, which NT does not allow
/// in a component, and [`status::STATUS_NOT_IMPLEMENTED`] for a name with a `..` component, which
/// needs the handle's related file to resolve and is refused rather than resolved against the wrong
/// directory.
pub fn to_f2fs_path(units: &[u16]) -> core::result::Result<Vec<u8>, i32> {
    if units.is_empty() {
        // The volume itself: NT opens it with an empty name, and its root is `/`.
        return Ok(alloc::vec![b'/']);
    }
    let name = String::from_utf16_lossy(units);
    // Checked *before* the separator is translated, because afterwards a `/` in the name is
    // indistinguishable from one this function put there.
    if name.contains('/') || name.contains('\u{0}') {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    if has_parent_component(units) {
        // `..` means the parent of the directory the *handle* is open on.  Resolving it against
        // the volume root instead would hand the caller a different file than it asked for.
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    // An absolute name and a relative one reach the same place, because a create with no related
    // file is relative to the volume root.  Empty components -- from a leading `\`, a trailing
    // one, or a run -- are not components at all.
    let mut out = Vec::with_capacity(name.len() + 1);
    out.push(b'/');
    let mut first = true;
    for component in name.split('\\').filter(|component| !component.is_empty()) {
        if !first {
            out.push(b'/');
        }
        out.extend_from_slice(component.as_bytes());
        first = false;
    }
    Ok(out)
}

/// Whether a name carries a `..` component anywhere.
#[must_use]
pub fn has_parent_component(units: &[u16]) -> bool {
    let name = String::from_utf16_lossy(units);
    name.split(['\\', '/']).any(|component| component == "..")
}

/// Whether a component uses NT's **stream separator**.
///
/// `:` is reserved in NT for `name:stream`, and this volume deliberately does not advertise
/// `FILE_NAMED_STREAMS` (F2FS has no alternate data streams, and xattrs are not a substitute).
/// The policy is not "reject the name", though -- the Linux round trip forbids that:
///
/// * **reading** is literal.  A dentry Linux created as `foo:bar` is a name like any other, and
///   refusing it would make a file the driver lists unopenable.  Lookup already treats it as bytes;
///   nothing here is consulted on that path.
/// * **creating** a new name with a colon is refused with `STATUS_OBJECT_NAME_INVALID`, because
///   the dentry would be a name every other NT component reads as a stream request.  The reference
///   is fastfat (`FsRtlIsFatDbcsLegal` and `FsRtlIsAnsiCharacterLegalHpfs` both exclude `:`).
///
/// This predicate answers the second question only, and callers apply it to names they are about
/// to mint (`Step::Create`, a rename target, a link target).
#[must_use]
pub fn contains_stream_separator(component: &[u8]) -> bool {
    component.contains(&b':')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// The separator is translated, an absolute and a relative name reach the same place, and a
    /// run of separators is one.
    #[test]
    fn separators_and_roots_are_translated() {
        assert_eq!(to_f2fs_path(&utf16("\\foo\\bar")).unwrap(), b"/foo/bar".to_vec());
        assert_eq!(to_f2fs_path(&utf16("foo\\bar")).unwrap(), b"/foo/bar".to_vec(), "relative to the root");
        assert_eq!(to_f2fs_path(&utf16("\\\\foo")).unwrap(), b"/foo".to_vec(), "a run is one");
        assert_eq!(to_f2fs_path(&utf16("\\foo\\")).unwrap(), b"/foo".to_vec(), "a trailing one is nothing");
        assert_eq!(to_f2fs_path(&utf16("\\")).unwrap(), b"/".to_vec(), "the root");
        // An empty name is the volume, which is the root rather than an error.
        assert_eq!(to_f2fs_path(&[]).unwrap(), b"/".to_vec());
    }

    /// `/` and NUL are illegal in an NT component, and a name of exactly `.` is the directory
    /// itself -- which this driver does not resolve, so it is refused with the `..` case.
    #[test]
    fn illegal_components_are_refused() {
        assert_eq!(to_f2fs_path(&utf16("a/b")), Err(status::STATUS_OBJECT_NAME_INVALID));
        assert_eq!(to_f2fs_path(&[b'a' as u16, 0, b'b' as u16]), Err(status::STATUS_OBJECT_NAME_INVALID));
    }

    /// A `..` component is refused rather than resolved against the root: the caller opened a
    /// directory and `..` means *its* parent, which is not something this driver can find out yet.
    #[test]
    fn a_parent_component_is_refused_not_guessed() {
        for name in ["..", "..\\foo", "foo\\..", "a\\..\\b"] {
            assert_eq!(
                to_f2fs_path(&utf16(name)),
                Err(status::STATUS_NOT_IMPLEMENTED),
                "name {name}"
            );
            assert!(has_parent_component(&utf16(name)), "and it is recognised as having one");
        }
        for name in [".", ".\\foo", "foo\\.", "a.b"] {
            assert!(to_f2fs_path(&utf16(name)).is_ok(), "name {name} is not a parent");
            assert!(!has_parent_component(&utf16(name)));
        }
    }

    /// A name that is not valid UTF-8 is replaced rather than refused, as in the directory
    /// records -- and it still produces a path.
    #[test]
    fn a_name_that_is_not_utf8_is_replaced() {
        let units = [b'a' as u16, 0xD800, b'b' as u16];
        let path = to_f2fs_path(&units).expect("a path");
        assert!(path.starts_with(b"/a"));
        assert!(path.ends_with(b"b"));
        assert!(path.len() > 4, "the replacement character took three bytes");
    }

    /// `:` is stream syntax, not a name character, on a volume without `FILE_NAMED_STREAMS`.
    #[test]
    fn a_colon_is_stream_syntax_not_a_name_character() {
        assert!(contains_stream_separator(b"foo:bar"));
        assert!(contains_stream_separator(b"foo:"));
        assert!(contains_stream_separator(b":bar"));
        assert!(!contains_stream_separator(b"foo"));
        assert!(!contains_stream_separator(b"a.b"));
        assert!(!contains_stream_separator(b""), "an empty component carries nothing");
    }
}
