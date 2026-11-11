//! Runtime 8.3 ("short") names.
//!
//! F2FS has no on-disk short names, so none are stored and none are written.  The names are
//! **derived** from the long names of one directory, deterministically, whenever a caller asks for
//! them.  That is the same rule NTFS applies when it first creates a name, without the persistence:
//! the same directory contents produce the same short names on every enumeration, because the
//! assignment runs in inode order and every candidate is a pure function of the long name.
//!
//! The rules, from the FAT/NTFS 8.3 algorithm:
//!
//! * ASCII uppercase; characters that cannot appear in an 8.3 name become `_`;
//! * the last dot separates the extension, base at most eight characters, extension at most three;
//! * a name that does not fit is truncated to six characters plus `~1`, and later collisions
//!   increment the ordinal (`~2`, `~3`, ...), truncating the base further to keep the total at
//!   eight;
//! * a candidate never repeats another candidate in the same directory, case-insensitively.
//!
//! The derived name is only a *view*: opening a file by `NAME~1.EXT` resolves by generating the
//! directory's names and comparing, and the volume is never modified.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Characters FAT/NTFS cannot put in an 8.3 name.
const ILLEGAL: &[u8] = b"\"*/:<>?\\|+,;=[]";

/// The fixed `ShortName` field of `FILE_BOTH_DIR_INFORMATION`: twelve UTF-16 units.
pub const SHORT_NAME_UNITS: usize = 12;

/// One 8.3 candidate for `name` with collision ordinal `ordinal` (0 = untruncated).
///
/// Returns the name as UTF-16 units, at most [`SHORT_NAME_UNITS`] long.
#[must_use]
pub fn candidate(name: &str, ordinal: u32) -> Option<Vec<u16>> {
    // One character is one byte in the 8.3 name: a non-ASCII character becomes a single `_`,
    // not one per UTF-8 byte (`café` must mangle to `CAF_`, not `CAF__`).
    let mut cleaned: Vec<u8> = Vec::with_capacity(name.len());
    for ch in name.chars() {
        let mut c = if ch.is_ascii() { ch.to_ascii_uppercase() as u8 } else { b'_' };
        if !(0x20..0x7F).contains(&c) || ILLEGAL.contains(&c) {
            c = b'_';
        }
        cleaned.push(c);
    }
    // Trailing dots and spaces are not part of a name.
    let mut end = cleaned.len();
    while end > 0 && (cleaned[end - 1] == b'.' || cleaned[end - 1] == b' ') {
        end -= 1;
    }
    let cleaned = &cleaned[..end];
    if cleaned.is_empty() {
        return None;
    }
    let (raw_base, raw_ext) = match cleaned.iter().rposition(|&c| c == b'.') {
        Some(dot) => (&cleaned[..dot], &cleaned[dot + 1..]),
        None => (cleaned, &[][..]),
    };
    let mut base: Vec<u8> = raw_base.iter().map(|&c| if c == b'.' { b'_' } else { c }).collect();
    if base.is_empty() {
        base.push(b'_');
    }
    let suffix: Vec<u8> = if ordinal == 0 {
        Vec::new()
    } else {
        format!("~{ordinal}").into_bytes()
    };
    let room = 8usize.saturating_sub(suffix.len()).max(1);
    let mut out: Vec<u8> = base[..base.len().min(room)].to_vec();
    out.extend_from_slice(&suffix);
    if !raw_ext.is_empty() {
        out.push(b'.');
        out.extend_from_slice(&raw_ext[..raw_ext.len().min(3)]);
    }
    if out.len() > SHORT_NAME_UNITS {
        return None;
    }
    Some(out.into_iter().map(u16::from).collect())
}

/// Whether `name` is already a plain 8.3 name, so ordinal 0 is its own short name.
#[must_use]
pub fn is_plain_83(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 12 {
        return false;
    }
    let mut base = 0usize;
    let mut ext = 0usize;
    let mut seen_dot = false;
    for ch in name.chars() {
        if !ch.is_ascii() {
            return false;
        }
        let c = ch.to_ascii_uppercase() as u8;
        if c < 0x20 || ILLEGAL.contains(&c) {
            return false;
        }
        if c == b'.' {
            if seen_dot || base == 0 {
                return false;
            }
            seen_dot = true;
        } else if seen_dot {
            ext += 1;
        } else {
            base += 1;
        }
    }
    (1..=8).contains(&base) && ext <= 3
}

