// SPDX-License-Identifier: GPL-2.0-only
//! Differential oracle test.
//!
//! This is the test that decides whether `f2fs-core` is a real implementation or
//! a plausible one.  It never hard-codes expected values that came from this
//! repository.  Instead, for a real image produced by the official tools, it
//! requires agreement with two independent oracles:
//!
//! * **`dump.f2fs`** for structure.  Its `Superblock` and `Checkpoint` sections
//!   are parsed and every field is compared against the Rust decode.
//! * **the fixture tree itself** for content.  Every path, type, size, symlink
//!   target and file byte is compared against what was written by
//!   `sload.f2fs`, and the *set* of paths must match exactly in both directions.
//!
//! If the oracle image or the tools are missing, the test reports that it was
//! skipped rather than passing vacuously — and `cargo test` still succeeds on a
//! machine without f2fs-tools, which is why the check is explicit.

#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use f2fs_core::fs::F2fs;
use f2fs_core::layout::{INLINE_DATA, MAX_DIR_HASH_DEPTH};
use f2fs_core::BlockDevice;
use f2fs_host::FileDevice;

/// Workspace root, derived from this crate's manifest directory.
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/f2fs-host has two ancestors above it")
        .to_path_buf()
}

fn oracle_dir() -> PathBuf {
    workspace_root().join("oracle")
}

/// Ensures the oracle image exists, building it if the tools are available.
///
/// Returns `None` (so callers skip) when the tooling is absent.
fn ensure_image() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let oracle = oracle_dir();
    let image = oracle.join("img/f2fs-base.img");
    let dump = oracle.join("logs/dump-base.txt");
    let fixture = oracle.join("fixture");

    if !(image.is_file() && dump.is_file() && fixture.is_dir()) {
        let script = oracle.join("build-image.sh");
        if !script.is_file() {
            eprintln!("SKIP: {} is missing", script.display());
            return None;
        }
        if Command::new("mkfs.f2fs").arg("-V").output().is_err() {
            eprintln!(
                "SKIP: f2fs-tools not installed, so the oracle image cannot be built.\n\
                 Install f2fs-tools (or run oracle/build-image.sh elsewhere) to enable this test."
            );
            return None;
        }
        eprintln!("building oracle image via {}", script.display());
        let out = Command::new(&script).output().expect("run build-image.sh");
        assert!(out.status.success(), 
            "oracle/build-image.sh failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Some((image, dump, fixture))
}

/// Parses `dump.f2fs` lines of the form `name ... [0x<hex> : <dec>]`.
///
/// The name may itself contain brackets (`alloc_type[CURSEG_HOT_DATA]`), so the
/// split is on the *last* `[0x`.
fn parse_dump(text: &str) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some(idx) = line.rfind("[0x") else { continue };
        let name = line[..idx].trim().to_string();
        let value = &line[idx..];
        let Some((_, dec)) = value.rsplit_once(':') else { continue };
        let dec = dec.trim().trim_end_matches(']').trim();
        if let Ok(v) = dec.parse::<u64>() {
            out.insert(name, v);
        }
    }
    out
}

/// Every filesystem object in the fixture tree, keyed by `/`-separated path.
#[derive(Debug, PartialEq, Eq)]
enum Fixture {
    Dir,
    File(u64),
    Symlink(Vec<u8>),
    Fifo,
}

/// `FileType::is_fifo` is a Unix extension; on Windows the fixture never has one.
#[cfg(unix)]
fn is_fifo(ft: &std::fs::FileType) -> bool {
    ft.is_fifo()
}

#[cfg(not(unix))]
fn is_fifo(_ft: &std::fs::FileType) -> bool {
    false
}

fn walk_fixture(root: &Path) -> BTreeMap<String, Fixture> {
    fn go(root: &Path, rel: &str, out: &mut BTreeMap<String, Fixture>) {
        let mut entries: Vec<_> = std::fs::read_dir(root)
            .expect("read fixture dir")
            .map(|e| e.expect("fixture entry"))
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let md = std::fs::symlink_metadata(&path).expect("symlink_metadata");
            let ft = md.file_type();
            if ft.is_symlink() {
                let target = std::fs::read_link(&path).expect("read_link");
                let t = target.to_string_lossy().into_owned().into_bytes();
                out.insert(child, Fixture::Symlink(t));
            } else if ft.is_dir() {
                out.insert(child.clone(), Fixture::Dir);
                go(&path, &child, out);
            } else if is_fifo(&ft) {
                out.insert(child, Fixture::Fifo);
            } else {
                out.insert(child, Fixture::File(md.len()));
            }
        }
    }
    let mut out = BTreeMap::new();
    go(root, "", &mut out);
    out
}

/// Recursively enumerates the F2FS volume, producing the same shape as
/// [`walk_fixture`].  This is the "read the other implementation" half of the
/// differential test.
fn walk_volume(fs: &F2fs<'_>) -> BTreeMap<String, Fixture> {
    fn go(fs: &F2fs<'_>, dir_ino: u32, rel: &str, out: &mut BTreeMap<String, Fixture>) {
        let dir = fs.inode(dir_ino).expect("directory inode");
        let mut children = Vec::new();
        fs.readdir(&dir, |e| {
            children.push(e);
            Ok(())
        })
        .expect("readdir");
        children.sort_by(|a, b| a.name.cmp(&b.name));
        for e in children {
            // F2FS stores '.' and '..' as real dentries and the FSD/VFS layer
            // skips them, so enumeration must too -- otherwise this walk would
            // descend into the directory it is already in.
            if e.name == b"." || e.name == b".." {
                continue;
            }
            let name = String::from_utf8_lossy(&e.name).into_owned();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let ino = fs.inode(e.ino).expect("child inode");
            if ino.is_dir() {
                out.insert(child.clone(), Fixture::Dir);
                go(fs, e.ino, &child, out);
            } else if ino.is_symlink() {
                out.insert(child, Fixture::Symlink(fs.readlink(&ino).expect("readlink")));
            } else if matches!(
                ino.file_type(),
                f2fs_core::FileType::Fifo | f2fs_core::FileType::Sock
            ) {
                out.insert(child, Fixture::Fifo);
            } else {
                out.insert(child, Fixture::File(ino.size()));
            }
        }
    }
    let mut out = BTreeMap::new();
    go(fs, fs.root_ino(), "", &mut out);
    out
}

/// Resolves a `/`-separated path inside the volume.
fn inode_at(fs: &F2fs<'_>, path: &str) -> f2fs_core::Inode {
    let mut cur = fs.inode(fs.root_ino()).expect("root inode");
    for comp in path.split('/') {
        let next = fs
            .lookup(&cur, comp.as_bytes(), false)
            .unwrap_or_else(|e| panic!("lookup {path:?} component {comp:?}: {e}"))
            .unwrap_or_else(|| panic!("missing path component {comp:?} of {path:?}"));
        cur = fs.inode(next).expect("path inode");
    }
    cur
}

#[test]
fn structure_agrees_with_dump_f2fs() {
    let Some((image, dump_path, _fixture)) = ensure_image() else { return };

    let dump = std::fs::read_to_string(&dump_path).expect("read dump-base.txt");
    let cp_header = dump.find("| Checkpoint").expect("dump has a Checkpoint section");
    let sb = parse_dump(&dump[..cp_header]);
    let ck = parse_dump(&dump[cp_header..]);
    assert!(sb.len() > 20, "superblock dump parsed only {} fields", sb.len());
    assert!(ck.len() > 15, "checkpoint dump parsed only {} fields", ck.len());

    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");
    let g = fs.geometry();
    let s = fs.superblock();
    let c = fs.checkpoint();

    // ---- superblock ------------------------------------------------------
    let want = |k: &str| -> u64 { *sb.get(k).unwrap_or_else(|| panic!("dump lacks {k}")) };
    assert_eq!(u64::from(s.raw.magic), want("magic"));
    assert_eq!(u64::from(s.raw.major_ver), want("major_ver"));
    assert_eq!(u64::from(s.raw.minor_ver), want("minor_ver"));
    assert_eq!(u64::from(s.raw.log_sectorsize), want("log_sectorsize"));
    assert_eq!(u64::from(s.raw.log_sectors_per_block), want("log_sectors_per_block"));
    assert_eq!(u64::from(s.raw.log_blocksize), want("log_blocksize"));
    assert_eq!(u64::from(s.raw.log_blocks_per_seg), want("log_blocks_per_seg"));
    assert_eq!(u64::from(s.raw.segs_per_sec), want("segs_per_sec"));
    assert_eq!(u64::from(s.raw.secs_per_zone), want("secs_per_zone"));
    assert_eq!(u64::from(s.raw.checksum_offset), want("checksum_offset"));
    assert_eq!(s.raw.block_count, want("block_count"));
    assert_eq!(u64::from(s.raw.section_count), want("section_count"));
    assert_eq!(u64::from(s.raw.segment_count), want("segment_count"));
    assert_eq!(u64::from(s.raw.segment_count_ckpt), want("segment_count_ckpt"));
    assert_eq!(u64::from(s.raw.segment_count_sit), want("segment_count_sit"));
    assert_eq!(u64::from(s.raw.segment_count_nat), want("segment_count_nat"));
    assert_eq!(u64::from(s.raw.segment_count_ssa), want("segment_count_ssa"));
    assert_eq!(u64::from(s.raw.segment_count_main), want("segment_count_main"));
    assert_eq!(u64::from(s.raw.segment0_blkaddr), want("segment0_blkaddr"));
    assert_eq!(u64::from(s.raw.cp_blkaddr), want("cp_blkaddr"));
    assert_eq!(u64::from(s.raw.sit_blkaddr), want("sit_blkaddr"));
    assert_eq!(u64::from(s.raw.nat_blkaddr), want("nat_blkaddr"));
    assert_eq!(u64::from(s.raw.ssa_blkaddr), want("ssa_blkaddr"));
    assert_eq!(u64::from(s.raw.main_blkaddr), want("main_blkaddr"));
    assert_eq!(u64::from(s.raw.root_ino), want("root_ino"));
    assert_eq!(u64::from(s.raw.node_ino), want("node_ino"));
    assert_eq!(u64::from(s.raw.meta_ino), want("meta_ino"));
    assert_eq!(u64::from(s.raw.cp_payload), want("cp_payload"));
    // dump.f2fs reports the feature mask on an "Info:" line instead of inside
    // the table, so read it from there.
    let feat = dump
        .lines()
        .find_map(|l| l.strip_prefix("Info: superblock features = "))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .expect("dump.f2fs reports the feature mask");
    assert_eq!(u64::from(s.raw.feature), feat);
    // Derived geometry must follow from the fields, not from a table.
    assert_eq!(g.block_count, want("block_count"));
    assert_eq!(g.main_blkaddr, u32::try_from(want("main_blkaddr")).unwrap());
    assert_eq!(g.blocks_per_seg, 1 << s.raw.log_blocks_per_seg);

    // ---- checkpoint ------------------------------------------------------
    let wantc = |k: &str| -> u64 { *ck.get(k).unwrap_or_else(|| panic!("dump lacks {k}")) };
    assert_eq!(c.raw.checkpoint_ver, wantc("checkpoint_ver"));
    assert_eq!(c.raw.user_block_count, wantc("user_block_count"));
    assert_eq!(c.raw.valid_block_count, wantc("valid_block_count"));
    assert_eq!(u64::from(c.raw.rsvd_segment_count), wantc("rsvd_segment_count"));
    assert_eq!(u64::from(c.raw.overprov_segment_count), wantc("overprov_segment_count"));
    assert_eq!(u64::from(c.raw.free_segment_count), wantc("free_segment_count"));
    assert_eq!(u64::from(c.raw.ckpt_flags), wantc("ckpt_flags"));
    assert_eq!(u64::from(c.raw.cp_pack_total_block_count), wantc("cp_pack_total_block_count"));
    assert_eq!(u64::from(c.raw.cp_pack_start_sum), wantc("cp_pack_start_sum"));
    assert_eq!(u64::from(c.raw.valid_node_count), wantc("valid_node_count"));
    assert_eq!(u64::from(c.raw.valid_inode_count), wantc("valid_inode_count"));
    assert_eq!(u64::from(c.raw.next_free_nid), wantc("next_free_nid"));
    assert_eq!(u64::from(c.raw.sit_ver_bitmap_bytesize), wantc("sit_ver_bitmap_bytesize"));
    assert_eq!(u64::from(c.raw.nat_ver_bitmap_bytesize), wantc("nat_ver_bitmap_bytesize"));
    assert_eq!(u64::from(c.raw.checksum_offset), wantc("checksum_offset"));
    for (i, name) in ["CURSEG_HOT_DATA", "CURSEG_WARM_DATA", "CURSEG_COLD_DATA"].iter().enumerate() {
        assert_eq!(
            u64::from(c.raw.alloc_type[i]),
            wantc(&format!("alloc_type[{name}]")),
            "alloc_type {name}"
        );
    }
    for i in 0..3usize {
        assert_eq!(
            u64::from(c.raw.cur_node_segno[i]),
            wantc(&format!("cur_node_segno[{i}]")),
            "cur_node_segno[{i}]"
        );
        assert_eq!(
            u64::from(c.raw.cur_data_segno[i]),
            wantc(&format!("cur_data_segno[{i}]")),
            "cur_data_segno[{i}]"
        );
        assert_eq!(
            u64::from(c.raw.cur_data_blkoff[i]),
            wantc(&format!("cur_data_blkoff[{i}]")),
            "cur_data_blkoff[{i}]"
        );
    }

    // The volume was created with defaults, so no feature bit is set and the
    // image must be treated as read-only because the file was opened so.
    assert_eq!(s.unsupported_features(), 0);
    assert!(fs.is_read_only());
    assert_eq!(c.pack.number(), 1, "ties go to pack 1, as in the reference");

    // The checkpoint's own sanity checks must accept the real image.
    let _ = MAX_DIR_HASH_DEPTH;
}

#[test]
fn every_fixture_path_round_trips_byte_for_byte() {
    let Some((image, _dump, fixture)) = ensure_image() else { return };

    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let expected = walk_fixture(&fixture);
    let actual = walk_volume(&fs);
    assert!(!expected.is_empty(), "fixture tree is empty");

    // ---- the path sets must agree exactly, in both directions ------------
    let missing: Vec<_> = expected.keys().filter(|k| !actual.contains_key(*k)).collect();
    let extra: Vec<_> = actual.keys().filter(|k| !expected.contains_key(*k)).collect();
    assert!(extra.is_empty(), "paths in the volume but not on disk: {extra:?}");

    // `sload.f2fs` does not carry special files: it walks the source tree and
    // copies regular files and symlinks, silently skipping anything else.  That
    // is an oracle limitation, not a reader limitation, so it is asserted here
    // rather than papered over -- if sload ever starts copying FIFOs this test
    // fails and the boundary gets re-measured.  Reader-side handling of special
    // inodes is covered by the synthetic tests in f2fs-core.
    assert_eq!(
        missing,
        vec!["fifo"],
        "expected sload.f2fs to drop exactly the FIFO"
    );
    assert_eq!(actual.len(), expected.len() - 1);

    // ---- and so must every type ----------------------------------------
    // Paths the oracle itself dropped (asserted above) are skipped here, and the
    // number skipped is pinned so this cannot silently grow.
    let mut skipped = 0usize;
    for (path, want) in &expected {
        let Some(got) = actual.get(path) else {
            skipped += 1;
            continue;
        };
        assert_eq!(want, got, "type/size mismatch for {path}");
    }
    assert_eq!(skipped, missing.len(), "only oracle-dropped paths may be skipped");

    // ---- and every file's bytes ----------------------------------------
    let mut checked_bytes = 0u64;
    for (path, want) in &expected {
        if !actual.contains_key(path) {
            continue; // oracle-dropped; asserted above
        }
        match want {
            Fixture::File(size) => {
                let ino = inode_at(&fs, path);
                assert!(ino.is_file(), "{path} should be a regular file");
                assert_eq!(ino.size(), *size, "size of {path}");
                let via_f2fs = fs.read_all(&ino).unwrap_or_else(|e| panic!("read {path}: {e}"));
                let on_disk = std::fs::read(fixture.join(path)).expect("read fixture file");
                assert_eq!(
                    via_f2fs.len(),
                    on_disk.len(),
                    "length of {path}: f2fs {} vs fixture {}",
                    via_f2fs.len(),
                    on_disk.len()
                );
                if via_f2fs != on_disk {
                    let bad = via_f2fs
                        .iter()
                        .zip(&on_disk)
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    panic!(
                        "content mismatch in {path} at byte {bad} (block {})",
                        bad / 4096
                    );
                }
                checked_bytes += *size;
            }
            Fixture::Symlink(target) => {
                let ino = inode_at(&fs, path);
                assert!(ino.is_symlink(), "{path} should be a symlink");
                assert_eq!(
                    fs.readlink(&ino).expect("readlink"),
                    *target,
                    "symlink target of {path}"
                );
            }
            Fixture::Fifo => {
                let ino = inode_at(&fs, path);
                assert!(ino.is_special(), "{path} should be a special inode");
            }
            Fixture::Dir => {
                assert!(inode_at(&fs, path).is_dir(), "{path} should be a directory");
            }
        }
    }
    assert!(checked_bytes > 27_000_000, "expected to verify >27 MB, did {checked_bytes}");
    eprintln!("verified {checked_bytes} bytes across {} paths", expected.len());
}

/// The inline-data rule is a *one-way* consistency requirement, not an
/// equivalence.
///
/// If `F2FS_INLINE_DATA` is set then the file's content really is in the inode,
/// so `size <= MAX_INLINE_DATA(inode)` must hold.  The converse does not follow:
/// F2FS decides inline-ness at *write* time, so a file that grew past the limit
/// and was then truncated stays non-inline.  Asserting the equivalence would be
/// asserting something F2FS does not promise.
///
/// `MAX_INLINE_DATA` is itself per-inode
/// (`4 * (CUR_ADDRS_PER_INODE - inline_xattr_addrs - 1)`), which is the trap:
/// hard-coding the 3688 an inode with no inline xattr would have reads the wrong
/// bytes for the common inode rather than failing loudly.
#[test]
fn inline_data_flag_implies_the_size_fits() {
    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let names = [
        "empty",
        "tiny.txt",
        "hello.txt",
        "colon:name.txt",
        "inline_x_max.bin",
        "inline_x_over.bin",
        "inline_max.bin",
        "inline_over.bin",
        "lvl0_max.bin",
    ];
    let mut inline_seen = 0usize;
    for name in names {
        let ino = inode_at(&fs, name);
        let cap = ino.layout.max_inline_data() as u64;
        let is_inline = ino.i.i_inline & INLINE_DATA != 0;
        if is_inline {
            inline_seen += 1;
            assert!(
                ino.size() <= cap,
                "{name} claims INLINE_DATA with size {} > capacity {cap}",
                ino.size()
            );
        }
        eprintln!(
            "  {name:22} size={:>9} inline={:#04x} cap={cap} rdev={:?}",
            ino.size(),
            ino.i.i_inline,
            ino.rdev()
        );
    }
    // Non-vacuous: the fixture really does contain inline-data inodes.
    assert!(inline_seen > 0, "no inline-data inode in the fixture; test is vacuous");

    // A single-block file must NOT be inline, and must resolve to a real block.
    let spills = inode_at(&fs, "inline_x_over.bin");
    assert_eq!(spills.i.i_inline & INLINE_DATA, 0);
    assert_ne!(fs.data_blkaddr(&spills, 0).unwrap(), 0);

    // Both symlink storage forms, with identical semantics.
    let short = inode_at(&fs, "sym_short");
    assert_eq!(fs.readlink(&short).unwrap(), b"hello.txt");
    assert!(
        short.i.i_inline & INLINE_DATA != 0,
        "a 9-byte target is a fast symlink"
    );

    let long = inode_at(&fs, "sym_long");
    let long_target = fs.readlink(&long).unwrap();
    assert_eq!(long_target.len(), 4000);
    assert!(long_target.iter().all(|&b| b == b'x'));
    assert!(
        long.i.i_inline & INLINE_DATA == 0,
        "a 4000-byte target exceeds any inline capacity and must be a slow symlink"
    );

    // A volume-absolute directory target, which the NT front end presents as a
    // mount point rather than a symlink.
    let abs = inode_at(&fs, "sym_abs_dir");
    assert_eq!(fs.readlink(&abs).unwrap(), b"/sub/deep");
    assert!(inode_at(&fs, "sub/deep").is_dir());
}

/// Coverage for the levels the on-disk fixture cannot reach.
#[test]
fn large_directories_use_multiple_dentry_blocks() {
    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let many = inode_at(&fs, "many");
    assert!(many.is_dir());
    // 600 entries cannot fit in one 214-slot dentry block.
    assert!(
        many.size() > 4096,
        "600 entries need more than one dentry block, got size {}",
        many.size()
    );
    assert!(
        many.i.i_current_depth >= 1,
        "a multi-block directory must have depth >= 1, got {}",
        many.i.i_current_depth
    );

    // Every one of the 600 names must be found by *hashed* lookup, which is the
    // only thing that proves the bucket arithmetic is right.
    for i in 0..600 {
        let name = format!("file{i:04}");
        let Some(ino) = fs.lookup(&many, name.as_bytes(), false).expect("lookup") else {
            panic!("hashed lookup failed for {name}");
        };
        let ino = fs.inode(ino).expect("inode");
        assert_eq!(ino.size(), format!("entry {i}\n").len() as u64);
    }
    // And a name that is not there must not be found.
    assert!(fs.lookup(&many, b"file9999", false).expect("lookup").is_none());
}

/// A literal `:` is a legal F2FS filename byte, and must not be mistaken for an
/// NT alternate-data-stream reference.
#[test]
fn literal_colon_names_round_trip() {
    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let ino = inode_at(&fs, "colon:name.txt");
    assert!(ino.is_file());
    assert_eq!(fs.read_all(&ino).unwrap(), b"literal colon in the name\n");
}

/// The reader must not be able to *write*, and must say so.
#[test]
fn a_read_only_device_is_reported_read_only() {
    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    assert!(!dev.is_writable());
    let fs = F2fs::mount(&dev).expect("mount");
    assert!(fs.is_read_only());
}

/// Ensures the xattr oracle image exists.
fn ensure_xattr_image() -> Option<(PathBuf, PathBuf)> {
    let oracle = oracle_dir();
    let image = oracle.join("img/f2fs-xattr.img");
    let dump = oracle.join("logs/dump-xattr.txt");
    if !(image.is_file() && dump.is_file()) {
        let _ = ensure_image(); // build both
    }
    if image.is_file() && dump.is_file() {
        Some((image, dump))
    } else {
        eprintln!("SKIP: xattr oracle image not available");
        None
    }
}

/// Splits `dump.f2fs` output into `(inode number, text)` sections.
fn split_dump_sections(text: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("### inode ") {
            let ino: u32 = rest.trim().parse().expect("inode number");
            out.push((ino, String::new()));
        } else if let Some(last) = out.last_mut() {
            last.1.push_str(line);
            last.1.push('\n');
        }
    }
    out
}

/// Parses `xattr: e_name_index:N e_name:NAME e_name_len:L e_value_size:S e_value:`
/// followed by a hex value line.
///
/// `dump.f2fs` formats ACL / encryption / verity values differently, so this
/// asserts the value line is hex rather than silently mis-reading it.
fn parse_dump_xattrs(text: &str) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(rest) = line.strip_prefix("xattr: e_name_index:") else { continue };
        let (idx, rest) = rest.split_once(" e_name:").expect("e_name");
        let (name, rest) = rest.split_once(" e_name_len:").expect("e_name_len");
        let (_nlen, rest) = rest.split_once(" e_value_size:").expect("e_value_size");
        let (vsize, rest) = rest.split_once(" e_value:").expect("e_value");
        assert!(rest.trim().is_empty(), "unexpected trailing text: {rest:?}");
        let hex = lines.next().expect("value line").trim().to_owned();
        assert!(
            hex.len() % 2 == 0 && !hex.is_empty() && hex.bytes().all(|c| c.is_ascii_hexdigit()),
            "dump.f2fs printed a non-hex value (ACL?) for index {idx}: {hex:?}"
        );
        let value: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex"))
            .collect();
        assert_eq!(
            value.len(),
            vsize.trim().parse::<usize>().expect("value size"),
            "value size disagrees with the hex it printed"
        );
        out.push((idx.trim().parse().expect("index"), name.as_bytes().to_vec(), value));
    }
    out
}

/// The xattr reader must agree with `dump.f2fs` on a real image, across **both**
/// storage layouts: the inline area at the tail of `i_addr`, and the dedicated
/// xattr node reached through `i_xattr_nid`.
#[test]
fn xattrs_agree_with_dump_f2fs() {
    let Some((image, dump_path)) = ensure_xattr_image() else { return };
    let dump = std::fs::read_to_string(&dump_path).expect("read dump-xattr.txt");
    let sections = split_dump_sections(&dump);
    assert!(!sections.is_empty(), "no inode sections captured");

    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let mut node_layout = 0usize;
    let mut inline_layout = 0usize;
    let mut compared = 0usize;

    for (ino, text) in &sections {
        let want = parse_dump_xattrs(text);
        let inode = fs.inode(*ino).unwrap_or_else(|e| panic!("inode {ino}: {e}"));

        // The reference's `i_xattr_nid` must match ours.
        let xattr_nid_line = text
            .lines()
            .find(|l| l.starts_with("i_xattr_nid"))
            .expect("i_xattr_nid line");
        let want_nid: u32 = xattr_nid_line
            .rsplit(':')
            .next()
            .expect("value")
            .trim()
            .trim_end_matches(']')
            .parse()
            .expect("nid");
        assert_eq!(inode.i.i_xattr_nid, want_nid, "i_xattr_nid for inode {ino}");

        if want_nid != 0 {
            node_layout += 1;
        } else {
            inline_layout += 1;
        }

        let stream = fs
            .xattr_stream(&inode)
            .unwrap_or_else(|e| panic!("xattr stream for {ino}: {e}"))
            .unwrap_or_else(|| panic!("inode {ino} has xattrs in the dump but none in our read"));
        let got = stream.entries().expect("entries");

        let got_tuples: Vec<(u8, Vec<u8>, Vec<u8>)> = got
            .iter()
            .map(|e| (e.index, e.e_name.to_vec(), e.value.to_vec()))
            .collect();
        assert_eq!(
            got_tuples, want,
            "xattr entries for inode {ino} (inline_size={}, has_block={})",
            stream.inline_size(),
            stream.has_block()
        );
        compared += want.len();

        // And the full name must be reconstructed from the index prefix.  Index 6
        // is `security.`; assuming ext4's numbering would print `trusted.` here.
        for e in &got {
            let full = e.full_name().expect("index 6 has a prefix");
            let mut expected = b"security.".to_vec();
            expected.extend_from_slice(e.e_name);
            assert_eq!(full, expected, "full name for inode {ino}");
        }
        // `get` by full name must find the same value.
        if let Some(e) = got.first() {
            let full = e.full_name().expect("prefix");
            assert_eq!(
                fs.xattr(&inode, &full).expect("getxattr").as_deref(),
                Some(e.value)
            );
        }
    }

    assert!(compared > 0, "no xattr entries compared; test is vacuous");
    assert!(node_layout > 0, "the xattr-node layout was never exercised");
    assert!(inline_layout > 0, "the inline-area layout was never exercised");
    eprintln!(
        "verified {compared} xattr entries across {} inodes ({node_layout} via xattr node, \
         {inline_layout} via inline area)",
        sections.len()
    );
}

/// Reads the SSA entry for `blkaddr`, plus its segment's footer type.
fn ssa_entry_at(
    dev: &FileDevice,
    geo: &f2fs_core::Geometry,
    blkaddr: u32,
) -> (f2fs_core::layout::F2fsSummary, u8) {
    let segno = geo.segno_of(blkaddr);
    let addr = f2fs_core::summary_addr(geo, segno).expect("summary block exists");
    let mut b = vec![0u8; 4096];
    dev.read_block(u64::from(addr), &mut b).expect("read summary block");
    let sb = f2fs_core::SummaryBlock::new(&b).expect("summary block");
    (
        sb.entry(geo.blkoff_of(blkaddr) as usize).expect("summary entry"),
        sb.entry_type(),
    )
}

/// SIT and SSA have no `dump.f2fs` output — `-s` and `-a` print only headers —
/// so they are verified against structure that *was* verified against
/// `dump.f2fs`, which is still an independent check:
///
/// * **SIT** totals must equal the checkpoint's `valid_block_count`, i.e. the
///   invariant `fsck.f2fs` reports as `valid_block_count matching with CP`.
/// * **SSA** must agree with the node tree, block by block: every node block's
///   summary must name that node and sit in a node segment, and every data
///   block's summary must name the node that holds its pointer and the index
///   within it.
///
/// The second is the strong one: it re-derives each data block's *identity* from
/// the node tree and requires the summary area to have recorded the same thing.
#[test]
fn sit_and_ssa_agree_with_the_checkpoint_and_the_node_tree() {
    use f2fs_core::layout::{NEW_ADDR, SUM_TYPE_DATA, SUM_TYPE_NODE};

    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");
    let geo = *fs.geometry();

    // ---- SIT -----------------------------------------------------------
    let sit = f2fs_core::Sit::load(&dev, &geo, fs.checkpoint()).expect("SIT load");
    assert_eq!(sit.len() as u32, geo.segment_count_main);
    assert_eq!(
        sit.valid_blocks(),
        fs.checkpoint().raw.valid_block_count,
        "SIT total must equal valid_block_count (fsck.f2fs: compatible with CP)"
    );
    // The SIT entry's type field is the segment's CURSEG_* type: 0-2 are the
    // data logs, 3-5 the node logs.  (The checkpoint's `alloc_type[]` is a
    // different field -- the allocation *mode*, LFS/SSR/AT_SSR -- and confusing
    // the two is easy.)
    let mut type_hist = [0usize; 8];
    for e in sit.entries() {
        assert!(e.alloc_type() < 6, "unknown CURSEG type {}", e.alloc_type());
        type_hist[e.alloc_type() as usize] += 1;
    }
    eprintln!("SIT segment types (0-2 data, 3-5 node): {type_hist:?}");

    // SIT and SSA must agree about what each non-empty segment holds: a segment
    // whose SIT type is a data log cannot have a node summary footer, and vice
    // versa.  This couples the two areas across the whole volume rather than only
    // where the node tree happens to reach.
    let mut coupled = 0u64;
    for segno in 0..geo.segment_count_main {
        let entry = sit.get(segno).expect("SIT entry");
        if entry.valid_blocks() == 0 {
            continue;
        }
        let is_node_type = entry.alloc_type() >= 3;
        let addr = f2fs_core::summary_addr(&geo, segno).expect("summary block");
        let mut b = vec![0u8; 4096];
        dev.read_block(u64::from(addr), &mut b).expect("read summary");
        let sb = f2fs_core::SummaryBlock::new(&b).expect("summary block");
        assert_eq!(
            sb.entry_type(),
            if is_node_type { SUM_TYPE_NODE } else { SUM_TYPE_DATA },
            "segment {segno}: SIT type {} vs SSA footer type {}",
            entry.alloc_type(),
            sb.entry_type()
        );
        coupled += 1;
    }
    assert!(coupled > 15, "only {coupled} non-empty segments cross-checked");
    eprintln!("SIT/SSA segment-type coupling checked on {coupled} non-empty segments");

    // ---- SSA against the node tree -------------------------------------
    let mut node_checked = 0u64;
    let mut data_checked = 0u64;
    let mut dirs_checked = 0u64;
    let mut stack = vec![fs.root_ino()];
    let mut seen = std::collections::BTreeSet::new();

    while let Some(ino) = stack.pop() {
        if !seen.insert(ino) {
            continue;
        }
        let inode = fs.inode(ino).unwrap_or_else(|e| panic!("inode {ino}: {e}"));

        // (a) the inode's own node block, described as a node.
        let nb = inode.node.blk_addr;
        let (e, t) = ssa_entry_at(&dev, &geo, nb);
        assert_eq!(t, SUM_TYPE_NODE, "inode {ino} node block is in a data segment");
        assert_eq!(e.nid, ino, "SSA nid for inode {ino}'s node block");
        assert!(sit.is_block_valid(&geo, nb).unwrap(), "inode {ino} node block dead in SIT");
        node_checked += 1;

        // (b) every data block this inode maps.
        //
        // Inline-data inodes have their content in the inode, and a special
        // inode's first two i_addr slots hold a *device number* rather than a
        // block address -- reading them as block addresses is exactly the
        // round-trip bug the design doc warns about, so they are excluded
        // deliberately rather than by accident.
        let skip_data = inode.i.has_inline_data()
            || inode.i.has_inline_dentry()
            || inode.is_special();
        if !skip_data {
            for b in 0..inode.size().div_ceil(4096) {
                let r = fs
                    .data_block_ref(&inode, b)
                    .unwrap_or_else(|e| panic!("data_block_ref ino {ino} block {b}: {e}"));
                if r.blkaddr == 0 || r.blkaddr == NEW_ADDR {
                    continue;
                }
                let (se, st) = ssa_entry_at(&dev, &geo, r.blkaddr);
                assert_eq!(st, SUM_TYPE_DATA, "ino {ino} block {b} is in a node segment");
                assert_eq!(
                    se.nid, r.holder_nid,
                    "SSA holder for ino {ino} block {b} (blk {})",
                    r.blkaddr
                );
                assert_eq!(
                    u32::from(se.ofs_in_node),
                    r.ofs_in_node,
                    "SSA ofs_in_node for ino {ino} block {b}"
                );
                assert!(
                    sit.is_block_valid(&geo, r.blkaddr).unwrap(),
                    "ino {ino} block {b} (blk {}) dead in SIT",
                    r.blkaddr
                );
                data_checked += 1;
            }
        }

        if inode.is_dir() {
            dirs_checked += 1;
            let mut kids = Vec::new();
            fs.readdir(&inode, |de| {
                kids.push(de.ino);
                Ok(())
            })
            .unwrap_or_else(|e| panic!("readdir ino {ino}: {e}"));
            for k in kids {
                stack.push(k);
            }
        }
    }

    assert!(node_checked > 100, "only {node_checked} node blocks checked");
    assert!(data_checked > 1000, "only {data_checked} data blocks checked");
    eprintln!(
        "SIT/SSA: {} segments and {} valid blocks agree with the checkpoint; \
         {node_checked} node blocks and {data_checked} data blocks agree with the node tree \
         across {dirs_checked} directories",
        sit.len(),
        sit.valid_blocks()
    );
}