/// Assigns a short name to every entry, in inode order.
///
/// `entries` is `(name, inode)` in the directory's own order; the returned vector is parallel to
/// it.  `None` is returned only for a name with no representable bytes.
#[must_use]
pub fn assign(entries: &[(&[u8], u32)]) -> Vec<Option<[u16; SHORT_NAME_UNITS]>> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&index| entries[index].1);
    let mut used: BTreeSet<Vec<u16>> = BTreeSet::new();
    let mut assigned: Vec<Option<[u16; SHORT_NAME_UNITS]>> = Vec::with_capacity(entries.len());
    assigned.resize(entries.len(), None);
    for index in order {
        let name = String::from_utf8_lossy(entries[index].0);
        let mut ordinal = if is_plain_83(&name) { 0 } else { 1 };
        while let Some(found) = candidate(&name, ordinal) {
            if used.contains(&found) {
                ordinal += 1;
                continue;
            }
            used.insert(found.clone());
            let mut fixed = [0u16; SHORT_NAME_UNITS];
            fixed[..found.len()].copy_from_slice(&found);
            assigned[index] = Some(fixed);
            break;
        }
    }
    assigned
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(units: Vec<u16>) -> [u16; 12] {
        let mut fixed = [0u16; 12];
        fixed[..units.len()].copy_from_slice(&units);
        fixed
    }

    fn text(found: &Option<[u16; 12]>) -> String {
        let units = found.expect("assigned");
        let length = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        String::from_utf16(&units[..length]).expect("ascii")
    }

    #[test]
    fn a_plain_eight_three_name_keeps_itself() {
        assert_eq!(text(&Some(pad(candidate("README.TXT", 0).unwrap()))), "README.TXT");
        assert!(is_plain_83("README.TXT"));
        assert!(!is_plain_83("longfilename.txt"));
    }

    #[test]
    fn a_long_name_gets_a_tilde_ordinal() {
        let c = candidate("longfilename.txt", 1).unwrap();
        let s: String = c.iter().map(|&u| char::from(u as u8)).collect();
        assert_eq!(s, "LONGFI~1.TXT");
    }

    #[test]
    fn the_base_is_truncated_to_make_room_for_the_ordinal() {
        let c = candidate("abcdefghijkl.txt", 12).unwrap();
        let s: String = c.iter().map(|&u| char::from(u as u8)).collect();
        // 8 - len("~12") = 5 characters of base, then the ordinal, then the extension.
        assert_eq!(s, "ABCDE~12.TXT");
        assert!(s.len() <= 12);
    }

    #[test]
    fn illegal_characters_and_unicode_become_underscores() {
        let s = |n: &str| {
            candidate(n, 1)
                .unwrap()
                .iter()
                .map(|&u| char::from(u as u8))
                .collect::<String>()
        };
        assert_eq!(s("a:b?c.txt"), "A_B_C~1.TXT");
        assert_eq!(s("caf\u{e9}.txt"), "CAF_~1.TXT");
    }

    #[test]
    fn collisions_increment_and_are_deterministic_across_input_order() {
        let a: &[u8] = b"longfilename.txt";
        let b: &[u8] = b"longfilename2.txt";
        let c: &[u8] = b"longfilename3.txt";
        let first = assign(&[(a, 10), (b, 11), (c, 12)]);
        let reordered = assign(&[(c, 12), (a, 10), (b, 11)]);
        assert_eq!(text(&first[0]), "LONGFI~1.TXT");
        assert_eq!(text(&first[1]), "LONGFI~2.TXT");
        assert_eq!(text(&first[2]), "LONGFI~3.TXT");
        // The same inode gets the same name whatever order the listing arrived in.
        assert_eq!(text(&first[0]), text(&reordered[1]));
        assert_eq!(text(&first[1]), text(&reordered[2]));
        assert_eq!(text(&first[2]), text(&reordered[0]));
    }

    #[test]
    fn an_empty_or_dot_only_name_gets_no_candidate() {
        assert!(candidate("", 0).is_none());
        assert!(candidate("...", 0).is_none());
    }
}