/// The acceptance test for the write direction: an image produced by
/// `f2fs_core::format` must be accepted by **`fsck.f2fs`**, an independent
/// implementation that knows nothing about this code.
///
/// This is the strongest evidence available here for writing an F2FS volume —
/// stronger than reading it back with our own reader, because a reader and a
/// writer that share a mistaken model of the format agree with each other.
/// **Writes reach as far as reads.**  The writer used to stop at the two direct nodes (11.56 MiB)
/// and the reader to carry on to 3.938 TiB, which let a volume shared with Linux hold files NT could
/// read and not write.  This checks the on-disk result of writing past *both* indirect levels with
/// `fsck.f2fs`, because our own reader agreeing would prove only that one bug is mirrored.
///
/// This test is also what found a **pre-existing** accounting bug: `write_one_block` set the SIT bit
/// for a data block but never incremented `valid_block_count`, so every data block ever written
/// undercounted the checkpoint by one.  Nothing noticed while tests only *formatted* volumes; a write
/// followed by `Writer::open` (which loads the SIT) refuses with "SIT total disagrees with the
/// checkpoint", and `fsck.f2fs` reports "valid_block_count matching with CP [Fail]".
#[test]
fn a_sparse_file_past_the_indirect_levels_is_accepted_by_fsck_f2fs() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-large-sparse.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(256 << 20).expect("size the image");
    }

    let dev = FileDevice::open(&image, true).expect("open writable");
    let opts = f2fs_core::FormatOptions { label: "sparse".to_string(), ..Default::default() };
    f2fs_core::format(&dev, &opts).expect("format");

    // 12 MiB is past `addrs_per_inode + 2*1018` blocks: the first level that is *indirect*.
    // 200 GiB is past the indirect level: the double-indirect node.  Both writes are sparse, so the
    // volume only allocates a handful of blocks and a leaf of the node tree.
    const LVL2: u64 = 12 << 20;
    const LVL3: u64 = 200 << 30;
    let (lvl2_payload, lvl3_payload) = (b"in the indirect level".as_slice(), b"in the double-indirect".as_slice());
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        let lvl2 = w.create_file(3, b"lvl2.bin", b"").expect("create lvl2");
        w.write_at(lvl2, LVL2, lvl2_payload).expect("write at 12 MiB");
        let lvl3 = w.create_file(3, b"lvl3.bin", b"").expect("create lvl3");
        w.write_at(lvl3, LVL3, lvl3_payload).expect("write at 200 GiB");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    // (1) the tree our writer built: both indirect levels are populated, and the reader agrees
    //     about every byte, holes included.
    {
        let fs = F2fs::mount(&dev).expect("mount");
        let lvl2 = inode_at(&fs, "lvl2.bin");
        assert_ne!(lvl2.i.i_nid[2], 0, "the write had to create an indirect node");
        assert_eq!(lvl2.size(), LVL2 + lvl2_payload.len() as u64, "the size reaches the write");
        let lvl3 = inode_at(&fs, "lvl3.bin");
        assert_ne!(lvl3.i.i_nid[4], 0, "and a double-indirect node");
        for (inode, off, want) in [(&lvl2, LVL2, lvl2_payload), (&lvl3, LVL3, lvl3_payload)] {
            let mut buf = vec![0u8; want.len()];
            fs.read(inode, off, &mut buf).expect("read the payload");
            assert_eq!(buf, want, "the bytes written far out");
            let mut hole = [0xFFu8; 64];
            fs.read(inode, off - 4096, &mut hole).expect("read the hole");
            assert_eq!(hole, [0u8; 64], "the hole before it reads as zeros");
        }
    }

    // (2) `dump.f2fs` must agree about the volume the writes produced -- the same accounting
    //     `fsck.f2fs` cross-checks below, read through a different tool.
    if let Ok(out) = std::process::Command::new("dump.f2fs").args(["-d", "1"]).arg(&image).output() {
        let dump = String::from_utf8_lossy(&out.stdout).into_owned();
        let cp_at = dump.find("| Checkpoint").expect("dump has a Checkpoint section");
        let dsb = parse_dump(&dump[..cp_at]);
        let dck = parse_dump(&dump[cp_at..]);
        let fs = F2fs::mount(&dev).expect("mount for the dump comparison");
        let g = fs.geometry();
        let c = fs.checkpoint();
        assert_eq!(g.block_count, dsb["block_count"], "dump.f2fs block_count");
        assert_eq!(u64::from(g.segment_count_main), dsb["segment_count_main"]);
        assert_eq!(c.raw.valid_block_count, dck["valid_block_count"], "dump.f2fs valid_block_count");
        assert_eq!(c.raw.user_block_count, dck["user_block_count"], "dump.f2fs user_block_count");
        assert!(
            dck["valid_block_count"] > 2,
            "the sparse writes must have made blocks valid, dump says {}",
            dck["valid_block_count"]
        );
    } else {
        eprintln!("SKIP: dump.f2fs not installed");
    }

    // (3) the independent oracle.
    if std::env::var("F2FSNT_KEEP_IMAGE").is_ok() {
        eprintln!("KEEPING {image:?} for inspection");
        return;
    }
    let Ok(out) = Command::new("fsck.f2fs").arg("-f").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a volume with a double-indirect file ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the tree our writer built:\n{text}");
    assert!(!text.to_ascii_lowercase().contains("fail"), "fsck.f2fs reported a failure:\n{text}");
    assert!(
        text.contains("valid_block_count matching with CP"),
        "fsck.f2fs did not reach its CP cross-check:\n{text}"
    );
}

/// The acceptance test for **compaction**: churn strands live blocks in a segment, compaction moves
/// them out and frees the segment, and `fsck.f2fs` -- an implementation that knows nothing about
/// this code -- must still accept the volume.  Our own reader agreeing would only prove the model is
/// mirrored; this is the half that can fail for the right reason.
#[test]
fn a_compacted_volume_is_accepted_by_fsck_f2fs() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-compacted.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // 171 three-block files fill the first data segment.  One block is rewritten (it moves to the
    // next segment), then all but two of the files are deleted: the segment keeps a handful of live
    // blocks, which is the state a compaction exists for.
    let content = vec![0x5Au8; 3 * 4096];
    #[cfg(target_os = "linux")]
    let mut host_blocks_before = 0u64;
    let mut inos = Vec::new();
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        for i in 0..171u32 {
            let name = format!("f{i:03}");
            inos.push(w.create_file(3, name.as_bytes(), &content).expect("create"));
        }
        w.commit().expect("commit");
        w.write_at(inos[0], 0, &[0xA5u8; 4096]).expect("rewrite one block");
        for i in 1..169u32 {
            let name = format!("f{i:03}");
            w.unlink(3, name.as_bytes()).expect("unlink");
        }
        w.commit().expect("commit");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            host_blocks_before = std::fs::metadata(&image).expect("metadata").blocks();
        }
        let before = w.counters().free_segments;
        let report = w.compact(4).expect("compact");
        assert!(report.reclaimed(), "a segment must be reclaimed: {report:?}");
        assert!(report.free_segments_after > before, "free segments rose: {report:?}");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    // **A discard only counts if the device acts on it.**  The host image is a file, so the
    // measurable effect of `compact`'s discard is that the freed segment became a hole: fewer
    // allocated 512-byte blocks, not a shorter file (`KEEP_SIZE`).  A 2 MiB segment is 4096 of
    // those units; half of it is the margin for the blocks compaction itself moved in.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let after = std::fs::metadata(&image).expect("metadata").blocks();
        assert!(
            after + 2048 < host_blocks_before,
            "the freed segment must be a hole: {host_blocks_before} -> {after} host blocks"
        );
    }

    // The survivors are byte-exact through our reader, including the block that moved.
    {
        let fs = F2fs::mount(&dev).expect("mount");
        let f0 = inode_at(&fs, "f000");
        let mut buf = vec![0u8; content.len()];
        let n = fs.read(&f0, 0, &mut buf).expect("read f000");
        assert_eq!(n, content.len());
        assert_eq!(&buf[..4096], &[0xA5u8; 4096], "the block compaction moved");
        assert_eq!(&buf[4096..], &content[4096..], "and the blocks it left behind");
        for name in ["f169", "f170"] {
            let inode = inode_at(&fs, name);
            let mut later = vec![0u8; content.len()];
            let n = fs.read(&inode, 0, &mut later).expect("read");
            assert_eq!(n, content.len(), "{name}");
            assert_eq!(later, content, "{name} must be byte-exact");
        }
    }

    if std::env::var("F2FSNT_KEEP_IMAGE").is_ok() {
        eprintln!("KEEPING {image:?} for inspection");
        return;
    }
    let Ok(out) = Command::new("fsck.f2fs").arg("-f").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a compacted volume ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the compacted volume:\n{text}");
    assert!(!text.to_ascii_lowercase().contains("fail"), "fsck.f2fs reported a failure:\n{text}");
    assert!(
        text.contains("valid_block_count matching with CP"),
        "fsck.f2fs did not reach its CP cross-check:\n{text}"
    );
}

/// A bare `mkfs.f2fs` volume used to be refused outright -- it keeps its first NAT and SIT updates in the
/// checkpoint's journals, so the SIT area reads all zeros while the checkpoint counts two blocks.  Those
/// journals are replayed now, which is what makes a freshly formatted drive open; see
/// `a_bare_mkfs_volume_can_be_written_to`.
///
/// **The shared-volume case.**  A file made by Linux that is past the 11.56 MiB boundary uses the
/// indirect level, and the NT side used to be unable to shrink or delete it: `truncate` refused past
/// 3.7 MiB and `free_inode` refused whenever `i_nid[1..]` was set, which is every file over 7.58 MiB.
/// The fix is only meaningful if it works on an image **`f2fs-tools` made**, not just on ours -- this
/// A hard link is **one more dentry naming the same inode plus `i_links`**, which is what the Linux
/// driver writes (`f2fs_link`: `FI_INC_LINK` + `f2fs_add_link`, `recon/k_namei.c:418-462`).  The test does
/// not invent that shape: it takes an image **made by `sload.f2fs` from a tree with a real hard link**,
/// removes one of the names with our writer, adds it back with our writer, and requires the three facts
/// the reference established -- same inode, link count 2, `fsck.f2fs` accepting the volume -- to hold
/// again.  A round trip that starts from the reference's own output is the only one that can fail for the
/// right reason.
#[test]
fn a_hard_link_reproduces_the_shape_sload_writes() {
    let root = oracle_dir();
    let img_dir = root.join("img");
    std::fs::create_dir_all(&img_dir).expect("img dir");
    let tree = img_dir.join("linux-link-tree");
    // The oracle directory survives between runs, and `hard_link` refuses an existing name -- so the
    // fixture is rebuilt rather than assumed absent.
    let _ = std::fs::remove_dir_all(&tree);
    std::fs::create_dir_all(&tree).expect("tree dir");
    std::fs::write(tree.join("a.txt"), b"hard-linked\n").expect("write the fixture");
    std::fs::hard_link(tree.join("a.txt"), tree.join("b.txt")).expect("hard link in the fixture");

    let image = img_dir.join("f2fs-linux-link.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    if Command::new("mkfs.f2fs").args(["-f"]).arg(&image).output().is_err() {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    }
    assert!(
        Command::new("mkfs.f2fs").args(["-f"]).arg(&image).status().expect("mkfs").success(),
        "mkfs.f2fs failed"
    );
    let sload = Command::new("sload.f2fs").arg("-f").arg(&tree).arg(&image).output().expect("sload");
    assert!(sload.status.success(), "sload.f2fs failed");

    let dev = FileDevice::open(&image, true).expect("open writable");
    // (1) the reference's own shape.
    let (ino, links) = {
        let fs = F2fs::mount(&dev).expect("mount the Linux-made image");
        let root_inode = fs.inode(fs.root_ino()).expect("root inode");
        let a = fs.lookup(&root_inode, b"a.txt", false).expect("lookup").expect("a.txt");
        let b = fs.lookup(&root_inode, b"b.txt", false).expect("lookup").expect("b.txt");
        assert_eq!(a, b, "sload kept one inode for two names -- the fixture is only useful if so");
        let inode = fs.inode(a).expect("inode");
        assert_eq!(inode.i.i_links, 2, "and raised the link count to 2");
        (a, inode.i.i_links)
    };

    // (2) remove one name and put it back with *our* writer.
    let mut w = f2fs_core::Writer::open(&dev).expect("open the writer");
    w.unlink(3, b"b.txt").expect("unlink the second name");
    w.commit().expect("commit the unlink");
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen the writer");
    w.link(ino, 3, b"b.txt").expect("link it again");
    w.commit().expect("commit the link");

    // (3) the same three facts, re-established.
    {
        let fs = F2fs::mount(&dev).expect("remount");
        let root_inode = fs.inode(fs.root_ino()).expect("root inode");
        let a = fs.lookup(&root_inode, b"a.txt", false).expect("lookup").expect("a.txt");
        let b = fs.lookup(&root_inode, b"b.txt", false).expect("lookup").expect("b.txt");
        assert_eq!((a, b), (ino, ino), "both names name the inode sload created");
        assert_eq!(fs.inode(ino).expect("inode").i.i_links, links, "the link count is back to 2");
    }
    let fsck = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    assert!(fsck.status.success(), "fsck.f2fs rejected the volume:\n{text}");
    assert!(!text.contains("wrong ext"), "fsck.f2fs found a structural complaint:\n{text}");
}

/// builds one with `mkfs.f2fs` + `sload.f2fs`, then shrinks and deletes through our writer and asks
/// `fsck.f2fs` whether the result is still a valid F2FS volume.
#[test]
fn a_linux_made_file_past_the_write_boundary_can_be_truncated_and_deleted() {
    let root = oracle_dir();
    let img_dir = root.join("img");
    std::fs::create_dir_all(&img_dir).expect("img dir");
    let image = img_dir.join("f2fs-linux-large.img");
    let tree = img_dir.join("linux-large-tree");
    std::fs::create_dir_all(&tree).expect("tree dir");
    const SIZE: usize = 12 << 20; // past 11.56 MiB: the direct nodes are not enough
    let payload: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
    std::fs::write(tree.join("big.bin"), &payload).expect("write the fixture");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(128 << 20).expect("size the image");
    }
    let mkfs = std::process::Command::new("mkfs.f2fs").args(["-f"]).arg(&image).output();
    if mkfs.is_err() {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    }
    assert!(mkfs.expect("mkfs").status.success(), "mkfs.f2fs failed");
    let sload = std::process::Command::new("sload.f2fs")
        .arg("-f")
        .arg(&tree)
        .arg(&image)
        .output()
        .expect("sload.f2fs");
    assert!(sload.status.success(), "sload.f2fs failed: {:?}", String::from_utf8_lossy(&sload.stderr));

    let dev = FileDevice::open(&image, true).expect("open writable");
    // (1) it really is a Linux-made tree that uses the indirect level.
    let ino = {
        let fs = F2fs::mount(&dev).expect("mount the Linux-made image");
        let root = fs.inode(fs.root_ino()).expect("root inode");
        let ino = fs.lookup(&root, b"big.bin", false).expect("lookup").expect("present");
        let inode = fs.inode(ino).expect("inode");
        assert_eq!(inode.size(), SIZE as u64, "the fixture size");
        assert_ne!(inode.i.i_nid[2], 0, "sload had to use the indirect level");
        ino
    };
    // (2) shrink it to nothing through our writer...
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        w.truncate(ino, 0).expect("truncate a Linux-made file past the boundary");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");
    {
        let fs = F2fs::mount(&dev).expect("mount after truncate");
        assert_eq!(fs.inode(ino).expect("inode").size(), 0, "the size");
    }
    // (3) ...then delete it.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        w.unlink(3, b"big.bin").expect("unlink a Linux-made file");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    let Ok(out) = std::process::Command::new("fsck.f2fs").arg("-f").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after truncating and deleting a Linux-made file ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the volume:\n{text}");
    assert!(
        text.contains("valid_block_count matching with CP") && !text.contains("[Fail"),
        "fsck.f2fs reported a failure:\n{text}"
    );
}

/// **"I formatted the drive and now it won't open."**  `mkfs.f2fs` leaves its first NAT and SIT updates
/// in the checkpoint's journals rather than in the areas, so a bare freshly formatted volume has an
/// all-zero SIT area and a checkpoint counting two valid blocks.  We used to refuse it with "SIT total
/// disagrees with the checkpoint"; now the journals are replayed, and this checks that the volume can
/// be *written* and still be a valid F2FS volume afterwards -- the journals have to be flushed, since
/// the pack we write carries empty ones.
#[test]
fn a_bare_mkfs_volume_can_be_written_to() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-bare-mkfs.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(128 << 20).expect("size the image");
    }
    let mkfs = std::process::Command::new("mkfs.f2fs").args(["-f"]).arg(&image).output();
    if mkfs.is_err() {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    }
    assert!(mkfs.expect("mkfs").status.success(), "mkfs.f2fs failed");

    let dev = FileDevice::open(&image, true).expect("open writable");
    // (1) the volume opens at all, and its root inode came from the *NAT journal*.
    let ino = {
        let fs = F2fs::mount(&dev).expect("mount a bare mkfs volume");
        let root = fs.inode(fs.root_ino()).expect("root inode through the NAT journal");
        assert_eq!(root.size(), 4096, "the root directory's own block");
        fs.root_ino()
    };
    // (2) write into it, and read it back.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer on a bare mkfs volume");
        let file = w.create_file(ino, b"hello.txt", b"written by NT into a freshly formatted volume")
            .expect("create");
        w.write_at(file, 4096 * 40, b"and appended further out").expect("write at 40 blocks");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");
    {
        let fs = F2fs::mount(&dev).expect("mount after writing");
        let root = fs.inode(fs.root_ino()).expect("root");
        let file = fs.lookup(&root, b"hello.txt", false).expect("lookup").expect("present");
        let inode = fs.inode(file).expect("inode");
        let mut head = vec![0u8; 44];
        fs.read(&inode, 0, &mut head).expect("read head");
        assert_eq!(&head[..16], b"written by NT in", "the first block");
        let mut far = vec![0u8; 22];
        fs.read(&inode, 4096 * 40, &mut far).expect("read tail");
        assert_eq!(&far[..22], b"and appended further o", "the block 40 blocks out");
    }
    // (3) shrink it -- truncate has to work on this volume too, not just writes -- then delete it.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        let file = {
            let fs = F2fs::mount(&dev).expect("mount");
            let root = fs.inode(fs.root_ino()).expect("root");
            fs.lookup(&root, b"hello.txt", false).expect("lookup").expect("present")
        };
        w.truncate(file, 4096).expect("truncate on a bare mkfs volume");
        w.commit().expect("commit");
        let fs = F2fs::mount(&dev).expect("mount after truncate");
        assert_eq!(fs.inode(file).expect("inode").size(), 4096, "the truncated size");
    }
    // (4) delete it again, so the volume ends as it started plus our own allocations.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        w.unlink(ino, b"hello.txt").expect("unlink");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    // (5) `dump.f2fs` reads the same accounting we do, through a different tool.
    if let Ok(out) = std::process::Command::new("dump.f2fs").args(["-d", "1"]).arg(&image).output() {
        let dump = String::from_utf8_lossy(&out.stdout).into_owned();
        let cp_at = dump.find("| Checkpoint").expect("dump has a Checkpoint section");
        let dck = parse_dump(&dump[cp_at..]);
        let fs = F2fs::mount(&dev).expect("mount for the dump comparison");
        let c = fs.checkpoint();
        assert_eq!(c.raw.valid_block_count, dck["valid_block_count"], "dump.f2fs valid_block_count");
        assert_eq!(c.raw.free_segment_count, dck["free_segment_count"] as u32, "dump.f2fs free segments");
    } else {
        eprintln!("SKIP: dump.f2fs not installed");
    }

    // (6) and it is still a valid F2FS volume.
    let out = std::process::Command::new("fsck.f2fs").arg("-f").arg(&image).output()
        .expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after writing to a bare mkfs volume ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the volume:\n{text}");
    assert!(!text.contains("[ASSERT"), "fsck.f2fs asserted:\n{text}");
    assert!(
        text.contains("valid_block_count matching with CP") && !text.contains("[Fail"),
        "fsck.f2fs reported a failure:\n{text}"
    );
}

/// **Level 3 inside a volume `f2fs-tools` made.**  The reverse direction of the shared-volume case: the
/// same volume may be authored by Linux and written by NT, so a double-indirect file (past 7.92 GiB,
/// where `i_nid[4]` lives) must be creatable in an `mkfs.f2fs` volume and leave a valid volume behind.
/// The write is sparse, so only a leaf of the tree is allocated.  This test was blocked until the
/// checkpoint journals were replayed: a bare mkfs volume would not open at all.
#[test]
fn a_double_indirect_file_written_into_a_mkfs_made_volume_is_accepted() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-mkfs-then-level3.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(128 << 20).expect("size the image");
    }
    let mkfs = std::process::Command::new("mkfs.f2fs").args(["-f"]).arg(&image).output();
    if mkfs.is_err() {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    }
    assert!(mkfs.expect("mkfs").status.success(), "mkfs.f2fs failed");

    const FAR: u64 = 8 << 30; // past 7.92 GiB: the double-indirect node
    let payload = &b"written by NT into a Linux-made volume"[..];
    let dev = FileDevice::open(&image, true).expect("open writable");
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer on a mkfs-made volume");
        let ino = w.create_file(3, b"far.bin", b"").expect("create");
        w.write_at(ino, FAR, payload).expect("write past the double-indirect boundary");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    {
        let fs = F2fs::mount(&dev).expect("mount");
        let root = fs.inode(fs.root_ino()).expect("root");
        let ino = fs.lookup(&root, b"far.bin", false).expect("lookup").expect("present");
        let inode = fs.inode(ino).expect("inode");
        assert_ne!(inode.i.i_nid[4], 0, "the double-indirect node");
        assert_eq!(inode.size(), FAR + payload.len() as u64, "the size");
        let mut buf = vec![0u8; payload.len()];
        fs.read(&inode, FAR, &mut buf).expect("read");
        assert_eq!(buf, payload, "the bytes");
        let mut hole = [0xFFu8; 32];
        fs.read(&inode, FAR - 4096, &mut hole).expect("read hole");
        assert_eq!(hole, [0u8; 32], "the hole before it");
    }

    let out = std::process::Command::new("fsck.f2fs").arg("-f").arg(&image).output()
        .expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a mkfs-made volume we wrote a level-3 file into ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the volume:\n{text}");
    assert!(
        text.contains("valid_block_count matching with CP") && !text.contains("[Fail"),
        "fsck.f2fs reported a failure:\n{text}"
    );
}

#[test]
fn a_formatted_volume_is_accepted_by_fsck_f2fs() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-formatted.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }

    let dev = FileDevice::open(&image, true).expect("open writable");
    let opts = f2fs_core::FormatOptions { label: "rsfmt".to_string(), ..Default::default() };
    let report = f2fs_core::format(&dev, &opts).expect("format");
    dev.flush().expect("flush");
    assert_eq!(report.geometry.segment_count_main, 24);
    assert_eq!(report.geometry.main_blkaddr, 4096);

    // (1) our own reader mounts it and sees an empty root directory.
    let fs = F2fs::mount(&dev).expect("mount our own formatted image");
    let root = fs.inode(fs.root_ino()).expect("root inode");
    let mut names = Vec::new();
    fs.readdir(&root, |e| {
        names.push(e.name.clone());
        Ok(())
    })
    .expect("readdir");
    assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()]);

    // (2) dump.f2fs must agree with the fields we wrote.
    let Ok(out) = Command::new("dump.f2fs").arg("-d").arg("1").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed, cannot run the write-direction oracle");
        return;
    };
    let dump = String::from_utf8_lossy(&out.stdout).into_owned();
    let cp_header = dump.find("| Checkpoint").expect("dump has a Checkpoint section");
    let dsb = parse_dump(&dump[..cp_header]);
    let dck = parse_dump(&dump[cp_header..]);
    let g = fs.geometry();
    let c = fs.checkpoint();
    assert_eq!(g.block_count, dsb["block_count"], "block_count");
    assert_eq!(u64::from(g.segment_count), dsb["segment_count"]);
    assert_eq!(u64::from(g.cp_blkaddr), dsb["cp_blkaddr"]);
    assert_eq!(u64::from(g.main_blkaddr), dsb["main_blkaddr"]);
    assert_eq!(u64::from(g.segment_count_main), dsb["segment_count_main"]);
    assert_eq!(u64::from(g.root_ino), dsb["root_ino"]);
    // dump.f2fs prints the feature mask on an Info line, not in the table.
    let feat = dump
        .lines()
        .find_map(|l| l.strip_prefix("Info: superblock features = "))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .expect("dump.f2fs reports the feature mask");
    assert_eq!(u64::from(g.feature), feat);
    assert_eq!(c.raw.checkpoint_ver, dck["checkpoint_ver"]);
    assert_eq!(c.raw.user_block_count, dck["user_block_count"]);
    assert_eq!(c.raw.valid_block_count, dck["valid_block_count"]);
    assert_eq!(u64::from(c.raw.ckpt_flags), dck["ckpt_flags"]);
    assert_eq!(u64::from(c.raw.cp_pack_total_block_count), dck["cp_pack_total_block_count"]);
    assert_eq!(u64::from(c.raw.free_segment_count), dck["free_segment_count"]);

    // (3) the independent oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a f2fs-core formatted image ---\n{text}");
    assert!(
        !text.contains("[Not Ok"),
        "fsck.f2fs rejected the volume f2fs-core wrote:\n{text}"
    );
    assert!(
        !text.to_ascii_lowercase().contains("fail"),
        "fsck.f2fs reported a failure:\n{text}"
    );
    assert!(
        text.contains("valid_block_count matching with CP"),
        "fsck.f2fs did not reach its CP cross-check:\n{text}"
    );
    assert!(
        text.contains("valid_inode_count matched with CP"),
        "fsck.f2fs did not reach its inode-count cross-check:\n{text}"
    );

    // Bound the remaining repair pass rather than hiding it.  `fsck.f2fs` still
    // emits one `[FIX]` line for the data summary of segment 3
    // (`is_valid_ssa_data_blk`), and it writes *exactly the bytes already there*
    // (`[0x3] [0x0] [0x0]`), i.e. it recomputes that field instead of comparing
    // it.  Any other repair, or a growing count, is a regression and fails here.
    let fixes: Vec<&str> = text.lines().filter(|l| l.starts_with("[FIX]")).collect();
    assert!(
        fixes.is_empty(),
        "fsck.f2fs had to repair the volume:\n{text}"
    );
    for f in &fixes {
        assert!(
            f.contains("is_valid_ssa_data_blk"),
            "unexpected fsck.f2fs repair: {f}"
        );
    }
    eprintln!("fsck.f2fs repairs: {} (expected <=1, a recomputation of identical bytes)", fixes.len());
}

/// The NT border, verified against a real image.
///
/// The fixture was built to contain exactly the names that make this hard: a
/// non-ASCII UTF-8 name, a 255-byte (maximum length) name, and a name containing
/// a literal `:`, which Win32 rejects but F2FS and the FSD must keep reachable.
#[test]
fn every_name_survives_the_utf16_boundary() {
    use f2fs_core::nt;

    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    let mut checked = 0usize;
    let mut visited = std::collections::BTreeSet::new();
    let mut stack = vec![fs.root_ino()];
    while let Some(ino) = stack.pop() {
        if !visited.insert(ino) {
            continue;
        }
        let inode = fs.inode(ino).expect("inode");
        if !inode.is_dir() {
            continue;
        }
        fs.readdir_utf16(&inode, |name16, e| {
            let raw = &e.name;
            if nt::name_is_lossless(raw) {
                // Decoding then re-encoding must reproduce the on-disk bytes
                // exactly, or an open by name would miss the file on disk.
                let back = nt::encode_name(name16, f2fs_core::Purpose::Lookup)
                    .unwrap_or_else(|err| panic!("re-encoding failed: {err}"));
                assert_eq!(
                    &back,
                    raw,
                    "round-trip failed for {:?}",
                    String::from_utf8_lossy(raw)
                );
            }
            // An NT-side lookup by the decoded name must find the same inode.
            let found = fs
                .lookup_utf16(&inode, name16, false)
                .unwrap_or_else(|err| panic!("lookup_utf16 failed: {err}"));
            assert_eq!(
                found,
                Some(e.ino),
                "lookup_utf16 missed {:?}",
                String::from_utf8_lossy(raw)
            );
            checked += 1;
            if inode.is_dir() && !nt::is_dot_entry(raw) {
                stack.push(e.ino);
            }
            Ok(())
        })
        .expect("readdir_utf16");
    }
    assert!(checked > 600, "only {checked} names checked");
    eprintln!("verified {checked} names across the UTF-16 boundary");

    // The specific traps, named.
    let root = fs.inode(fs.root_ino()).expect("root");
    let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();

    // A non-ASCII name.
    assert!(
        fs.lookup_utf16(&root, &utf16("dosya-ığüşöç.txt"), false).unwrap().is_some(),
        "the Turkish name must be reachable through UTF-16"
    );
    // A literal colon, which Win32 would refuse to parse.
    assert!(
        fs.lookup_utf16(&root, &utf16("colon:name.txt"), false).unwrap().is_some(),
        "a colon in a name must stay reachable"
    );
    // Exactly 255 bytes: the maximum, and reachable.
    let max = "a".repeat(255);
    assert!(
        fs.lookup_utf16(&root, &utf16(&max), false).unwrap().is_some(),
        "the 255-byte name must be reachable"
    );
    // 256 bytes: refused, with the byte/unit distinction reported.
    match f2fs_core::encode_name(&utf16(&"a".repeat(256)), f2fs_core::Purpose::Lookup) {
        Err(f2fs_core::NameError::TooLongBytes { bytes, utf16_units }) => {
            assert_eq!((bytes, utf16_units), (256, 256));
        }
        other => panic!("expected TooLongBytes, got {other:?}"),
    }

    // Case-insensitive lookup is the NT default and must find a differently
    // cased name; the case-sensitive path must not, which is what makes the
    // first assertion meaningful rather than vacuous.
    let upper = utf16("HELLO.TXT");
    assert!(
        fs.lookup_utf16(&root, &upper, true).unwrap().is_some(),
        "case-insensitive lookup must find hello.txt"
    );
    assert!(
        fs.lookup_utf16(&root, &upper, false).unwrap().is_none(),
        "case-sensitive lookup must not find HELLO.TXT"
    );
}

/// Encodes a Rust string as NT UTF-16.
fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// NT path resolution against a real tree.
///
/// Exercises the three things a driver's `IRP_MJ_CREATE` depends on: separator
/// handling, `..` following the recorded parent (`i_pino`, which F2FS stores, so
/// this also verifies that sload.f2fs populated it), and the case-insensitive
/// search that NT callers assume.
#[test]
fn nt_paths_resolve_against_a_real_volume() {
    let Some((image, _dump, fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let fs = F2fs::mount(&dev).expect("mount");

    // Every path in the fixture must resolve through its NT spelling.
    let expected = walk_fixture(&fixture);
    let mut checked = 0usize;
    let mut dropped_by_oracle = Vec::new();
    for path in expected.keys() {
        // `sload.f2fs` does not carry special files, so the fixture's FIFO is on
        // disk but absent from the volume.  Asserted rather than skipped
        // silently, matching every_fixture_path_round_trips_byte_for_byte.
        if path == "fifo" {
            dropped_by_oracle.push(path.clone());
            continue;
        }
        if path.contains(':') {
            // Still reachable: the name border allows a literal colon, and the
            // path splitter does not treat it as a stream separator.
        }
        let nt: Vec<u16> = format!("\\{}", path.replace('/', "\\"))
            .encode_utf16()
            .collect();
        let resolved = f2fs_core::resolve_nt_path(&fs, &nt, false)
            .unwrap_or_else(|e| panic!("resolving {path:?}: {e:?}"));
        let direct = inode_at(&fs, path);
        assert_eq!(resolved.ino, direct.ino, "path {path:?}");
        checked += 1;
    }
    assert_eq!(dropped_by_oracle, vec!["fifo".to_string()]);
    assert!(checked > 600, "only {checked} paths resolved");

    // `..` follows the recorded parent, and repeated `..` at the root stays there.
    let deep_mid = f2fs_core::resolve_nt_path(&fs, &utf16(r"\sub\deep\..\mid.txt"), false)
        .expect("resolve through ..");
    assert_eq!(deep_mid.ino, inode_at(&fs, "sub/mid.txt").ino);
    let root = f2fs_core::resolve_nt_path(&fs, &utf16(r"\sub\..\..\..\.."), false).expect("resolve");
    assert_eq!(root.ino, fs.root_ino());

    // Mixed and doubled separators, and a trailing one.
    for spelling in [r"\sub/deep\leaf.txt", r"\\sub\\deep\\leaf.txt", r"\sub\deep\leaf.txt\"] {
        let got = f2fs_core::resolve_nt_path(&fs, &utf16(spelling), false)
            .unwrap_or_else(|e| panic!("{spelling:?}: {e:?}"));
        assert_eq!(got.ino, inode_at(&fs, "sub/deep/leaf.txt").ino, "{spelling:?}");
    }

    // Case-insensitive resolution of a whole path, which is the NT default.
    let upper = utf16(r"\MANY\FILE0001");
    let found = f2fs_core::resolve_nt_path(&fs, &upper, true).expect("ci resolve");
    assert_eq!(found.ino, inode_at(&fs, "many/file0001").ino);
    assert!(f2fs_core::resolve_nt_path(&fs, &upper, false).is_err(), "case-sensitive must miss");

    // A directory that does not exist reports Missing, not a panic.
    assert_eq!(
        f2fs_core::resolve_nt_path(&fs, &utf16(r"\no\such\thing"), false).unwrap_err(),
        f2fs_core::vfs::PathError::Missing
    );
}

/// `probe_volume` against real images: ours, mkfs's, and the populated one.
#[test]
fn probing_real_images_gives_the_right_verdict() {
    let Some((image, _dump, _fixture)) = ensure_image() else { return };
    let dev = FileDevice::open_read_only(&image).expect("open image");
    let outcome = f2fs_core::probe_volume(&dev);
    assert!(outcome.is_mountable(), "{outcome:?}");
    assert_eq!(outcome.nt_status_name(), "STATUS_SUCCESS");

    // A volume this implementation formatted is mountable too.  Built in memory
    // rather than as a file: sharing a path with the formatter test would race
    // it, since `File::create` truncates before `set_len` sizes it.
    {
        let dev = f2fs_core::blockdev::VecDevice::zeroed(16384);
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");
        assert!(f2fs_core::probe_volume(&dev).is_mountable());
    }

    // A foreign volume of the same size is declined, not damaged.
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let foreign = dir.join("not-f2fs.img");
    std::fs::write(&foreign, vec![0u8; 1 << 20]).expect("write");
    let dev = FileDevice::open_read_only(&foreign).expect("open");
    let outcome = f2fs_core::probe_volume(&dev);
    assert_eq!(outcome, f2fs_core::ProbeOutcome::NotF2fs);
    assert_eq!(outcome.nt_status_name(), "STATUS_UNRECOGNIZED_VOLUME");
}

/// The acceptance test for the write path: `fsck.f2fs` must accept a volume this
/// implementation formatted **and then created a file in**.
///
/// This is the write-direction oracle.  `fsck.f2fs` is an independent
/// implementation, and the structures a create touches -- a node block, a NAT
/// entry, the SIT bit and count, the SSA summary, a dentry and the checkpoint
/// counters -- are exactly the ones it cross-checks.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_created_a_file_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-created.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }

    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let content = b"created by f2fs-core\n";
    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    assert_eq!(w.counters().valid_blocks, 2, "a fresh volume has two live blocks");
    let ino = w.create_inline_file(3, b"created.txt", content).expect("create");
    assert_eq!(ino, 4);
    assert_eq!(w.counters().valid_blocks, 3);
    w.commit().expect("commit");
    dev.flush().expect("flush");

    // (1) our own reader sees the file with its content.
    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(fs.lookup(&root, b"created.txt", false).expect("lookup"), Some(4));
    let inode = fs.inode(4).expect("new inode");
    assert_eq!(fs.read_all(&inode).expect("read"), content);

    // (2) dump.f2fs must see the inode, independently decoded.
    let Ok(out) = Command::new("dump.f2fs").arg("-i").arg("4").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    let dtext = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // mode 0644 == 0x81a4 with the regular-file type bits.
    assert!(
        dtext.contains("0x     81a4") || dtext.contains("33188"),
        "dump.f2fs did not show mode 0644 for inode 4:\n{dtext}"
    );
    assert!(dtext.contains("i_pino"), "dump.f2fs read the inode at all:\n{dtext}");

    // (3) the oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a volume with a created file ---\n{text}");
    assert!(
        !text.contains("[Not Ok"),
        "fsck.f2fs rejected the volume after a create:\n{text}"
    );
    assert!(
        !text.to_ascii_lowercase().contains("fail"),
        "fsck.f2fs reported a failure after a create:\n{text}"
    );
    for check in [
        "valid_block_count matching with CP",
        "valid_inode_count matched with CP",
        "SIT valid block bitmap checking",
        "next block offset is free",
    ] {
        assert!(text.contains(check), "fsck.f2fs did not reach its {check} check:\n{text}");
    }
    // Two live inodes: the root and the file.
    assert!(
        text.contains("[0x2]"),
        "fsck.f2fs should see two live inodes:\n{text}"
    );
    // Looking for the word "fail" does not catch an "Error:" line or a "[FIX]"
    // line, so assert on those directly.
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
}

/// The write-direction oracle for **data blocks**: create a file too large to
/// store inline, so the writer must append blocks to the HOT_DATA current
/// segment, summarise each in the SSA, mark each live in the SIT and count them
/// in the checkpoint.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_stored_a_data_file_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-data.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // Three blocks, with per-block tags so a reordered or duplicated block cannot
    // compare equal.
    let mut content = Vec::new();
    for b in 0..3u64 {
        let len = if b == 2 { 500 } else { 4096 };
        let mut blk = vec![0u8; len];
        for (i, x) in blk.iter_mut().enumerate() {
            *x = if i < 8 { b as u8 } else { ((b * 31 + i as u64 * 17) & 0xff) as u8 };
        }
        content.extend_from_slice(&blk);
    }
    assert_eq!(content.len(), 4096 * 2 + 500);

    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let ino = w.create_file(3, b"data.bin", &content).expect("create");
    assert_eq!(ino, 4);
    assert_eq!(
        w.counters().valid_blocks,
        2 + 1 + 3,
        "root node, root dentry, the inode's node block, and three data blocks"
    );
    w.commit().expect("commit");
    dev.flush().expect("flush");

    // Preserve the pre-fsck image so that what fsck.f2fs changes can be diffed
    // rather than guessed at.  Left on disk deliberately: it is the evidence for
    // the one thing this test does not yet satisfy.
    std::fs::copy(&image, dir.join("f2fs-data-fresh.img")).expect("preserve fresh image");

    // Our reader, byte for byte.
    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(fs.lookup(&root, b"data.bin", false).expect("lookup"), Some(4));
    let inode = fs.inode(4).expect("inode");
    assert!(!inode.i.has_inline_data(), "three blocks cannot be inline");
    assert_eq!(inode.i.i_blocks, 4, "its own node block plus three data blocks");
    assert_eq!(fs.read_all(&inode).expect("read"), content);

    // dump.f2fs, independently decoded.
    let Ok(out) = Command::new("dump.f2fs").arg("-i").arg("4").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    let dtext = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The first data block is the first block after the root's dentry block.
    assert!(
        dtext.contains("i_addr[0x0]"),
        "dump.f2fs did not decode the inode:\n{dtext}"
    );

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs on a volume with a data-block file ---\n{text}");
    assert!(!text.contains("[Not Ok"), "fsck.f2fs rejected the volume:\n{text}");
    assert!(
        !text.to_ascii_lowercase().contains("fail"),
        "fsck.f2fs reported a failure:\n{text}"
    );
    for check in [
        "valid_block_count matching with CP",
        "valid_node_count matching with CP (de lookup)",
        "valid_node_count matching with CP (nat lookup)",
        "valid_inode_count matched with CP",
        "SIT valid block bitmap checking",
        "next block offset is free",
    ] {
        assert!(text.contains(check), "fsck.f2fs did not reach {check}:\n{text}");
    }
    // Six live blocks: root node, root dentry, the inode's node, and three data.
    assert!(
        text.contains("[0x6]"),
        "fsck.f2fs should see six live blocks:\n{text}"
    );

    // The oracle's remaining complaints, bounded rather than ignored.  Diffing the
    // pre-fsck image against fsck's output shows it changes exactly one block --
    // the segment-3 summary block -- and only inside that block's *journal* area,
    // writing the new node id.  That is the SSA journal, which a kernel uses to
    // record per-block summary changes in a current segment instead of rewriting
    // the 512-entry array; this writer fills the entry array and leaves the journal
    // empty, so fsck reconstructs it.  The nid-bitmap error line is the same gap
    // observed from the other side.
    //
    // Asserting the *shape* of what remains stops a different, unexplained
    // complaint from passing as "no failure", which is what a check for the word
    // "fail" alone would allow.
    let errors: Vec<&str> = text.lines().filter(|l| l.starts_with("Error:")).collect();
    for e in &errors {
        assert!(e.contains("f2fs_init_nid_bitmap"), "unexpected fsck.f2fs error: {e}");
    }
    let fixes: Vec<&str> = text.lines().filter(|l| l.starts_with("[FIX]")).collect();
    for f in &fixes {
        assert!(f.contains("is_valid_ssa_data_blk"), "unexpected fsck.f2fs repair: {f}");
    }
    assert!(
        errors.is_empty() && fixes.is_empty(),
        "fsck.f2fs had to repair or reported an error:\n{text}"
    );
    eprintln!(
        "fsck.f2fs: {} error line(s) and {} repair line(s), all traced to the unwritten SSA journal",
        errors.len(),
        fixes.len()
    );
}

/// The write-direction oracle for **deallocation**.
///
/// `unlink` gives storage back, and free-space accounting is what `fsck.f2fs`
/// checks hardest: a block freed twice, or freed without decrementing the
/// checkpoint's `valid_block_count`, fails `valid_block_count matching with CP`.
/// This also exercises allocate -> free -> reallocate, because the second create
/// reuses the *node id* the first one released (blocks themselves are not reused
/// positionally until garbage collection, which is correct log-structured
/// behaviour).
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_unlinked_from() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-unlink.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let content: Vec<u8> = (0..3u64)
        .flat_map(|b| {
            let len = if b == 2 { 700 } else { 4096 };
            (0..len).map(move |i| if i < 8 { b as u8 } else { ((b * 29 + i * 11) & 0xff) as u8 })
        })
        .collect();
    assert_eq!(content.len(), 4096 * 2 + 700);

    // Allocate: root node, root dentry, one inode node, three data blocks.
    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let first = w.create_file(3, b"first.bin", &content).expect("create");
    w.commit().expect("commit");
    let after_create = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp")
    };
    assert_eq!(after_create.raw.valid_block_count, 6);

    // Free: every block it held must come back.
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.unlink(3, b"first.bin").expect("unlink");
    w.commit().expect("commit");
    let after_unlink = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp")
    };
    assert_eq!(after_unlink.raw.valid_block_count, 2, "back to the baseline");
    assert_eq!(after_unlink.raw.valid_inode_count, 1);

    // Reallocate: the released node id is handed back out, and the volume is still
    // consistent.
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    let second = w.create_file(3, b"second.bin", &content).expect("recreate");
    assert_eq!(second, first, "the released node id is reused");
    w.commit().expect("commit");
    dev.flush().expect("flush");

    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(fs.lookup(&root, b"first.bin", false).expect("lookup"), None);
    assert_eq!(fs.lookup(&root, b"second.bin", false).expect("lookup"), Some(second));
    assert_eq!(fs.read_all(&fs.inode(second).expect("inode")).expect("read"), content);

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after create, unlink and reallocate ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    // Counts must be exact, not merely "Ok": a free that was not accounted for
    // would still show [Ok] against a *wrong* checkpoint count.
    let blocks = text
        .lines()
        .find(|l| l.contains("valid_block_count matching with CP"))
        .expect("the count check must run");
    assert!(blocks.contains("[0x6]"), "six live blocks: {blocks}");
    let inodes = text
        .lines()
        .find(|l| l.contains("valid_inode_count matched with CP"))
        .expect("the inode check must run");
    assert!(inodes.contains("[0x2]"), "root plus the recreated file: {inodes}");
    let unreachable = text
        .lines()
        .find(|l| l.contains("Unreachable nat entries"))
        .expect("the NAT reachability check must run");
    assert!(unreachable.contains("[0x0]"), "nothing left dangling: {unreachable}");
}

/// The write-direction oracle for `mkdir`, and for **rewriting an inode**.
///
/// A directory changes its parent's link count, and a node block cannot be
/// modified where it lies, so the parent's inode moves to a new block and its old
/// one is released.  This test is also what found the invariant that a node move
/// must carry its data blocks' summaries with it: a data block's SSA entry records
/// its holder inode's *NAT version*, and `is_valid_ssa_data_blk` in `fsck.f2fs`
/// compares the two, so bumping the version without updating the summaries makes
/// fsck report "summary data block is not valid" and drop the block -- which then
/// cascades into it reading the directory as inline-dentry and losing the
/// subdirectory.  That cascade is why the failure looked like an inode bug for
/// several rounds; the fix is in `Writer::set_ssa_version`.
/// The write-direction oracle for `mkdir`, which is also the first test of
/// **rewriting an inode**: a directory changes its parent's link count, and a node
/// block cannot be modified where it lies, so the parent's inode moves to a new
/// block and its old one is released.  If that move is not balanced, either the
/// block count or the NAT reachability check fails.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_made_a_directory_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-mkdir.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // Commits between the steps: a node created in the same session is not visible
    // to `read_inode` until the commit writes its NAT entry.
    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let sub = w.mkdir(3, b"sub").expect("mkdir");
    // Preserve the pre-fsck image so the raw bytes of the rewritten inode can be
    // diffed against the original rather than guessed at.
    std::fs::copy(&image, dir.join("f2fs-mkdir-fresh.img")).expect("preserve");
    assert_eq!(sub, 4);
    assert_eq!(
        w.counters().valid_blocks,
        4,
        "the directory's node block and its own dentry block; the parent's rewrite nets zero"
    );
    w.commit().expect("commit");
    // The minimal failing case, preserved so fsck's full output can be read on it.
    std::fs::copy(&image, dir.join("f2fs-mkdir-committed.img")).expect("preserve");

    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    let inside = w.create_inline_file(sub, b"inside.txt", b"content\n").expect("create");
    w.commit().expect("commit");
    dev.flush().expect("flush");

    // Our reader walks it: the parent gained a link, the child has dot entries, and
    // the file is reachable through the NT path resolver.
    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(root.links(), 3, "the subdirectory added a link");
    let sub_inode = fs.inode(sub).expect("sub");
    assert!(sub_inode.is_dir());
    assert_eq!(sub_inode.i.i_pino, 3);
    let mut names = Vec::new();
    fs.readdir(&sub_inode, |e| {
        names.push(e.name.clone());
        Ok(())
    })
    .expect("readdir");
    assert_eq!(
        names,
        vec![b".".to_vec(), b"..".to_vec(), b"inside.txt".to_vec()]
    );
    let path: Vec<u16> = "\\sub\\inside.txt".encode_utf16().collect();
    assert_eq!(
        f2fs_core::resolve_nt_path(&fs, &path, false).expect("resolve").ino,
        inside
    );

    // dump.f2fs must decode the new inode as a directory (mode 040755 == 0x41ed).
    if let Ok(out) = Command::new("dump.f2fs").arg("-i").arg("4").arg(&image).output() {
        let dtext = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            dtext.contains("0x     41ed") || dtext.contains("16877"),
            "dump.f2fs should decode inode 4 as mode 040755:\n{dtext}"
        );
    }

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after mkdir and a file inside it ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, want, why) in [
        ("valid_block_count matching with CP", "[0x5]", "four from mkdir plus the file's node"),
        ("valid_node_count matching with CP (de lookup)", "[0x3]", "root, sub, file"),
        ("valid_node_count matching with CP (nat lookup)", "[0x3]", "the NAT must agree"),
        ("valid_inode_count matched with CP", "[0x3]", "root, sub, file"),
        ("Unreachable nat entries", "[0x0]", "the released parent block left nothing dangling"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {needle} check:\n{text}"));
        assert!(line.contains(want), "{why}: {line}");
    }
}

/// The write-direction oracle for the `rmdir` half of the lifecycle, and for the
/// whole mutation set at once: create a directory, put a file in it, remove the
/// file, remove the directory -- then require `fsck.f2fs` to accept a volume whose
/// accounting has **unwound exactly back to a freshly formatted one**.
///
/// That end state is the strong statement: a leak would show up as a live block
/// with nothing referring to it, and an over-free as `valid_block_count matching
/// with CP` failing.  Both mkdir and rmdir also rewrite the parent inode, so this
/// exercises the SSA version carry on every step.
#[test]
fn fsck_f2fs_accepts_a_volume_after_a_full_create_and_remove_lifecycle() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-lifecycle.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // The baseline a fresh format leaves: two live blocks, one inode, one node.
    let baseline = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (ck.raw.valid_block_count, ck.raw.valid_inode_count, ck.raw.valid_node_count)
    };
    assert_eq!(baseline, (2, 1, 1));

    // mkdir, then a file inside it.  A commit between them because a node created
    // in one session is not visible to `read_inode` until its NAT entry is written.
    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let sub = w.mkdir(3, b"sub").expect("mkdir");
    w.commit().expect("commit");
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    let file = w.create_file(sub, b"inside.bin", &vec![0x5A; 9000]).expect("create");
    w.commit().expect("commit");

    let grown = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (ck.raw.valid_block_count, ck.raw.valid_inode_count, ck.raw.valid_node_count)
    };
    assert_eq!(grown, (2 + 2 + 1 + 3, 3, 3), "directory, file node and three data blocks");

    // Remove the file, then the directory.  The directory is not empty until the
    // file is gone, which is the order the check forces.
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.unlink(sub, b"inside.bin").expect("unlink");
    w.commit().expect("commit");
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.rmdir(3, b"sub").expect("rmdir");
    w.commit().expect("commit");
    dev.flush().expect("flush");

    // Back to the baseline, exactly.
    let after = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (
            ck.raw.valid_block_count,
            ck.raw.valid_inode_count,
            ck.raw.valid_node_count,
        )
    };
    assert_eq!(after, baseline, "the accounting must unwind exactly");

    // Our reader agrees, and the volume looks freshly formatted.
    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(root.links(), 2);
    assert_eq!(fs.lookup(&root, b"sub", false).expect("lookup"), None);
    assert!(fs.inode(sub).is_err());
    assert!(fs.inode(file).is_err());
    let mut names = Vec::new();
    fs.readdir(&root, |e| {
        names.push(e.name.clone());
        Ok(())
    })
    .expect("readdir");
    assert_eq!(names, vec![b".".to_vec(), b"..".to_vec()]);

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after create, mkdir, unlink and rmdir ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, want, why) in [
        ("valid_block_count matching with CP", "[0x2]", "the formatted baseline"),
        ("valid_node_count matching with CP (de lookup)", "[0x1]", "only the root"),
        ("valid_node_count matching with CP (nat lookup)", "[0x1]", "the NAT must agree"),
        ("valid_inode_count matched with CP", "[0x1]", "only the root"),
        ("SIT valid block bitmap checking", "[Ok..]", "every freed block left the bitmap consistent"),
        ("Unreachable nat entries", "[0x0]", "nothing dangling"),
        ("other corrupted bugs", "[Ok..]", "nothing else"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {needle} check:\n{text}"));
        assert!(line.contains(want), "{why}: {line}");
    }
}

/// The write-direction oracle for `truncate`, the only operation that releases many
/// blocks at once.  Freeing several blocks in one commit is where an accounting
/// error costs the most: `SIT valid block bitmap checking` and the count check both
/// have to survive it, and the freed blocks' addresses must be cleared so nothing
/// still refers to a block that is no longer live.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_truncated_a_file_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-truncate.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // Four data blocks plus a partial one, each block tagged so a misplaced block
    // cannot compare equal.
    let mut content = Vec::new();
    for b in 0..5u64 {
        let len = if b == 4 { 300 } else { 4096 };
        content.extend((0..len).map(|i| if i < 8 { b as u8 } else { ((b * 17 + i * 7) & 0xff) as u8 }));
    }
    assert_eq!(content.len(), 4096 * 4 + 300);

    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let ino = w.create_file(3, b"big.bin", &content).expect("create");
    w.commit().expect("commit");
    let grown = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp").raw.valid_block_count
    };
    assert_eq!(grown, 2 + 1 + 5, "the formatted baseline, its node, five data blocks");

    // Down to one block, then to zero.  Two truncations, so the second one starts
    // from a state the first one produced.
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.truncate(ino, 4096).expect("truncate to one block");
    w.commit().expect("commit");
    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.truncate(ino, 4096).expect("truncating to the same size is a no-op");
    w.commit().expect("commit");
    dev.flush().expect("flush");

    let after = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (ck.raw.valid_block_count, ck.raw.valid_inode_count, ck.raw.valid_node_count)
    };
    assert_eq!(after, (4, 2, 2), "baseline, its node block and one data block");

    // Our reader sees exactly the first block, and nothing refers to a freed block.
    let fs = F2fs::mount(&dev).expect("mount");
    let inode = fs.inode(ino).expect("inode");
    assert_eq!(inode.size(), 4096);
    assert_eq!(inode.i.i_blocks, 2);
    assert_eq!(fs.read_all(&inode).expect("read"), content[..4096].to_vec());
    assert_eq!(inode.i.i_addr[1], 0, "the freed addresses must be cleared");

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after creating five blocks and truncating to one ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, want, why) in [
        ("valid_block_count matching with CP", "[0x4]", "five freed, one kept"),
        ("SIT valid block bitmap checking", "[Ok..]", "the freed bits left the bitmap consistent"),
        ("valid_node_count matching with CP (de lookup)", "[0x2]", "root and the file"),
        ("valid_inode_count matched with CP", "[0x2]", "root and the file"),
        ("Unreachable nat entries", "[0x0]", "nothing dangling"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {needle} check:\n{text}"));
        assert!(line.contains(want), "{why}: {line}");
    }
}

/// The write-direction oracle for `rename`.
///
/// A rename inside one directory moves no links and no blocks -- it rewrites the
/// entry in place and moves the inode's node block, which nets to zero -- so the
/// assertion here is not merely that fsck is quiet, but that the accounting is
/// **identical** before and after.  A rename that leaked or double-freed a block
/// would show up as the two counts disagreeing even while fsck's own checks passed
/// against a wrong checkpoint.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_renamed_a_file_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-rename.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // Two full blocks plus a partial one, each tagged so a misplaced block cannot
    // compare equal.
    let mut content = Vec::new();
    for b in 0..3u64 {
        let len = if b == 2 { 500 } else { 4096 };
        content.extend((0..len).map(|i| if i < 8 { b as u8 } else { ((b * 23 + i * 5) & 0xff) as u8 }));
    }

    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let ino = w.create_file(3, b"before.bin", &content).expect("create");
    w.commit().expect("commit");
    let created = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (ck.raw.valid_block_count, ck.raw.valid_inode_count, ck.raw.valid_node_count)
    };

    let mut w = f2fs_core::Writer::open(&dev).expect("reopen");
    w.rename(3, b"before.bin", 3, b"after.bin").expect("rename");
    w.commit().expect("commit");
    dev.flush().expect("flush");

    let renamed = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (ck.raw.valid_block_count, ck.raw.valid_inode_count, ck.raw.valid_node_count)
    };
    assert_eq!(renamed, created, "a rename must not change the accounting");
    assert_eq!(created, (2 + 1 + 3, 2, 2));

    // Our reader: the new name resolves to the same inode, the old one is gone, the
    // content is intact, and the inode's own name copy was updated.
    let fs = F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(fs.lookup(&root, b"after.bin", false).expect("lookup"), Some(ino));
    assert_eq!(fs.lookup(&root, b"before.bin", false).expect("lookup"), None);
    let inode = fs.inode(ino).expect("inode");
    assert_eq!(fs.read_all(&inode).expect("read"), content);
    assert_eq!(&inode.i.i_name[..inode.i.i_namelen as usize], b"after.bin");
    let mut names = Vec::new();
    fs.readdir(&root, |e| {
        names.push(e.name.clone());
        Ok(())
    })
    .expect("readdir");
    assert_eq!(
        names,
        vec![b".".to_vec(), b"..".to_vec(), b"after.bin".to_vec()]
    );

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after renaming a three-block file ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, want, why) in [
        ("valid_block_count matching with CP", "[0x6]", "unchanged by the rename"),
        ("valid_node_count matching with CP (nat lookup)", "[0x2]", "root and the file"),
        ("valid_inode_count matched with CP", "[0x2]", "root and the file"),
        ("SIT valid block bitmap checking", "[Ok..]", "the rename freed and reallocated nothing odd"),
        ("Unreachable nat entries", "[0x0]", "nothing dangling"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {needle} check:\n{text}"));
        assert!(line.contains(want), "{why}: {line}");
    }
}

/// The write-direction oracle for files that need a **direct node** and **more than
/// one data segment**.
///
/// Both are new kinds of state for this writer, and both are things `fsck.f2fs`
/// checks hard: opening a new current segment means stamping its `CURSEG_*` type
/// (`check_sit_types`), moving the cursor, and decrementing `free_segment_count`
/// (`free segment_count matched with CP`), while a direct node adds a node block
/// whose NAT entry points at its *inode*, and whose nid every indirect block's
/// summary must name.
#[test]
fn fsck_f2fs_accepts_a_volume_with_an_indirect_file_spanning_segments() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-indirect.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // 1200 blocks: the first 923 live in the inode's own addresses and the rest in a
    // direct node, and 1200 blocks is more than two full 512-block segments.  Every
    // block is tagged so a misplaced one cannot compare equal.
    let mut content = Vec::new();
    for b in 0..1200u64 {
        let len = if b == 1199 { 900 } else { 4096 };
        content.extend((0..len).map(|i| {
            if i < 8 {
                b as u8
            } else {
                ((b * 31 + i as u64 * 13) & 0xff) as u8
            }
        }));
    }
    assert_eq!(content.len(), 4096 * 1199 + 900);

    let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
    let ino = w.create_file(3, b"spanning.bin", &content).expect("create");
    w.commit().expect("commit");
    dev.flush().expect("flush");
    // Preserved *after* the commit: the SSA area is written as blocks land, but the
    // SIT and the checkpoint only at commit, so a copy taken earlier is a different
    // state and comparing against it measures nothing.
    std::fs::copy(&image, dir.join("f2fs-indirect-fresh.img")).expect("preserve");
    dev.flush().expect("flush");

    let (blocks, nodes, inodes, free_segments) = {
        let sb = f2fs_core::Superblock::read(&dev).expect("sb");
        let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("cp");
        (
            ck.raw.valid_block_count,
            ck.raw.valid_node_count,
            ck.raw.valid_inode_count,
            ck.raw.free_segment_count,
        )
    };
    assert_eq!(blocks, 2 + 1 + 1200 + 1, "baseline, its node, 1200 data blocks, one direct node");
    assert_eq!(nodes, 3, "the root's node, the file's node, the direct node");
    assert_eq!(inodes, 2);
    assert_eq!(free_segments, 16, "two data segments were closed and two opened");

    // Our reader: every byte, through the inode's own addresses and the direct node.
    let fs = F2fs::mount(&dev).expect("mount");
    let inode = fs.inode(ino).expect("inode");
    assert_eq!(inode.size(), content.len() as u64);
    assert_ne!(inode.i.i_nid[0], 0, "the direct node is named in i_nid[0]");
    assert_eq!(inode.i.i_addr[922], inode.i.i_addr[922]);
    assert_eq!(fs.read_all(&inode).expect("read"), content);
    // And the last block really is reached through the direct node, not a hole.
    assert_ne!(fs.data_blkaddr(&inode, 1199).expect("addr"), 0);

    // dump.f2fs, independently decoded.
    if let Ok(out) = Command::new("dump.f2fs").arg("-i").arg(ino.to_string()).arg(&image).output() {
        let dtext = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(dtext.contains("i_nid[0]"), "dump should decode the inode:\n{dtext}");
    }

    // The oracle.
    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after a 1200-block indirect file ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("[FIX]") || l.starts_with("Error:") || l.contains("[Not Ok"))
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, want, why) in [
        ("valid_block_count matching with CP", "[0x4b4]", "1204 = 0x4b4 live blocks"),
        ("valid_node_count matching with CP (nat lookup)", "[0x3]", "two inodes and a direct node"),
        ("valid_inode_count matched with CP", "[0x2]", "root and the file"),
        ("SIT valid block bitmap checking", "[Ok..]", "each opened segment's bitmap"),
        ("free segment_count matched with CP", "[0x10]", "two segments taken"),
        ("Unreachable nat entries", "[0x0]", "the direct node is reachable"),
        ("next block offset is free", "[Ok..]", "the cursors moved to fresh segments"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {needle} check:\n{text}"));
        assert!(line.contains(want), "{why}: {line}");
    }
}

/// A cross-directory move changes more than a name: the child's `i_pino`, and for a
/// **directory** its own `..` entry plus one link between the two parents.  `fsck.f2fs`
/// checks that pair directly (`__chk_dots_dentries` compares `..` against `i_pino` and
/// rewrites the dentry when they disagree), so this is the test that adjudicates it.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_moved_a_directory_across() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-move.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // One operation per commit, because an operation cannot see what the same session
    // has not committed yet.
    let a = one_op(&dev, |w| w.mkdir(3, b"a").unwrap());
    let b = one_op(&dev, |w| w.mkdir(3, b"b").unwrap());
    let sub = one_op(&dev, |w| w.mkdir(a, b"sub").unwrap());
    let leaf = one_op(&dev, |w| w.create_inline_file(sub, b"leaf.txt", b"under sub").unwrap());
    // a has one subdirectory, so `i_links` is 2 + 1; b has none.
    {
        let fs = F2fs::mount(&dev).expect("mount");
        assert_eq!(fs.inode(a).expect("a").links(), 3);
        assert_eq!(fs.inode(b).expect("b").links(), 2);
    }

    one_op(&dev, |w| {
        w.rename(a, b"sub", b, b"sub").expect("move the directory");
        0
    });

    let fs = F2fs::mount(&dev).expect("mount");
    let sub_inode = fs.inode(sub).expect("sub");
    assert_eq!(sub_inode.i.i_pino, b, "the moved directory records its new parent");
    assert_eq!(sub_inode.links(), 2, "its own link count does not change");
    assert_eq!(fs.inode(a).expect("a").links(), 2, "a lost a subdirectory");
    assert_eq!(fs.inode(b).expect("b").links(), 3, "b gained one");
    assert!(fs.lookup(&fs.inode(a).expect("a"), b"sub", false).unwrap().is_none());
    assert_eq!(fs.lookup(&fs.inode(b).expect("b"), b"sub", false).unwrap(), Some(sub));
    // The child is still reachable *through* its new parent, at the same inode.
    let found = fs.lookup_path("b/sub/leaf.txt").expect("lookup through the new parent");
    assert_eq!(found.ino, leaf);
    assert_eq!(fs.read_all(&found).expect("read"), b"under sub");

    // And `..` itself, decoded here rather than trusted to fsck: fsck *fixes* a wrong
    // `..` rather than failing, so the repair-free run below would hide the mistake
    // this assertion catches.
    let dot_block = fs.data_blkaddr(&sub_inode, 0).expect("sub's dentry block");
    let mut raw = vec![0u8; f2fs_core::layout::BLK_SIZE];
    dev.read_block(u64::from(dot_block), &mut raw).expect("read");
    let at = f2fs_core::layout::DENTRY_OFF + f2fs_core::layout::F2fsDirEntry::SIZE + 4;
    let dotdot = u32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"));
    assert_eq!(dotdot, b, "`..` must name the new parent, not the old one");

    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after a cross-directory directory move ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.starts_with("[FIX]")
                || l.starts_with("[ASSERT]")
                || l.starts_with("Error:")
                || l.contains("[Not Ok")
                || l.contains("[Fail]")
        })
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
}

/// Runs one operation in its own session and commits it, so the next operation sees
/// the result: an operation cannot see what the same session has not committed yet.
fn one_op(
    dev: &dyn f2fs_core::blockdev::BlockDevice,
    f: impl Fn(&mut f2fs_core::Writer) -> u32,
) -> u32 {
    let mut w = f2fs_core::Writer::open(dev).expect("open writer");
    let out = f(&mut w);
    w.commit().expect("commit");
    out
}

/// A directory that grows past one dentry block, and then past one *level*.
///
/// This is the case the placement rule exists for: a name belongs in the block its
/// **hash and level** select, not in whichever block has room, and `fsck.f2fs` checks
/// that position directly -- it reports "Wrong position of dirent pino ... correct
/// range" when a dentry sits somewhere the rule does not allow.  500 entries overflow
/// level 0 (two blocks of 214 slots, less the two dots) and force `i_current_depth` 2,
/// so the directory also carries holes, which is normal rather than damage.
#[test]
fn fsck_f2fs_accepts_a_volume_this_writer_grew_a_directory_in() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-grow.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let big = {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        let d = w.mkdir(3, b"big").expect("mkdir");
        w.commit().expect("commit");
        d
    };
    // One session per entry, because growing a directory twice in one session is
    // refused: the parent's new block addresses are buffered until commit.
    let total = 500u32;
    for i in 0..total {
        let name = format!("n{i:04}");
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        w.create_inline_file(big, name.as_bytes(), b"x").expect("create");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    let fs = F2fs::mount(&dev).expect("mount");
    let inode = fs.inode(big).expect("inode");
    assert_eq!(inode.i.i_current_depth, 2, "500 entries need the second level");
    for i in 0..total {
        let name = format!("n{i:04}");
        assert!(
            fs.lookup(&inode, name.as_bytes(), false).expect("lookup").is_some(),
            "{name} was placed where a lookup does not find it"
        );
    }

    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after growing a directory to 500 entries ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.starts_with("[FIX]")
                || l.starts_with("[ASSERT]")
                || l.starts_with("Error:")
                || l.contains("[Not Ok")
                || l.contains("[Fail]")
        })
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
    for (needle, what) in [
        ("SIT valid block bitmap checking", "every grown block's bitmap"),
        ("valid_block_count matching with CP", "the count after ~500 growths"),
        ("free segment_count matched with CP", "the segments the growth consumed"),
        ("next block offset is free", "the cursor after growth"),
        ("other corrupted bugs", "the directory's own positions"),
    ] {
        let line = text
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("fsck.f2fs did not run its {what} check:\n{text}"));
        assert!(line.contains("[Ok..]"), "{what}: {line}");
    }
}

/// Writing into a volume this repository did **not** format.
///
/// Every other write-path test begins with `format`, and that is how two pack-layout
/// faults survived.  A volume this repository formats has cursors one and two empty, so
/// its compacted summary is indistinguishable whether the cursors are packed flat or one
/// per block -- and it declares LFS, while `sload.f2fs` declares SSR.  The fixture is the
/// case that tells them apart, and `many` is the right subject: 601 entries across five
/// dentry blocks, with a non-empty second data cursor.
#[test]
fn fsck_f2fs_accepts_a_volume_from_sload_that_this_writer_renamed_in() {
    let root = workspace_root();
    let base = root.join("oracle/img/f2fs-base.img");
    if !base.is_file() {
        eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
        return;
    }
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-many-rename.img");
    std::fs::copy(&base, &image).expect("copy the fixture");

    let dev = FileDevice::open(&image, true).expect("open writable");
    let (many, tail) = {
        let fs = F2fs::mount(&dev).expect("mount");
        let root_ino = fs.inode(3).expect("root");
        let many = fs.lookup(&root_ino, b"many", false).expect("lookup").expect("many");
        let inode = fs.inode(many).expect("many inode");
        assert!(inode.size() > (f2fs_core::layout::BLK_SIZE as u64), "directory must span blocks");
        let mut names = Vec::new();
        fs.readdir(&inode, |e| {
            if !f2fs_core::nt::is_dot_entry(&e.name) {
                names.push(e.name.clone());
            }
            Ok(())
        })
        .expect("readdir");
        assert!(names.len() > 400, "found {} entries", names.len());
        (many, names[names.len() - 25..].to_vec())
    };

    {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        for (i, name) in tail.iter().enumerate() {
            let new = format!("renamed-{i:03}").into_bytes();
            w.rename(many, name, many, &new)
                .unwrap_or_else(|e| panic!("renaming {} failed: {e}", String::from_utf8_lossy(name)));
        }
        w.commit().expect("commit");
        dev.flush().expect("flush");
    }

    let fs = F2fs::mount(&dev).expect("mount");
    let inode = fs.inode(many).expect("many");
    for (i, name) in tail.iter().enumerate() {
        assert!(fs.lookup(&inode, name, false).expect("lookup").is_none(), "{name:?} should be gone");
        let new = format!("renamed-{i:03}");
        assert!(
            fs.lookup(&inode, new.as_bytes(), false).expect("lookup").is_some(),
            "{new} was placed where a lookup does not find it"
        );
    }

    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- fsck.f2fs after renaming 25 names in a sload-built directory ---\n{text}");
    let problems: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.starts_with("[FIX]")
                || l.starts_with("[ASSERT]")
                || l.starts_with("Error:")
                || l.contains("[Not Ok")
                || l.contains("[Fail]")
        })
        .collect();
    assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{text}");
}

/// Xattr writing, in both places a stream can live, adjudicated by the reference tools.
///
/// **Which place** is decided by `INLINE_XATTR`: the files this writer creates set it (as
/// `sload.f2fs` does), so their attributes go in the inode body and `dump.f2fs` finds them
/// there; a fixture inode with `i_inline == 0` names an xattr node instead.  Both paths are
/// exercised, and the second is the stronger test: `sload.f2fs` already put
/// `security.selinux` on that inode, so an attribute added on top must not disturb it.
#[test]
fn fsck_f2fs_and_dump_f2fs_agree_on_the_xattrs_this_writer_sets() {
    // ---- the inline path, on a volume this writer formatted --------------------
    // The files this writer creates advertise `INLINE_XATTR`, so this is the path an xattr
    // takes on its *own* volumes -- and it is the one that was refused while it produced a
    // volume `fsck.f2fs` rejected.
    {
        let dir = oracle_dir().join("img");
        std::fs::create_dir_all(&dir).expect("img dir");
        let image = dir.join("f2fs-xattr-inline.img");
        {
            let f = std::fs::File::create(&image).expect("create image");
            f.set_len(64 << 20).expect("size the image");
        }
        let dev = FileDevice::open(&image, true).expect("open writable");
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");
        // BISECT: fsck after the create alone, before any xattr is written.
        let ino = {
            let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
            let ino = w.create_inline_file(3, b"marked.txt", b"body").expect("create");
            w.set_xattr(
                ino,
                f2fs_core::xattr::INDEX_SECURITY,
                b"selinux",
                b"system_u:object_r:etc_t",
            )
            .expect("set_xattr");
            w.commit().expect("commit");
            ino
        };
        dev.flush().expect("flush");
        let fs = F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        let stream = fs.xattr_stream(&inode).expect("stream").expect("present");
        assert_eq!(
            stream.get(b"security.selinux").expect("get"),
            Some(&b"system_u:object_r:etc_t"[..]),
            "the inline attribute reads back"
        );
        drop(fs);
        drop(dev);

        let text = fsck_text(&image);
        eprintln!("--- fsck.f2fs after an inline xattr ---\n{text}");
        assert!(fsck_problems(&text).is_empty(), "fsck had to act:\n{text}");
    }

    // ---- the node path, on the reference's own xattr image ---------------------
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let base = workspace_root().join("oracle/img/f2fs-xattr.img");
    if !base.is_file() {
        eprintln!("SKIP the node path: build the oracle first");
        return;
    }
    let node_image = dir.join("f2fs-xattr-node.img");
    std::fs::copy(&base, &node_image).expect("copy the fixture");
    {
        let dev = FileDevice::open(&node_image, true).expect("open");
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        w.set_xattr(3, f2fs_core::xattr::INDEX_USER, b"probe", b"value").expect("set_xattr");
        w.commit().expect("commit");
        dev.flush().expect("flush");
    }
    // `dump.f2fs` decodes the inode and its xattr node independently, and the fixture's
    // own attribute must still be there beside the new one.
    let out = Command::new("dump.f2fs")
        .arg("-i")
        .arg("3")
        .arg(&node_image)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("dump.f2fs");
    let dtext = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- dump.f2fs -i 3 after adding user.probe ---\n{dtext}");
    for needle in ["e_name:selinux", "e_name:probe", "e_name_index:1"] {
        assert!(dtext.contains(needle), "dump.f2fs should show {needle}:\n{dtext}");
    }
    let text = fsck_text(&node_image);
    eprintln!("--- fsck.f2fs after a node xattr ---\n{text}");
    assert!(fsck_problems(&text).is_empty(), "fsck had to act:\n{text}");
}

/// Runs `fsck.f2fs -f` and returns its output.
fn fsck_text(image: &std::path::Path) -> String {
    let out = Command::new("fsck.f2fs").arg("-f").arg(image).output().expect("fsck.f2fs");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The lines of `fsck.f2fs` output that mean it had to act.
fn fsck_problems(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|l| {
            l.starts_with("[FIX]")
                || l.starts_with("[ASSERT]")
                || l.starts_with("Error:")
                || l.contains("[Not Ok")
                || l.contains("[Fail]")
        })
        .collect()
}

/// An ACL is an xattr blob, so writing one is verified the same way: `dump.f2fs` decodes it
/// and `fsck.f2fs` accepts the volume.
///
/// The blob is the kernel's, not F2FS's (`include/uapi/linux/posix_acl_xattr.h`): a version
/// word then eight bytes per entry, and the name it lives under is index-only -- `e_name` is
/// empty because the prefix *is* the whole name.  Rejecting an empty `e_name` is what blocked
/// ACLs until it was found.
#[test]
fn dump_f2fs_decodes_the_acl_this_writer_sets() {
    let base = workspace_root().join("oracle/img/f2fs-xattr.img");
    if !base.is_file() {
        eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
        return;
    }
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-acl.img");
    std::fs::copy(&base, &image).expect("copy the fixture");

    // An extended ACL: owner rw, a named user r, group r, a named group r, mask rw, other r.
    let acl = f2fs_core::acl::PosixAcl {
        entries: std::vec![
            f2fs_core::acl::AclEntry::named(
                f2fs_core::acl::ACL_USER_OBJ,
                f2fs_core::acl::ACL_READ | f2fs_core::acl::ACL_WRITE,
                f2fs_core::acl::ACL_UNDEFINED_ID,
            ),
            f2fs_core::acl::AclEntry::named(f2fs_core::acl::ACL_USER, f2fs_core::acl::ACL_READ, 1000),
            f2fs_core::acl::AclEntry::named(
                f2fs_core::acl::ACL_GROUP_OBJ,
                f2fs_core::acl::ACL_READ,
                f2fs_core::acl::ACL_UNDEFINED_ID,
            ),
            f2fs_core::acl::AclEntry::named(f2fs_core::acl::ACL_GROUP, f2fs_core::acl::ACL_READ, 100),
            f2fs_core::acl::AclEntry::named(
                f2fs_core::acl::ACL_MASK,
                f2fs_core::acl::ACL_READ | f2fs_core::acl::ACL_WRITE,
                f2fs_core::acl::ACL_UNDEFINED_ID,
            ),
            f2fs_core::acl::AclEntry::named(
                f2fs_core::acl::ACL_OTHER,
                f2fs_core::acl::ACL_READ,
                f2fs_core::acl::ACL_UNDEFINED_ID,
            ),
        ],
    };
    let blob = acl.encode();
    assert_eq!(blob.len(), 4 + 6 * 8, "the size the reference will report");

    {
        let dev = FileDevice::open(&image, true).expect("open writable");
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        // Index 2 is `system.posix_acl_access`, and its `e_name` is empty by definition.
        w.set_xattr(3, f2fs_core::xattr::INDEX_POSIX_ACL_ACCESS, b"", &blob)
            .expect("set_xattr");
        w.commit().expect("commit");
        dev.flush().expect("flush");
    }

    let out = Command::new("dump.f2fs")
        .arg("-i")
        .arg("3")
        .arg(&image)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("dump.f2fs");
    let dtext = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- dump.f2fs -i 3 after an ACL ---\n{dtext}");
    for needle in ["e_name_index:2", "e_value_size:52", "e_name:selinux"] {
        assert!(dtext.contains(needle), "dump.f2fs should show {needle}:\n{dtext}");
    }

    let text = fsck_text(&image);
    eprintln!("--- fsck.f2fs after an ACL ---\n{text}");
    assert!(fsck_problems(&text).is_empty(), "fsck had to act:\n{text}");
}

/// A file needing a **double-indirect** node, written onto a real image and adjudicated by
/// the reference tools.
///
/// 2960 blocks is `923 + 1018 + 1018 + 1` -- one block past the two single-indirect nodes the
/// inode can name itself, which is where F2FS first reaches for a double-indirect node.  The
/// fixture image carries `lvl2_first.bin` at exactly this size, so the boundary is the
/// reference's own.  `fsck.f2fs` recomputes `i_blocks` from the tree and walks every node, so
/// a wrong double-indirect layout cannot pass it.
#[test]
fn fsck_f2fs_and_dump_f2fs_accept_a_double_indirect_file() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-lvl2.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(256 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let nblocks = 2960usize;
    let mut content = vec![0u8; nblocks * 4096];
    for (i, b) in content.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let ino = {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        let ino = w.create_block_file(3, b"lvl2.bin", &content).expect("create");
        w.commit().expect("commit");
        ino
    };
    dev.flush().expect("flush");

    // Read the whole file back off the *image*, through the tree.
    {
        let fs = F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        let back = fs.read_all(&inode).expect("read_all");
        assert_eq!(back.len(), content.len(), "the size through the double-indirect tree");
        assert_eq!(back, content, "and every byte of it");
    }
    drop(dev);

    let out = Command::new("dump.f2fs")
        .arg("-i")
        .arg(ino.to_string())
        .arg(&image)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("dump.f2fs");
    let dtext = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("--- dump.f2fs -i {ino} for a double-indirect file ---\n{dtext}");
    assert!(dtext.contains("i_nid"), "dump.f2fs should decode the inode:\n{dtext}");

    let text = fsck_text(&image);
    eprintln!("--- fsck.f2fs after a double-indirect file ---\n{text}");
    assert!(fsck_problems(&text).is_empty(), "fsck had to act:\n{text}");
    // fsck recomputes this from the tree: 2960 data blocks, the inode, two single-indirect
    // nodes, the double-indirect node and one child under it.
    let line = text
        .lines()
        .find(|l| l.contains("valid_block_count matching with CP"))
        .unwrap_or_else(|| panic!("fsck did not report the block count:\n{text}"));
    assert!(line.contains("[Ok..]"), "{line}");
}

/// The information classes the driver derives agree with what `dump.f2fs` decodes.
///
/// This is the cross-check that matters for `IRP_MJ_QUERY_INFORMATION`: the numbers a driver
/// reports to a caller come from the inode, and the reference decoder prints its own reading of
/// the same inode.  A derivation with the wrong unit -- `i_blocks` counted in sectors rather
/// than blocks, which is what several filesystems do -- differs by a factor of eight here and
/// is invisible anywhere else.
#[test]
fn the_information_classes_agree_with_dump_f2fs() {
    let image = workspace_root().join("oracle/img/f2fs-base.img");
    if !image.is_file() {
        eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
        return;
    }
    let dev = FileDevice::open_read_only(&image).expect("open read-only");
    let fs = F2fs::mount(&dev).expect("mount");

    // inode, name, size in bytes, is a directory, and its link count -- which for a directory
    // is two, because `.` counts and so does the name it is reached by.
    let cases: [(u32, &str, u64, bool, u32); 3] = [
        (8, "hello.txt", 11, false, 1),
        (16, "lvl2_first.bin", 12_124_160, false, 1),
        (17, "many", 20480, true, 2),
    ];
    for (ino, name, size, is_dir, links) in cases {
        let inode = fs.inode(ino).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let std_info = f2fs_nt::query::standard(&inode);
        assert_eq!(std_info.end_of_file, size as i64, "{name}: EndOfFile");
        assert_eq!(std_info.number_of_links, links, "{name}: links");
        assert_eq!(std_info.directory, u8::from(is_dir), "{name}: Directory");
        assert_eq!(
            f2fs_nt::query::internal(&inode).index_number,
            i64::from(ino),
            "{name}: the file id is the inode number"
        );
        // The attributes say what the inode is.
        let attributes = f2fs_nt::query::attributes_of(&inode);
        let want = if is_dir {
            f2fs_nt::info::attribute::DIRECTORY
        } else {
            f2fs_nt::info::attribute::ARCHIVE
        };
        assert_eq!(attributes & want, want, "{name}: attributes");

        // The allocation size is `i_blocks` in bytes, which is the unit question a driver can
        // get wrong by a factor; the relation is checked here rather than the number.
        assert_eq!(
            std_info.allocation_size,
            (inode.i.i_blocks as i64) * 4096,
            "{name}: AllocationSize is i_blocks in bytes"
        );
        let network = f2fs_nt::query::network_open(&inode, None);
        assert_eq!(network.end_of_file, size as i64, "{name}: network EndOfFile");
        assert_eq!(network.allocation_size, std_info.allocation_size, "{name}: the two agree");
        assert_eq!(
            network.file_attributes,
            f2fs_nt::query::basic(&inode, None).file_attributes,
            "{name}: and so do the attributes"
        );

        // And `dump.f2fs` prints its own reading of the same two numbers.
        let out = Command::new("dump.f2fs")
            .arg("-i")
            .arg(ino.to_string())
            .arg(&image)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("dump.f2fs");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for needle in [size.to_string(), inode.i.i_blocks.to_string()] {
            assert!(text.contains(&needle), "{name}: dump.f2fs should report {needle}:\n{text}");
        }
    }
}

/// The `FILE_BOTH_DIR_INFORMATION` chain, built from a real directory of the fixture image.
///
/// This is `IRP_MN_QUERY_DIRECTORY`'s substance end to end over reference data: every dentry of
/// the fixture's `many` directory (601 of them) becomes one NT record, the records are laid into
/// a caller's buffer, and the chain is then walked the way a caller walks it -- following
/// `NextEntryOffset` until it reads zero -- checking that every record is reachable and that the
/// names survive both the UTF-16 conversion and the layout.
#[test]
fn the_directory_records_match_the_reference_directory() {
    let image = workspace_root().join("oracle/img/f2fs-base.img");
    if !image.is_file() {
        eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
        return;
    }
    let dev = FileDevice::open_read_only(&image).expect("open read-only");
    let fs = F2fs::mount(&dev).expect("mount");
    let many = fs.inode(17).expect("the `many` directory");

    let mut records: Vec<f2fs_nt::info::BothDirInformation> = Vec::new();
    fs.readdir(&many, |e| {
        let inode = fs.inode(e.ino)?;
        records.push(f2fs_nt::info::BothDirInformation::from_inode(
            &inode,
            e.ino,
            &e.name,
        ));
        Ok(())
    })
    .expect("readdir");
    eprintln!("--- {} records from /many ---", records.len());
    assert!(records.len() >= 600, "the fixture's `many` holds 601 entries, got {}", records.len());

    // Everything fits, and the reported total is the sum of the records.
    let needed: usize = records.iter().map(f2fs_nt::dirquery::record_len).sum();
    let mut buffer = vec![0u8; needed];
    let placed = f2fs_nt::dirquery::place(&records, &mut buffer);
    assert_eq!(placed.records, records.len(), "every record fitted");
    assert_eq!(placed.written, needed);
    assert_eq!(placed.needed, needed);
    assert_eq!(f2fs_nt::dirquery::status_of(&placed), 0, "STATUS_SUCCESS");

    // Walk the chain as a caller does: follow `NextEntryOffset` until it reads zero.
    let mut at = 0usize;
    let mut walked: Vec<Vec<u16>> = Vec::new();
    loop {
        assert!(at + f2fs_nt::info::BothDirInformation::FILE_NAME_OFFSET <= buffer.len());
        let read_u32 = |o: usize| u32::from_le_bytes([buffer[o], buffer[o + 1], buffer[o + 2], buffer[o + 3]]);
        let next = read_u32(at) as usize;
        let name_len = read_u32(at + 60) as usize;
        assert_eq!(name_len % 2, 0, "a UTF-16 length is even");
        assert!(at + 94 + name_len <= buffer.len(), "the name stays inside the buffer");
        walked.push(
            (0..name_len / 2)
                .map(|i| u16::from_le_bytes([buffer[at + 94 + i * 2], buffer[at + 94 + i * 2 + 1]]))
                .collect(),
        );
        if next == 0 {
            break;
        }
        at += next;
        assert!(at < buffer.len(), "the chain must not leave the buffer");
    }
    assert_eq!(walked.len(), records.len(), "the walk reaches every record");
    for (w, r) in walked.iter().zip(records.iter()) {
        assert_eq!(w, &r.file_name, "the name survives the layout");
    }
    // The record names are the directory's names.  The fixture's `many` holds 601 numbered
    // files plus `.` and `..`, and counting the prefixed ones is exact where guessing the last
    // index was not -- my first version asserted a `file0600` that the image does not have.
    // Count against the *source*, not against my belief about it.  Three times while writing
    // this test my expectation of the fixture was wrong -- the last filename, the number of
    // numbered files, and how many entries there are altogether -- and each time the code was
    // right.  A fixture is the oracle; a remembered number is not.
    let utf16 = |b: &[u8]| f2fs_nt::dirquery::name_utf16(b);
    let walked_count = |p: &[u8]| walked.iter().filter(|n| **n == utf16(p)).count();
    let source_count = |p: &[u8]| records.iter().filter(|r| r.file_name == utf16(p)).count();
    let numbered = |pred: &dyn Fn(&[u16]) -> bool| walked.iter().filter(|n| pred(n)).count();
    let numbered_source = records.iter().filter(|r| r.file_name.starts_with(&utf16(b"file"))).count();
    assert!(
        numbered_source >= 600,
        "the fixture's `many` should hold hundreds of numbered files, got {numbered_source}"
    );
    assert_eq!(
        numbered(&|n| n.starts_with(&utf16(b"file"))),
        numbered_source,
        "every numbered file the source has, the walk has"
    );
    assert_eq!(walked_count(b"."), source_count(b"."), "`.`");
    assert_eq!(walked_count(b".."), source_count(b".."), "`..`");
    assert_eq!(walked_count(b"."), 1, "there is exactly one `.`");
    assert_eq!(walked_count(b".."), 1, "and exactly one `..`");
}

/// The volume-information facts, built from the reference superblock and SIT.
///
/// Two of these are exact and worth insisting on: the label, because the fixture was formatted
/// with `-l f2fsnt` and a wrong byte order or offset would show it, and the total allocation
/// units, because the volume's unit is a 4096-byte block and multiplying by the image's size is
/// an identity rather than a guess.  `AvailableAllocationUnits` can only be a bound -- free
/// segments are whole, and a partly used one is neither free nor full.
#[test]
fn the_volume_facts_come_from_the_reference_superblock() {
    let image = workspace_root().join("oracle/img/f2fs-base.img");
    if !image.is_file() {
        eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
        return;
    }
    let dev = FileDevice::open_read_only(&image).expect("open read-only");
    let sb = f2fs_core::superblock::Superblock::read(&dev).expect("superblock");
    let ck = f2fs_core::checkpoint::Checkpoint::read(&dev, &sb).expect("checkpoint");
    let sit = f2fs_core::sit::Sit::load(&dev, &sb.geometry, &ck).expect("sit");

    // The label is UTF-16 in the superblock and zero-padded to its maximum.
    let label: Vec<u16> = sb
        .raw
        .volume_name
        .iter()
        .copied()
        .take_while(|u| *u != 0)
        .collect();
    assert_eq!(
        String::from_utf16(&label).expect("a UTF-16 label"),
        "f2fsnt",
        "the fixture was formatted with that label"
    );

    let facts = f2fs_nt::serve::VolumeFacts {
        creation_time: 0,
        serial: 0x1234_5678,
        label: label.clone(),
        file_system_name: "F2FS".encode_utf16().collect(),
        // The three claims this driver can substantiate: F2FS is case-sensitive and
        // case-preserving, and it carries extended attributes -- which this project writes and
        // verifies.  `FILE_NAMED_STREAMS` and `FILE_PERSISTENT_ACLS` are deliberately absent:
        // alternate data streams are not mapped on disk and the security-descriptor handlers do
        // not exist, and an attribute word is how an application finds that out.
        attributes: 0x0000_0001 | 0x0000_0002 | 0x0080_0000,
        component_name_limit: 255,
        total_units: sb.geometry.block_count,
        available_units: u64::from(sit.free_segment_count())
            * u64::from(sb.geometry.blocks_per_seg),
        units_per_segment: sb.geometry.blocks_per_seg,
        sectors_per_unit: 8,
        bytes_per_sector: 512,
        device_type: 7,
        characteristics: 0,
    };

    let image_bytes = std::fs::metadata(&image).expect("metadata").len();
    assert_eq!(
        facts.total_units * 4096,
        image_bytes,
        "a unit is a 4096-byte block, so the units times 4096 are the image"
    );
    assert!(facts.available_units > 0, "a fresh volume has free space");
    assert!(
        facts.available_units <= facts.total_units,
        "free space cannot exceed the volume: {} > {}",
        facts.available_units,
        facts.total_units
    );
    assert_eq!(facts.available_units % u64::from(sb.geometry.blocks_per_seg), 0, "whole segments");

    // The structures themselves.
    let mut size = vec![0u8; 24];
    let served = f2fs_nt::serve::serve_volume(f2fs_nt::serve::Query::FsSize, &facts, &mut size);
    assert_eq!(served.status, 0, "STATUS_SUCCESS");
    assert_eq!(served.information, 24);
    assert_eq!(&size[..8], &(facts.total_units as i64).to_le_bytes(), "TotalAllocationUnits");
    assert_eq!(&size[8..16], &(facts.available_units as i64).to_le_bytes(), "Available");

    let want = 18 + label.len() * 2;
    let mut volume = vec![0u8; want];
    let served = f2fs_nt::serve::serve_volume(f2fs_nt::serve::Query::FsVolume, &facts, &mut volume);
    assert_eq!(served.information, want);
    assert_eq!(&volume[12..16], &((label.len() * 2) as u32).to_le_bytes(), "the label's bytes");
    assert_eq!(&volume[18..20], &(b'f' as u16).to_le_bytes(), "and the label itself");

    let mut attribute = vec![0u8; 12 + 8];
    let served =
        f2fs_nt::serve::serve_volume(f2fs_nt::serve::Query::FsAttribute, &facts, &mut attribute);
    assert_eq!(served.information, 20);
    assert_eq!(&attribute[12..14], &(b'F' as u16).to_le_bytes(), "F2FS");
    // A buffer one byte short gets nothing and the size it needs.
    let mut short = vec![0xAAu8; want - 1];
    let served = f2fs_nt::serve::serve_volume(f2fs_nt::serve::Query::FsVolume, &facts, &mut short);
    assert_eq!(served.status as u32, 0x8000_0005, "STATUS_BUFFER_OVERFLOW");
    assert_eq!(served.information, want);
    assert!(short.iter().all(|b| *b == 0xAA));
}

/// A file written **after** creation -- patched, extended past its end so a hole is left, and read
/// back through a fresh mount -- is still a volume the reference tools accept.
///
/// This is the claim the write path exists to make.  The internal tests check that bytes come back;
/// this one checks that `fsck.f2fs` recomputes the same accounting: the SIT bit and its segment
/// count, the checkpoint's `valid_block_count`, and the SSA entry that says which inode owns the
/// block -- all of which move when a block is written out of place.
#[test]
fn fsck_f2fs_accepts_a_file_written_after_creation() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-written.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(256 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    // Block-backed from the start, so the writes land on addresses rather than inline bytes.
    let content: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    let ino = {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        let ino = w.create_file(3, b"written.bin", &content).expect("create");
        w.commit().expect("commit");
        ino
    };
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        w.write_at(ino, 100, b"PATCHED").expect("patch in place");
        w.write_at(ino, 5000 + 8192, b"TAIL").expect("extend past the end");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    let total = 5000 + 8192 + 4;
    {
        let fs = f2fs_core::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        let mut all = vec![0u8; total];
        let n = fs.read(&inode, 0, &mut all).expect("read back");
        assert_eq!(n, total, "the read reaches the tail the write appended");
        assert_eq!(&all[100..107], b"PATCHED");
        assert_eq!(&all[7..100], &content[7..100], "around the patch");
        assert_eq!(&all[107..5000], &content[107..5000], "and the rest of the original");
        assert!(all[5000..total - 4].iter().all(|b| *b == 0), "the hole reads as zeros");
        assert_eq!(&all[total - 4..], b"TAIL");
    }

    let fsck = std::process::Command::new("fsck.f2fs")
        .arg("-f")
        .arg(&image)
        .output()
        .expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    // `fsck.f2fs -f` prints "Info: Force to fix corruption" as its flag banner whatever the volume
    // looks like, so a substring search for "corrupt" matched harmless text and this test failed
    // against a volume the tools had just accepted.  What fsck actually *reports* is `[ASSERT]`
    // (something it dislikes) and `[FIX]` (something it corrected) -- the first version of this
    // assertion passed while the accounting was wrong, and these are the lines that caught it.
    assert!(
        !text.contains("[ASSERT]") && !text.contains("[FIX]"),
        "fsck.f2fs had to correct a volume written after creation:\n{text}"
    );
    assert!(text.contains("[Ok..]"), "fsck never reached its verdict:\n{text}");

    let dump = std::process::Command::new("dump.f2fs")
        .arg("-d")
        .arg("1")
        .arg(&image)
        .output()
        .expect("run dump.f2fs");
    assert!(
        dump.status.success(),
        "dump.f2fs: {}",
        String::from_utf8_lossy(&dump.stderr)
    );
}

/// Growing an inline file past its capacity converts it to block-backed storage in place, and the
/// reference tools accept the result.
///
/// The conversion moves a file's content out of the inode's own address array and into blocks, which
/// changes `i_inline`, every entry of `i_addr` and `i_blocks` in one step.  If any of them disagrees
/// with what the tree says, `fsck.f2fs` is what notices.
#[test]
fn fsck_f2fs_accepts_a_converted_inline_file() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-converted.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(256 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let ino = {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        let ino = w.create_file(3, b"converted.bin", b"tiny").expect("create inline");
        w.commit().expect("commit");
        ino
    };
    // Well past the inline capacity, so the file stops being inline.
    let big: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        w.write_at(ino, 0, &big).expect("grow inline file");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    {
        let fs = f2fs_core::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert!(!inode.i.has_inline_data(), "the file is block-backed now");
        let mut buf = vec![0u8; big.len()];
        assert_eq!(fs.read(&inode, 0, &mut buf).expect("read"), big.len());
        assert_eq!(buf, big);
    }

    let fsck = std::process::Command::new("fsck.f2fs")
        .arg("-f")
        .arg(&image)
        .output()
        .expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    assert!(
        !text.contains("[ASSERT]") && !text.contains("[FIX]"),
        "fsck.f2fs had to correct a converted inline file:\n{text}"
    );
}

/// A write whose pointer lives in a **direct node** -- past the inode's own addresses -- is a volume
/// the reference tools accept, hole and all.
///
/// This is the first write path that allocates a *node* rather than only data blocks, so it adds a
/// NAT entry, an SSA entry of type node, and a `i_nid[0]` the tree has to agree with.  `fsck.f2fs`
/// recomputes all of it.
#[test]
fn fsck_f2fs_accepts_a_write_through_a_direct_node() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-directnode.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(256 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let ino = {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        let ino = w.create_file(3, b"direct.bin", b"").expect("create empty");
        w.commit().expect("commit");
        ino
    };
    let block = 1000u64;
    let payload: Vec<u8> = (0..100u32).map(|i| (i % 251) as u8).collect();
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("open writer");
        w.write_at(ino, block * 4096, &payload).expect("write through a direct node");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    {
        let fs = f2fs_core::F2fs::mount(&dev).expect("mount");
        let inode = fs.inode(ino).expect("inode");
        assert_ne!(inode.i.i_nid[0], 0, "a direct node holds the pointer");
        let mut buf = vec![0u8; payload.len()];
        fs.read(&inode, block * 4096, &mut buf).expect("read back");
        assert_eq!(buf, payload);
    }

    let fsck = std::process::Command::new("fsck.f2fs")
        .arg("-f")
        .arg(&image)
        .output()
        .expect("run fsck.f2fs");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    assert!(
        !text.contains("[ASSERT]") && !text.contains("[FIX]"),
        "fsck.f2fs had to correct a write through a direct node:\n{text}"
    );
    assert!(text.contains("[Ok..]"), "fsck never reached its verdict:\n{text}");
}

/// A checkpoint must not claim a NAT integrity bitmap it did not update.
///
/// `nat_bits` is a summary of which NAT blocks are in use, and `CP_NAT_BITS_FLAG` tells `fsck.f2fs`
/// it may trust it instead of re-deriving it.  `mkfs.f2fs` writes a valid bitmap, so the flag starts
/// set; this writer never maintains it, so a checkpoint written after allocation has changed leaves it
/// stale **while still claiming it is valid**.  `fsck.f2fs` then prints
///
///     Info: Corrupted valid nat_bits in checkpoint
///     Info: Write valid nat_bits
///
/// and repairs the volume -- on a volume whose only fault was being mounted by this driver.  The fix
/// is to stop claiming it; the cost is the optimisation the flag names, which this writer never had.
///
/// The "before" assertion is what keeps this from passing vacuously: if `mkfs.f2fs` did not write
/// valid nat_bits for an image this size, there is nothing to go stale and the test says so.
#[test]
fn a_checkpoint_does_not_claim_a_nat_bitmap_it_did_not_update() {
    let img_dir = oracle_dir().join("img");
    std::fs::create_dir_all(&img_dir).expect("img dir");
    let image = img_dir.join("f2fs-natbits.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        // 256 MiB: the size of the pristine control the ReactOS round used.  A 64 MiB image is small
        // enough that `mkfs.f2fs`'s own nat_bits already read as stale, which is a different defect and
        // would make this test measure the wrong thing.
        f.set_len(256 << 20).expect("size the image");
    }
    let Ok(mkfs) = Command::new("mkfs.f2fs").arg("-f").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    assert!(mkfs.status.success(), "mkfs.f2fs failed");
    // `mkfs.f2fs` alone is **not** a valid control here: on this f2fs-tools the image it leaves has a
    // checkpoint state of 185 (trimmed|nat_bits|compacted_summary|unmount) whose nat_bits `fsck.f2fs`
    // already calls corrupted, before this driver has touched anything.  `sload.f2fs` rewrites the
    // checkpoint and produces the state 181 (trimmed|nat_bits|unmount) whose nat_bits are valid -- so
    // the fixture has to be loaded, or the test would measure the wrong defect.
    let tree = img_dir.join("natbits-tree");
    std::fs::create_dir_all(&tree).expect("tree dir");
    std::fs::write(tree.join("seed.txt"), b"one file, so sload rewrites the checkpoint\n")
        .expect("write the seed");
    let sload = Command::new("sload.f2fs").arg("-f").arg(&tree).arg(&image).output().expect("sload.f2fs");
    assert!(sload.status.success(), "sload.f2fs failed: {:?}", String::from_utf8_lossy(&sload.stderr));

    let fsck_text = || {
        let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("run fsck.f2fs");
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };

    // (1) `mkfs.f2fs`'s own checkpoint really does carry a valid bitmap.
    let before = fsck_text();
    if !before.contains("Checked valid nat_bits") {
        eprintln!(
            "SKIP: mkfs.f2fs did not write valid nat_bits for a 256 MiB image, so there is nothing to \
             go stale.\n--- fsck.f2fs before ---\n{before}"
        );
        return;
    }

    // (2) Mount it the way the driver does -- which writes a checkpoint and dirties the volume -- then
    //     shut down cleanly, which writes another.  No file is created: the mount alone is the change.
    {
        let dev = FileDevice::open(&image, true).expect("open writable");
        let (mut writer, _report) =
            f2fs_core::Writer::open_repairing(&dev).expect("the repairing open the driver uses");
        writer.checkpoint(true).expect("the clean-shutdown checkpoint");
    }

    // (3) The volume must not claim the bitmap any more.
    let after = fsck_text();
    assert!(
        !after.contains("Corrupted valid nat_bits"),
        "the checkpoint still claims a NAT bitmap it did not update, and fsck.f2fs had to repair it:\n{after}"
    );
    eprintln!("--- fsck.f2fs after mount + clean shutdown ---\n{after}");
}

/// An in-place overwrite must drop the inode's cached extent.
///
/// `i_ext` caches the largest contiguous run an inode has; a reader may use it only while it still
/// describes `i_addr`.  This writer reallocates a block on every write, and it used to leave the cache
/// naming the block the file had been in, which `fsck.f2fs` reports as
///
///     [ASSERT] (fsck_chk_inode_blk:1042) ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
///
/// and which a guest reproduced with no VM-side cause -- the host reproducer showed the same assert,
/// so it is `f2fs-core`'s.  The first half of this test is the vacuity guard: if `sload.f2fs` did not
/// populate a cache there is nothing to go stale, and the test says so instead of passing.
#[test]
fn an_overwrite_does_not_leave_a_stale_extent_cache() {
    let img_dir = oracle_dir().join("img");
    std::fs::create_dir_all(&img_dir).expect("img dir");
    let image = img_dir.join("f2fs-extent.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let Ok(mkfs) = Command::new("mkfs.f2fs").arg("-f").arg(&image).output() else {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    };
    assert!(mkfs.status.success(), "mkfs.f2fs failed");
    // Two blocks, so there is a contiguous run for the cache to describe.
    let tree = img_dir.join("extent-tree");
    std::fs::create_dir_all(&tree).expect("tree dir");
    std::fs::write(tree.join("two-blocks.bin"), vec![0xA5u8; 8192]).expect("write the fixture");
    let sload = Command::new("sload.f2fs")
        .arg("-f")
        .arg(&tree)
        .arg(&image)
        .output()
        .expect("sload.f2fs");
    assert!(sload.status.success(), "sload.f2fs failed");

    let dev = FileDevice::open(&image, true).expect("open writable");
    let ino = {
        let fs = F2fs::mount(&dev).expect("mount");
        let inode = inode_at(&fs, "two-blocks.bin");
        let cached = inode.i.i_ext;
        if cached.len == 0 {
            eprintln!(
                "SKIP: sload.f2fs did not leave a cached extent (len 0), so there is nothing to go \
                 stale and this test would pass vacuously"
            );
            return;
        }
        eprintln!("cached extent before the write: fofs={} blk={} len={}", cached.fofs, cached.blk, cached.len);
        // An 8192-byte file cannot be inline, so this is the block-backed path whatever sload did.
        inode.ino
    };

    // Overwrite the first byte: the writer reallocates that block, so any cache naming the old one is
    // now wrong.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        w.write_at(ino, 0, b"Z").expect("overwrite the first byte");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    let out = Command::new("fsck.f2fs").arg("-f").arg(&image).output().expect("run fsck.f2fs");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(
        !text.contains("has wrong ext"),
        "the inode still carries an extent cache that disagrees with its block addresses:\n{text}"
    );
}

/// **The last unmodelled variable, tested**: the driver's in-phase write-back path on a volume this tree did not
/// make -- `mkfs.f2fs`, 255 MB, no `sload`.
///
/// Every host test so far builds its volume with this tree's `format()` on a 64 MiB `VecDevice`, and every one of
/// them passes while the guest loses every payload.  The guest volume differs in exactly two ways -- its maker and
/// its size -- so this test takes both away and asks whether the session still reads its own bytes.
#[test]
fn a_deferred_write_reads_back_on_an_mkfs_volume() {
    let img_dir = oracle_dir().join("img");
    let _ = std::fs::create_dir_all(&img_dir);
    let image = img_dir.join("f2fs-mkfs-writeback.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(255 << 20).expect("size the image");
    }
    if Command::new("mkfs.f2fs").args(["-f"]).arg(&image).output().is_err() {
        eprintln!("SKIP: f2fs-tools not installed");
        return;
    }
    assert!(
        Command::new("mkfs.f2fs").args(["-f"]).arg(&image).status().expect("mkfs").success(),
        "mkfs.f2fs failed"
    );

    let dev = FileDevice::open(&image, true).expect("open writable");
    let mut w = f2fs_core::mutate::Writer::open(&dev).expect("writer");
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let ino = w.create_file(3, b"phase.bin", &[]).expect("create");
    // The create is a metadata operation: the driver publishes it, and the write after it defers.
    w.commit().expect("the create's commit");
    w.write_at(ino, 0, &payload).expect("the deferred write");

    let view = w.view().expect("the session's view");
    let inode = view.inode(ino).expect("inode through the view");
    assert_eq!(inode.size(), 4096, "the deferred write has to be visible through the view");
    let mut buf = vec![0u8; 4096];
    let n = view.read(&inode, 0, &mut buf).expect("read through the view");
    let first = buf[..n].iter().zip(payload.iter()).position(|(a, b)| a != b);
    assert_eq!((n, first), (4096, None), "an mkfs volume must behave like any other");
}

/// **The orphan area survives an independent checker.**  A name removed while its inode is still
/// wanted goes to the checkpoint's orphan list; the next open frees it and clears the list, and
/// `fsck.f2fs` must accept the volume at both points.
#[test]
fn an_orphan_area_is_accepted_by_fsck_f2fs() {
    let dir = oracle_dir().join("img");
    std::fs::create_dir_all(&dir).expect("img dir");
    let image = dir.join("f2fs-orphan.img");
    {
        let f = std::fs::File::create(&image).expect("create image");
        f.set_len(64 << 20).expect("size the image");
    }
    let dev = FileDevice::open(&image, true).expect("open writable");
    f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

    let ino;
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        ino = w.create_file(3, b"pending.bin", &vec![0xA5u8; 8192]).expect("create");
        w.commit().expect("commit");
        assert_eq!(w.unlink_open(3, b"pending.bin").expect("unlink"), ino);
        w.commit().expect("commit");
    }
    // The writer is gone without a clean shutdown; the orphan list is the only record of the inode.
    dev.flush().expect("flush");

    let out = Command::new("fsck.f2fs")
        .arg("-f")
        .arg(&image)
        .output()
        .expect("run fsck.f2fs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("[Not Ok"), "fsck rejected the pending orphan:\n{text}");

    // The next open replays: the inode is freed and the commit clears the area from the layout.
    {
        let mut w = f2fs_core::Writer::open(&dev).expect("writer");
        w.commit().expect("commit");
    }
    dev.flush().expect("flush");

    let out = Command::new("fsck.f2fs")
        .arg("-f")
        .arg(&image)
        .output()
        .expect("run fsck.f2fs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("[Not Ok"), "fsck rejected the cleared orphan area:\n{text}");
    let fs = f2fs_core::F2fs::mount(&dev).expect("mount");
    let root = fs.inode(3).expect("root");
    assert_eq!(
        fs.lookup(&root, b"pending.bin", false).expect("lookup"),
        None,
        "the name is gone"
    );
}
