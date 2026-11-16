// SPDX-License-Identifier: GPL-2.0-only
//! The `f2fsnt` commands, kept out of `main` so they can be tested.
//!
//! Everything here is read-only except [`extract`], which only writes *outside* the
//! volume.  That is deliberate: a tool that can inspect a volume without being able
//! to damage it is the one you reach for when something has gone wrong, and the
//! commands are the seed of the `f2chk` half of the `f2format`/`f2chk` pair named
//! in `docs/nt-integration.md`.
//!
//! Output goes to a `Write` rather than to stdout so the formatting is testable
//! without spawning a process.


pub mod format;
pub mod stage;
use std::io::Write;
use std::path::{Path, PathBuf};

use f2fs_core::checkpoint::Checkpoint;
use f2fs_core::fs::{F2fs, Inode};
use f2fs_core::layout::{BLK_SIZE, CP_UMOUNT_FLAG, CP_ORPHAN_PRESENT_FLAG, CP_COMPACT_SUM_FLAG, CP_TRIMMED_FLAG, CP_ERROR_FLAG, CP_FSCK_FLAG, F2FS_NAME_LEN, NEW_ADDR, NULL_ADDR};
use f2fs_core::sit::Sit;
use f2fs_core::superblock::{Geometry, Superblock};
use f2fs_core::{decode_nul_padded_utf8, BlockDevice};

/// Errors from a command, already carrying a message fit to show a user.
pub type CliResult<T> = Result<T, Box<dyn std::error::Error>>;

/// `ls`-style mode string, e.g. `drwxr-xr-x`.
#[must_use]
pub fn mode_string(mode: u16) -> String {
    let kind = match mode & 0o170000 {
        0o040000 => 'd',
        0o100000 => '-',
        0o120000 => 'l',
        0o020000 => 'c',
        0o060000 => 'b',
        0o010000 => 'p',
        0o140000 => 's',
        _ => '?',
    };
    let mut s = String::with_capacity(10);
    s.push(kind);
    for (i, c) in "rwxrwxrwx".chars().enumerate() {
        // Bit 8 is owner-read, so the first character comes from the highest bit.
        s.push(if mode & (1 << (8 - i)) != 0 { c } else { '-' });
    }
    s
}

/// Renders an F2FS UUID the way `dump.f2fs` and Windows do.
///
/// The first three groups are little-endian, so the bytes are **not** printed in
/// order -- which is why this is a function with a test rather than an inline
/// `format!`.
#[must_use]
pub fn uuid_string(uuid: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        uuid[3], uuid[2], uuid[1], uuid[0],
        uuid[5], uuid[4],
        uuid[7], uuid[6],
        uuid[8], uuid[9],
        uuid[10], uuid[11], uuid[12], uuid[13], uuid[14], uuid[15],
    )
}

/// One line describing an inode, as `ls -l` would.
#[must_use]
pub fn entry_line(inode: &Inode, path: &str) -> String {
    format!(
        "{} {:>12} ino={:<6} links={:<3} {}",
        mode_string(inode.mode()),
        inode.size(),
        inode.ino,
        inode.links(),
        path
    )
}

/// A volume summary.
///
/// # Errors
/// Whatever the mount rejects: a foreign or damaged volume, an unsupported feature.
pub fn info(dev: &dyn BlockDevice, out: &mut dyn Write) -> CliResult<()> {
    let sb = Superblock::read(dev)?;
    let ck = Checkpoint::read(dev, &sb)?;
    let g = sb.geometry;
    let sit = Sit::load(dev, &g, &ck)?;

    writeln!(out, "volume name    : {}", sb.volume_name())?;
    writeln!(out, "uuid           : {}", uuid_string(&sb.raw.uuid))?;
    writeln!(
        out,
        "format version : {}.{}",
        sb.raw.major_ver, sb.raw.minor_ver
    )?;
    writeln!(
        out,
        "written by     : {}",
        decode_nul_padded_utf8(&sb.raw.version)
    )?;
    writeln!(
        out,
        "features       : {:#010x}{}",
        sb.raw.feature,
        if sb.raw.feature == 0 {
            " (none)"
        } else {
            ""
        }
    )?;
    writeln!(
        out,
        "layout         : {} blocks of {} bytes, {} segments ({} main), {} per segment",
        g.block_count, BLK_SIZE, g.segment_count, g.segment_count_main, g.blocks_per_seg
    )?;
    writeln!(
        out,
        "areas          : cp={} sit={} nat={} ssa={} main={}",
        g.cp_blkaddr, g.sit_blkaddr, g.nat_blkaddr, g.ssa_blkaddr, g.main_blkaddr
    )?;
    writeln!(
        out,
        "capacity       : {} bytes usable",
        ck.raw.user_block_count * BLK_SIZE as u64
    )?;
    writeln!(
        out,
        "checkpoint     : version {} in pack {:?}, {} live blocks, {} nodes, {} inodes",
        ck.raw.checkpoint_ver,
        ck.pack,
        ck.raw.valid_block_count,
        ck.raw.valid_node_count,
        ck.raw.valid_inode_count
    )?;
    writeln!(out, "free segments  : {}", sit.free_segment_count())?;
    writeln!(out, "state          : {}", state_string(&ck))?;
    Ok(())
}

/// Decodes the checkpoint flags into words, the way `dump.f2fs` prints them.
#[must_use]
pub fn state_string(ck: &Checkpoint) -> String {
    let f = ck.raw.ckpt_flags;
    let mut parts = Vec::new();
    for (bit, name) in [
        (CP_UMOUNT_FLAG, "cleanly unmounted"),
        (CP_ORPHAN_PRESENT_FLAG, "orphans present"),
        (CP_COMPACT_SUM_FLAG, "compacted summaries"),
        (CP_TRIMMED_FLAG, "trimmed"),
        (CP_ERROR_FLAG, "ERROR FLAG SET"),
        (CP_FSCK_FLAG, "needs fsck"),
    ] {
        if f & bit != 0 {
            parts.push(name);
        }
    }
    if parts.is_empty() {
        "no flags set".into()
    } else {
        parts.join(", ")
    }
}

/// Lists a path, recursively with `recursive`.
///
/// # Errors
/// A missing path, a non-directory where one is needed, or I/O.
pub fn ls(
    dev: &dyn BlockDevice,
    path: &str,
    recursive: bool,
    out: &mut dyn Write,
) -> CliResult<()> {
    let fs = F2fs::mount(dev)?;
    let inode = fs.lookup_path(path)?;
    let shown = if path.is_empty() { "/" } else { path };
    if inode.is_dir() {
        list(&fs, &inode, shown, recursive, out)
    } else {
        writeln!(out, "{}", entry_line(&inode, shown))?;
        Ok(())
    }
}

fn list(
    fs: &F2fs<'_>,
    dir: &Inode,
    shown: &str,
    recursive: bool,
    out: &mut dyn Write,
) -> CliResult<()> {
    let mut entries = Vec::new();
    fs.readdir(dir, |e| {
        entries.push(e);
        Ok(())
    })?;
    for e in entries {
        if f2fs_core::nt::is_dot_entry(&e.name) {
            continue;
        }
        let child = fs.inode(e.ino)?;
        let name = decode_name(&e.name);
        let child_path = join(shown, &name);
        writeln!(out, "{}", entry_line(&child, &child_path))?;
        if recursive && child.is_dir() {
            list(fs, &child, &child_path, recursive, out)?;
        }
    }
    Ok(())
}

/// Writes a file's content to `out`, or a symlink's target.
///
/// # Errors
/// A missing path, or a directory (which has no single content).
pub fn cat(dev: &dyn BlockDevice, path: &str, out: &mut dyn Write) -> CliResult<()> {
    let fs = F2fs::mount(dev)?;
    let inode = fs.lookup_path(path)?;
    if inode.is_dir() {
        return Err(format!("{path}: is a directory").into());
    }
    let bytes = if inode.is_symlink() {
        fs.readlink(&inode)?
    } else {
        fs.read_all(&inode)?
    };
    out.write_all(&bytes)?;
    Ok(())
}

/// Prints one inode in detail.
///
/// # Errors
/// A missing path, or I/O.
/// Adds a second name for an existing file, in the directory it already lives in.
///
/// This is the host-side tool the boot fixture needs: a ReactOS tree cloned off a CD carries `system` in
/// `System32/config`, and a loader that asks for `SYSTEM` by exact case cannot find it.  A hard link gives the
/// volume both names without copying 200 KiB, and it is the operation the driver itself performs when NT asks
/// for one.
pub fn alias(dev: &dyn BlockDevice, path: &str, new_name: &str, out: &mut dyn Write) -> CliResult<()> {
    if new_name.is_empty() || new_name.len() > F2FS_NAME_LEN {
        return Err(format!("alias: {new_name:?} is not a name this volume can hold").into());
    }
    // Resolve first, with the read-only view, so a bad path fails before anything is opened for writing.
    let (ino, parent) = {
        let fs = F2fs::mount(dev)?;
        let inode = fs.lookup_path_ci(path)?;
        let (dir, _name) = match path.rsplit_once('/') {
            Some((dir, name)) if !name.is_empty() => (dir, name),
            _ => return Err(format!("alias: {path:?} has no directory component").into()),
        };
        let dir = if dir.is_empty() { "/" } else { dir };
        let parent = fs.lookup_path_ci(dir)?;
        (inode.ino, parent.ino)
    };
    let mut writer = f2fs_core::Writer::open(dev)?;
    writer.link(ino, parent, new_name.as_bytes())?;
    writer.commit()?;
    writeln!(out, "linked {path} as {new_name} (ino {ino}, parent {parent})")?;
    Ok(())
}

/// Renames an entry inside the directory it lives in.
///
/// A ReactOS tree cloned off a CD carries the source tree's case (`system32`), while the loader that reads an F2FS
/// root asks for `System32`; f2fs is case sensitive, so the tree has to carry the case the loader uses.  Renaming
/// a directory is the one operation a hard link cannot stand in for.
pub fn rename(dev: &dyn BlockDevice, path: &str, new_name: &str, out: &mut dyn Write) -> CliResult<()> {
    if new_name.is_empty() || new_name.len() > F2FS_NAME_LEN {
        return Err(format!("rename: {new_name:?} is not a name this volume can hold").into());
    }
    let (parent, old_name) = {
        let fs = F2fs::mount(dev)?;
        let (dir, name) = match path.rsplit_once('/') {
            Some((dir, name)) if !name.is_empty() => (dir, name),
            _ => return Err(format!("rename: {path:?} has no directory component").into()),
        };
        let dir = if dir.is_empty() { "/" } else { dir };
        let parent = fs.lookup_path_ci(dir)?;
        let _ = fs.lookup_path_ci(path)?;
        (parent.ino, name.to_owned())
    };
    let mut writer = f2fs_core::Writer::open(dev)?;
    writer.rename(parent, old_name.as_bytes(), parent, new_name.as_bytes())?;
    writer.commit()?;
    writeln!(out, "renamed {old_name} -> {new_name} in ino {parent}")?;
    Ok(())
}

pub fn stat(dev: &dyn BlockDevice, path: &str, out: &mut dyn Write) -> CliResult<()> {
    let fs = F2fs::mount(dev)?;
    let inode = fs.lookup_path(path)?;
    writeln!(out, "path      : {path}")?;
    writeln!(out, "inode     : {}", inode.ino)?;
    writeln!(
        out,
        "mode      : {} ({:06o})",
        mode_string(inode.mode()),
        inode.mode()
    )?;
    writeln!(out, "size      : {} bytes", inode.size())?;
    writeln!(out, "blocks    : {}", inode.blocks())?;
    writeln!(out, "links     : {}", inode.links())?;
    writeln!(out, "uid/gid   : {}/{}", inode.uid(), inode.gid())?;
    writeln!(out, "parent    : {}", inode.i.i_pino)?;
    writeln!(
        out,
        "name      : {}",
        decode_name(&inode.i.i_name[..(inode.i.i_namelen as usize).min(F2FS_NAME_LEN)])
    )?;
    let (s, ns) = inode.mtime();
    writeln!(out, "mtime     : {s}.{ns:09}")?;
    writeln!(
        out,
        "inline    : data={} xattr={} dentry={}",
        inode.i.has_inline_data(),
        inode.i.has_inline_xattr(),
        inode.i.has_inline_dentry()
    )?;
    writeln!(out, "xattr nid : {}", inode.i.i_xattr_nid)?;
    // The first few addresses, so a reader can see where the content actually is.
    let addr_count = 4.min(inode.addrs_per_inode() as usize);
    let addrs: Vec<u32> = inode.i.i_addr[..addr_count].to_vec();
    writeln!(out, "addr      : {addrs:?}")?;
    if let Some(dev) = inode.rdev() {
        writeln!(out, "device    : {dev:?}")?;
    }
    let links = inode.i.i_nid;
    if links.iter().any(|n| *n != 0) {
        writeln!(out, "indirect  : {links:?}")?;
    }
    Ok(())
}

/// Lists a path's extended attributes, with value sizes.
///
/// # Errors
/// A missing path, or I/O.
pub fn xattr(dev: &dyn BlockDevice, path: &str, out: &mut dyn Write) -> CliResult<()> {
    let fs = F2fs::mount(dev)?;
    let inode = fs.lookup_path(path)?;
    let list = fs.list_xattr(&inode)?;
    if list.is_empty() {
        writeln!(out, "{path}: no extended attributes")?;
        return Ok(());
    }
    for (name, size) in list {
        writeln!(
            out,
            "{:<32} {:>6} bytes",
            decode_name(&name),
            size
        )?;
    }
    Ok(())
}

/// Repairs **derived** state in place, so a volume left dirty by a crash can be mounted read-write.
///
/// This is the boot path's operation, exposed for use off-boot: it replays the checkpoint journals,
/// reconciles `valid_block_count` and `free_segment_count` with what the SIT actually holds, and writes
/// one clean checkpoint when anything had to change.  It never alters a data block, an inode or a SIT
/// entry -- a disagreement that would require that is reported as corruption instead.
///
/// The printed report is exactly what an event log entry should carry: the counters **before** the
/// repair, which is the evidence that disappears once the volume is marked clean.
///
/// # Errors
/// [`f2fs_core::Error::Corrupt`] when the contradiction is structural rather than in derived counters,
/// plus I/O errors.
pub fn repair(path: &std::path::Path, out: &mut dyn Write) -> CliResult<usize> {
    // **Refuse to repair what the check cannot vouch for.**  `open_repairing` fixes derived state -- the
    // journal, the counters -- and is safe on a volume whose *structure* is sound.  On one whose tree contains
    // an inode with no file type, or a name nothing can find, it does something worse than fail: it writes a
    // fresh checkpoint that makes the damage permanent and consistent-looking.  A repairer that guesses destroys
    // the evidence it was asked to preserve, so the structural check gates it.
    {
        let probe = f2fs_host::FileDevice::open(path, false)?;
        let report = match check_report(&probe, &mut std::io::sink()) {
            Ok(report) => report,
            Err(e) => {
                return Err(format!("repair: the volume cannot be checked, so it will not be repaired: {e}").into());
            }
        };
        if report.structural != 0 {
            return Err(format!(
                "repair: {} structural problem(s) of {} found; refusing to repair a volume whose structure \
                 is in doubt (run `check` to see them)",
                report.structural, report.problems
            )
            .into());
        }
        if report.problems != 0 {
            // Only the derived inode counter disagreed; `open_repairing` walks the tree and rewrites it.
            let _ = writeln!(
                out,
                "only the derived inode counter disagrees ({} problem(s)); reconciling it from the tree",
                report.problems
            );
        }
    }
    let dev = f2fs_host::FileDevice::open(path, true)?;
    let (mut w, report) = f2fs_core::Writer::open_repairing(&dev)?;
    let _ = writeln!(
        out,
        "was_dirty={} journal_segments={} valid_blocks={}->{} free_segments={}->{}",
        report.was_dirty,
        report.journal_segments,
        report.valid_blocks_before,
        report.valid_blocks_after,
        report.free_segments_before,
        report.free_segments_after
    );
    let touched = report.changed() || report.journal_segments > 0;
    // An offline tool is not mounting the volume, so it leaves it **clean**.  The driver's mount path
    // does the opposite on purpose: it marks the volume dirty because it is about to be used.
    w.checkpoint(true)?;
    let _ = writeln!(
        out,
        "{}",
        if touched { "repaired; wrote one clean checkpoint" } else { "nothing to repair; checkpointed clean" }
    );
    Ok(usize::from(report.changed()))
}

/// The node block holding `nid`, found through the NAT **with the journal applied**.
///
/// Not the NAT *area*: the checkpoint's NAT journal overrides the area for the entries it names, so an
/// "obvious" corruption of the area can be one that no reader ever looks at.  This returns what a reader
/// would actually read.
fn inode_block(
    dev: &dyn BlockDevice,
    geo: &f2fs_core::Geometry,
    ck: &f2fs_core::Checkpoint,
    nid: u32,
) -> CliResult<u32> {
    let nat = f2fs_core::Nat::new(ck.nat_journal(dev).map_err(|e| format!("corrupt: {e}"))?);
    let entry = nat
        .entry(dev, geo, ck, nid)
        .map_err(|e| format!("corrupt: no NAT entry for inode {nid}: {e}"))?;
    let addr = entry.block_addr;
    if addr == 0 || addr == u32::MAX {
        return Err(format!("corrupt: inode {nid} has no block (addr {addr:#x})").into());
    }
    Ok(addr)
}

/// The block holding the root inode (nid 3).
fn root_inode_block(
    dev: &dyn BlockDevice,
    geo: &f2fs_core::Geometry,
    ck: &f2fs_core::Checkpoint,
) -> CliResult<u32> {
    inode_block(dev, geo, ck, 3)
}

/// Rewrite one inode's node block, and prove a *reader* sees the change.
///
/// The write path is the core's own `F2fsInode` codec, so no offset is computed here.  The caller supplies
/// the mutation as a closure over the decoded inode; this then writes the block back and re-mounts the
/// volume to read the inode again.  **A corruption that silently did nothing must fail the run**, so it
/// refuses a mutation that changes no field, and it refuses a write that a fresh reader does not decode back.
fn mutate_inode(
    dev: &dyn BlockDevice,
    inode: &Inode,
    mutate: impl FnOnce(&mut f2fs_core::layout::F2fsInode),
) -> CliResult<()> {
    let before = inode.i;
    let mut after = before;
    mutate(&mut after);
    if after == before {
        return Err(format!("corrupt: the mutation left inode {} unchanged", inode.ino).into());
    }
    let mut bytes = inode.node.bytes.clone();
    after.write(&mut bytes);
    dev.write_block(u64::from(inode.node.blk_addr), &bytes)
        .map_err(|e| format!("corrupt: {e}"))?;
    // Read it back through a fresh mount, not the value in hand: the measurement has to come from disk.
    let fs = F2fs::mount(dev).map_err(|e| format!("corrupt: the corrupted volume no longer mounts: {e}"))?;
    let reread = fs
        .inode(inode.ino)
        .map_err(|e| format!("corrupt: inode {} is unreadable after the write: {e}", inode.ino))?;
    if reread.i != after {
        return Err(format!(
            "corrupt: inode {} does not read back as written (the corruption did not land)",
            inode.ino
        )
        .into());
    }
    Ok(())
}

/// Every class [`corrupt`] accepts, in one place, so the help text, the "missing `--class`" error and
/// the "unknown class" error cannot drift apart from each other.
///
/// It is *not* the authority on what the code can do -- the match inside [`corrupt`] is -- which is why
/// `every_documented_class_is_reachable` runs each name through `corrupt` and fails if one arrives at
/// the catch-all.  A list that is documented and unreachable is exactly the failure this guards.
pub const CORRUPT_CLASSES: &[&str] = &[
    "sit-valid-map",
    "checkpoint-body",
    "root-inode-block",
    "root-inode-links",
    "dentry-hash",
    "symlink-target",
    "block-address-past-end",
    "truncate",
];

/// Corrupt a volume **deliberately**, for the differential harness.
///
/// This exists so that the harness does not carry its own copy of the on-disk layout.  Every offset here comes
/// from the core -- the SIT area from the geometry, a NAT slot from `Nat::block_offset`/`block_addr`, an
/// inode's fields from `F2fsInode` -- because this project has repeatedly found that hand-written offsets are
/// wrong (four of them, during development of the boot reader alone, and the feature word was the memorable
/// one: 0x884, not 0x6C).
///
/// It is destructive by design and says so.  The classes are chosen to be things a checker *should* notice, so
/// that "both tools call it clean" is a finding rather than an accident of where a byte landed.
///
/// # Errors
/// Whatever reading the volume reports, an unknown class name, or a mutation that did not land.
pub fn corrupt(path: &std::path::Path, class: &str) -> CliResult<()> {
    let dev = f2fs_host::FileDevice::open(path, true)?;
    let sb = f2fs_core::Superblock::read(&dev).map_err(|e| format!("corrupt: {e}"))?;
    let geo = sb.geometry;
    let ck = f2fs_core::Checkpoint::read(&dev, &sb).map_err(|e| format!("corrupt: {e}"))?;
    let blk = f2fs_core::BLK_SIZE as u64;
    let mut block = vec![0u8; f2fs_core::BLK_SIZE];
    match class {
        // The first SIT entry's `valid_map` disagreeing with its own count.
        "sit-valid-map" => {
            dev.read_block(u64::from(geo.sit_blkaddr), &mut block).map_err(|e| format!("corrupt: {e}"))?;
            block[2] ^= 0x0f;
            dev.write_block(u64::from(geo.sit_blkaddr), &block).map_err(|e| format!("corrupt: {e}"))?;
        }
        // A byte inside the checkpoint block, so its CRC no longer describes it.
        "checkpoint-body" => {
            dev.read_block(u64::from(geo.cp_blkaddr), &mut block).map_err(|e| format!("corrupt: {e}"))?;
            block[0x10] ^= 0xa5;
            dev.write_block(u64::from(geo.cp_blkaddr), &block).map_err(|e| format!("corrupt: {e}"))?;
        }
        // **The root inode's node block**, found the way a reader finds it: through the NAT *with the journal
        // applied*.  Corrupting the NAT area instead was a case that tested nothing -- the checkpoint's NAT
        // journal overrides the area, exactly as the SIT journal overrides the SIT.
        //
        // `i_mode` (offset 0) zeroed: the inode stops being a file, a directory or anything else.
        "root-inode-block" => {
            let addr = root_inode_block(&dev, &geo, &ck)?;
            dev.read_block(u64::from(addr), &mut block).map_err(|e| format!("corrupt: {e}"))?;
            block[0] = 0;
            block[1] = 0;
            dev.write_block(u64::from(addr), &block).map_err(|e| format!("corrupt: {e}"))?;
        }
        // `i_links` (offset 12, asserted in the layout test next to its measured neighbours) set to zero: an
        // inode that nothing can reach by reference counting, while the tree still walks to it.
        "root-inode-links" => {
            let addr = root_inode_block(&dev, &geo, &ck)?;
            dev.read_block(u64::from(addr), &mut block).map_err(|e| format!("corrupt: {e}"))?;
            block[f2fs_core::I_LINKS_OFFSET..f2fs_core::I_LINKS_OFFSET + 4].copy_from_slice(&0u32.to_le_bytes());
            dev.write_block(u64::from(addr), &block).map_err(|e| format!("corrupt: {e}"))?;
        }
        // The **child's dentry hash**, so a lookup stops finding a file that is still there.  The route is the
        // one a reader takes: root inode (NAT + journal) -> `i_addr[0]` -> the dentry block -> the second slot,
        // which is the first real name (slot 0 is ".").  Only the hash changes; the name and inode stay, so
        // this is an entry that cannot be found rather than an entry that is missing.
        "dentry-hash" => {
            let addr = root_inode_block(&dev, &geo, &ck)?;
            dev.read_block(u64::from(addr), &mut block).map_err(|e| format!("corrupt: {e}"))?;
            let mut dir_block = vec![0u8; f2fs_core::BLK_SIZE];
            let first = u32::from_le_bytes(
                block[f2fs_core::I_ADDR_OFFSET..f2fs_core::I_ADDR_OFFSET + 4]
                    .try_into()
                    .expect("four bytes"),
            );
            if first == 0 || first == u32::MAX {
                return Err("corrupt: the root has no dentry block (not a small directory?)".into());
            }
            dev.read_block(u64::from(first), &mut dir_block).map_err(|e| format!("corrupt: {e}"))?;
            // Slots are ".", "..", then the real names: slot 2 is the first child.  Slot 1 is the root's own
            // parent, a self-reference, and corrupting it changes nothing a checker can see.
            let slot = f2fs_core::DENTRY_OFF + 2 * f2fs_core::F2FS_SLOT_LEN;
            if slot + 8 > dir_block.len() {
                return Err("corrupt: the dentry slot is outside the block".into());
            }
            dir_block[slot + 4] ^= 0xff;                                   // u32 hash at +4
            dev.write_block(u64::from(first), &dir_block).map_err(|e| format!("corrupt: {e}"))?;
        }
        // **The symlink's recorded target.**  `sload.f2fs` preserves a symlink, and a short target is a
        // *fast* symlink: the bytes live in the inode's inline area and `i_size` is the target's length.
        // Corrupting the length past the inline capacity makes the two halves of that record contradict each
        // other -- the inode says there are more target bytes than the area that holds them can contain, and
        // a reader that trusts the length gets a target that is partly zeros.  Both halves come from the core:
        // the target bytes from `readlink`, the capacity from `max_inline_data`.
        "symlink-target" => {
            let fs = F2fs::mount(&dev).map_err(|e| format!("corrupt: {e}"))?;
            let link = fs
                .lookup_path("link")
                .map_err(|e| format!("corrupt: no `link` in the image: {e}"))?;
            if !link.is_symlink() {
                return Err("corrupt: `link` is not a symlink; the base image is not the one this class expects".into());
            }
            if !link.i.has_inline_data() {
                return Err("corrupt: `link`'s target is not stored inline, so this class does not apply".into());
            }
            let target = fs.readlink(&link).map_err(|e| format!("corrupt: {e}"))?;
            // Precondition: the recorded length really is the target's length, so changing it is a lie about
            // *this* target rather than about some other field.
            if link.size() != target.len() as u64 {
                return Err(format!(
                    "corrupt: `link` records {} bytes but its target is {} bytes; not the shape this class expects",
                    link.size(),
                    target.len()
                )
                .into());
            }
            let cap = link.max_inline_data() as u64;
            let recorded = cap + 1;
            if recorded <= target.len() as u64 {
                return Err(format!(
                    "corrupt: `link`'s target ({} bytes) already reaches the length {recorded} this class would record",
                    target.len()
                )
                .into());
            }
            mutate_inode(&dev, &link, |i| i.i_size = recorded)?;
            // The corrupted length must reach a reader as a length past the capacity.
            let fs = F2fs::mount(&dev).map_err(|e| format!("corrupt: {e}"))?;
            let after = fs
                .lookup_path("link")
                .map_err(|e| format!("corrupt: `link` vanished: {e}"))?;
            if after.size() != recorded || after.max_inline_data() as u64 != cap {
                return Err("corrupt: the symlink's recorded length did not take".into());
            }
        }
        // **A data block address past the end of the volume.**  A file's first data pointer is pointed at the
        // first block *after* the volume: it is not a hole, not free space, and not an address this volume
        // has.  The index is the core's (`inode_addr_index`), and the address is the geometry's own block
        // count -- which is checked against `is_main_addr` rather than assumed to be outside.
        "block-address-past-end" => {
            let fs = F2fs::mount(&dev).map_err(|e| format!("corrupt: {e}"))?;
            let file = fs
                .lookup_path("data.bin")
                .map_err(|e| format!("corrupt: no `data.bin` in the image: {e}"))?;
            if !file.is_file() {
                return Err("corrupt: `data.bin` is not a regular file".into());
            }
            if file.i.has_inline_data() {
                return Err("corrupt: `data.bin` is stored inline, so it has no data-block address to point past the end".into());
            }
            if file.size() == 0 {
                return Err("corrupt: `data.bin` is empty, so it has no data-block address".into());
            }
            let idx = f2fs_core::data::inode_addr_index(&file.i, 0)
                .ok_or("corrupt: `data.bin` has no address slot for block 0")?;
            let past = u32::try_from(geo.block_count)
                .map_err(|_| format!("corrupt: the volume's {} blocks do not fit a block address", geo.block_count))?;
            if geo.is_main_addr(past) {
                return Err(format!("corrupt: block {past} is inside the main area, so it is not past the end").into());
            }
            mutate_inode(&dev, &file, |i| i.i_addr[idx] = past)?;
            // A reader must now map block 0 to the past-end address; `data_blkaddr` is the mapping the read
            // path uses, so this is the same value a `cat` would try to read.
            let fs = F2fs::mount(&dev).map_err(|e| format!("corrupt: {e}"))?;
            let after = fs
                .lookup_path("data.bin")
                .map_err(|e| format!("corrupt: `data.bin` vanished: {e}"))?;
            if fs.data_blkaddr(&after, 0).map_err(|e| format!("corrupt: {e}"))? != past {
                return Err("corrupt: the data-block address did not take".into());
            }
        }
        // Half the image: the volume is shorter than the superblock's own segment count requires.
        "truncate" => {
            drop(block);
            let f = std::fs::OpenOptions::new().write(true).open(path)?;
            let len = f.metadata()?.len();
            f.set_len(len / 2)?;
            return Ok(());
        }
        // The list is spelled out here rather than derived, and deliberately adjacent to the arms it
        // describes: an arm added without a word here shows up in the same diff.  It is also the one
        // place the help text and the "missing --class" error read from, so a name cannot be documented
        // and unreachable -- `every_documented_class_is_reachable` fails if it is.
        other => {
            return Err(format!(
                "corrupt: unknown class {other}\n\
                 \x20 known classes: {}",
                CORRUPT_CLASSES.join(", ")
            )
            .into())
        }
    }
    let _ = blk;
    Ok(())
}

/// Read-only consistency audit -- the `f2chk` seed: reports every problem it finds and repairs nothing.
///
/// Checks the invariants that need no repair machinery to *detect*: the SIT against the checkpoint, the
/// directory tree for duplicate and dangling names, every inode's link count against the entries that
/// reference it, every inode's inline payload against the inline capacity, and every block an inode points at
/// being a live main-area block.
///
/// Returns the number of problems found, so a caller can set an exit status.  The checks are read-only on
/// purpose: a tool that only inspects is safe to run on a volume whose state you are trying to understand.
///
/// # Errors
/// I/O, or a volume that cannot be mounted at all, plus [`f2fs_core::Error::NeedsRepair`] when the checkpoint
/// counters disagree with the SIT.
///
/// **`repair` cannot settle that case today, and the sentence that used to sit here said it could.**  The
/// diagnostic is real and `repair` *should* accept it: the core reads the SIT through
/// [`f2fs_core::Sit::load_observed`] when the writer is repairing (`mutate.rs:343`), precisely so derived
/// counters can be reconciled without touching a data block.  What blocks it is `repair`'s own pre-check,
/// which treats every `Err` from `check` as "the volume cannot be checked" -- so the one diagnostic that
/// means "this is exactly what repair is for" is the one it refuses.  Recorded in `STATUS.md` as an open
/// defect rather than changed here, because no fixture produces a counters disagreement yet and a
/// behaviour change without one would be unverifiable.
pub fn check(dev: &dyn BlockDevice, out: &mut dyn Write) -> CliResult<usize> {
    Ok(check_report(dev, out)?.problems)
}

/// What [`check_report`] found, split by what a repair may act on.
///
/// `problems` is every finding, printed as before.  `structural` counts the ones a repair must refuse:
/// a dangling dentry, a bad link count, an unreadable inode.  The **inode counter** mismatch is not
/// structural -- the counter is derived state, and `Writer::open_repairing` now derives it from a tree
/// walk -- so a volume whose only finding is that counter can be repaired instead of refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckReport {
    /// Every problem found.
    pub problems: usize,
    /// The subset a repair must refuse.
    pub structural: usize,
}

pub fn check_report(dev: &dyn BlockDevice, out: &mut dyn Write) -> CliResult<CheckReport> {
    let fs = F2fs::mount(dev)?;
    let g = *fs.geometry();
    let sit = Sit::load(dev, &g, fs.checkpoint())?;
    let mut problems = 0usize;
    // Findings the repair may act on (the inode counter); everything else is structural.
    let mut counter_problems = 0usize;
    let mut report = |problems: &mut usize, msg: String| {
        *problems += 1;
        let _ = writeln!(out, "problem: {msg}");
    };

    // 1. The SIT must agree with the checkpoint.  `Sit::load` enforces this, but
    //    stating it in the report is what makes the audit readable.
    let sit_total = sit.valid_blocks();
    if sit_total != fs.checkpoint().raw.valid_block_count {
        report(
            &mut problems,
            format!(
                "SIT says {sit_total} live blocks, the checkpoint says {}",
                fs.checkpoint().raw.valid_block_count
            ),
        );
    }

    // 2. Walk the tree, counting how many entries reference each inode and how many
    //    subdirectories each directory has.
    let root_ino = fs.root_ino();
    let mut referenced: std::collections::BTreeMap<u32, u32> = Default::default();
    let mut subdirs: std::collections::BTreeMap<u32, u32> = Default::default();
    let mut seen: std::collections::BTreeSet<u32> = Default::default();
    let mut stack = vec![(root_ino, String::from("/"))];
    let mut nodes = 0usize;
    let mut bytes = 0u64;
    while let Some((ino, path)) = stack.pop() {
        let inode = match fs.inode(ino) {
            Ok(i) => i,
            Err(e) => {
                report(&mut problems, format!("{path}: inode {ino} unreadable: {e}"));
                continue;
            }
        };
        // **A directory may be reached exactly once; a file with two names has not been reached twice.**
        // Two entries naming one inode is a hard link -- legal, and its count is checked against `i_links`
        // in step 4 -- so the old unconditional report here made `f2fsnt check` fail **every** hard-linked
        // volume while `fsck.f2fs` accepted the same image.  A directory reached twice is still corruption:
        // it has one parent by definition, and a second path to it is the cycle a walker must not follow.
        // Two questions, not one: **is this inode new** (which the count needs, so a hard link does not
        // inflate it) and **has a directory been reached twice** (which is corruption).  The old code
        // answered both with one `seen` insert, so a hard link was reported as a duplicate reach *and*
        // counted as a second inode against the checkpoint's total.
        let first_visit = seen.insert(ino);
        if inode.is_dir() && !first_visit {
            report(&mut problems, format!("{path}: directory inode {ino} is reachable twice"));
            continue;
        }
        if first_visit {
            nodes += 1;
        }
        // A node with no file type is not a file, a directory or anything else a tree can contain: `i_mode`'s
        // type bits are zero.  `fsck.f2fs` calls this an unreachable-NAT and SIT-bitmap failure; from the tree's
        // side it is simply an inode that cannot be classified, which is the cheaper and more direct report.
        if inode.file_type() == f2fs_core::FileType::Unknown {
            report(
                &mut problems,
                format!("{path}: inode {ino} has no file type (i_mode {:#o})", inode.mode()),
            );
        }
        if inode.links() == 0 {
            report(&mut problems, format!("{path}: inode {ino} has no links"));
        }
        // **Inline content cannot be longer than the inline area.**  A fast symlink's target *is* inline
        // content (`i_size` is the target's length), so an inode that claims more inline bytes than its
        // `i_addr` tail holds is lying about where its payload is.  This is the format's rule, not a
        // preference: `fsck.f2fs` asserts it as `wrong inline size` (measured: it fails at 3489 bytes and
        // passes at 3488 on a 64 MiB image), and the oracle suite already asserts the same invariant on a
        // real fixture (`inline_data_flag_implies_the_size_fits`).
        if inode.i.has_inline_data() {
            let cap = inode.max_inline_data() as u64;
            if inode.size() > cap {
                report(
                    &mut problems,
                    format!(
                        "{path}: inode {ino} claims {} inline bytes, but the inline area holds at most {cap}",
                        inode.size()
                    ),
                );
            }
        }
        bytes += inode.size();
        // 3. Every block the inode points at must be live in the SIT.
        //
        // Two rules of the format decide what may be checked here, and getting
        // either wrong makes the audit cry wolf -- as this one did on a real
        // `sload.f2fs` image before it was corrected:
        //
        // * **`i_addr` is not always an address array.**  A symlink stores its
        //   target there as bytes, an inline-data file stores its content, and an
        //   inline-dentry directory stores its entries.  Reading those as block
        //   addresses invents blocks; it looked harmless only because
        //   `is_block_valid` *errors* on an absurd address rather than returning
        //   false, so the problem was silently swallowed.
        // * **A missing address is legal twice over.**  A sparse file may have a
        //   hole, and a hashed directory (`i_current_depth > 1`) leaves one address
        //   slot empty per bucket group -- a real 600-entry directory has
        //   `i_addr[3] == 0` with blocks either side of it.  Demanding one address
        //   per block the size implies reports those as defects.
        let uses_addresses = (inode.is_file() || inode.is_dir())
            && !inode.is_symlink()
            && !inode.i.has_inline_data()
            && !inode.i.has_inline_dentry();
        if uses_addresses {
            let implied = inode.size().div_ceil(BLK_SIZE as u64);
            let direct = u64::from(inode.addrs_per_inode());
            for b in 0..implied.min(direct) {
                match fs.data_blkaddr(&inode, b) {
                    // A hole, an unused bucket slot, or `NEW_ADDR` (reserved for a block this volume has not
                    // written yet, which a reader treats as a hole).  None of them is an address to validate.
                    Ok(addr) if addr == NULL_ADDR || addr == NEW_ADDR => {}
                    Ok(addr) => match sit.is_block_valid(&g, addr) {
                        Ok(true) => {}
                        Ok(false) => report(
                            &mut problems,
                            format!("{path}: block {b} at {addr} is not live in the SIT"),
                        ),
                        // An address outside the main area is not "not live" -- it is not an address this
                        // volume has, and `is_block_valid` says so by *erroring*.  The `if let Ok(false)` this
                        // replaces swallowed exactly that case, so a data pointer past the end of the volume
                        // audited clean while every read of it failed.
                        Err(_) => report(
                            &mut problems,
                            format!(
                                "{path}: block {b} at {addr} is outside the main area, which starts at {}",
                                g.main_blkaddr
                            ),
                        ),
                    },
                    Err(e) => report(&mut problems, format!("{path}: block {b}: {e}")),
                }
            }
        }
        if !inode.is_dir() {
            continue;
        }
        let mut entries = Vec::new();
        if let Err(e) = fs.readdir(&inode, |e| {
            entries.push(e);
            Ok(())
        }) {
            report(&mut problems, format!("{path}: cannot list: {e}"));
            continue;
        }
        let mut names: std::collections::BTreeMap<String, u32> = Default::default();
        // A directory must contain `.` and `..`: F2FS stores them, and the VFS skips
        // them, so their absence is a real defect rather than a synthetic omission.
        let mut dots = 0;
        for e in &entries {
            if f2fs_core::nt::is_dot_entry(&e.name) {
                dots += 1;
                continue;
            }
            let name = decode_name(&e.name);
            if let Some(first) = names.insert(name.clone(), e.ino) {
                report(
                    &mut problems,
                    format!("{path}: {name:?} appears twice (inodes {first} and {})", e.ino),
                );
            }
            *referenced.entry(e.ino).or_insert(0) += 1;
            match fs.inode(e.ino) {
                Ok(child) => {
                    if child.is_dir() {
                        *subdirs.entry(ino).or_insert(0) += 1;
                    }
                    stack.push((e.ino, join(&path, &name)));
                }
                Err(_) => report(
                    &mut problems,
                    format!("{path}: {name:?} points at inode {}, which does not exist", e.ino),
                ),
            }
        }
        if dots != 2 {
            report(
                &mut problems,
                format!("{path}: {dots} of the two dot entries are present"),
            );
        }
    }

    // 4. Link counts.  A directory's count is 2 (`.` plus its own name) plus one per
    //    subdirectory, whose `..` points back at it; anything else is the number of
    //    entries naming it.
    for (ino, count) in &referenced {
        let Ok(inode) = fs.inode(*ino) else { continue };
        let expected = if inode.is_dir() {
            2 + subdirs.get(ino).copied().unwrap_or(0)
        } else {
            *count
        };
        if inode.links() != expected {
            report(
                &mut problems,
                format!(
                    "inode {ino}: link count is {}, the tree implies {expected}",
                    inode.links()
                ),
            );
        }
    }
    if !referenced.contains_key(&root_ino) {
        // The root is only reachable as the root; its count is checked below.
        let root = fs.inode(root_ino)?;
        let expected = 2 + subdirs.get(&root_ino).copied().unwrap_or(0);
        if root.links() != expected {
            report(
                &mut problems,
                format!(
                    "root: link count is {}, the tree implies {expected}",
                    root.links()
                ),
            );
        }
    }

    // **An inode the tree cannot reach.**  The checkpoint counts the inodes it believes are live; the walk
    // counts the ones actually reachable from the root.  When they disagree, a node is held that no name points
    // at -- which is what a corrupted dentry hash looks like from here: the file is present and unfindable.
    let claimed = fs.checkpoint().raw.valid_inode_count;
    if nodes as u64 != u64::from(claimed) {
        // **Derived state, not damage.**  `Writer::open_repairing` counts the tree and rewrites the
        // counter, so this finding is reported but is not a reason to refuse a repair.
        problems += 1;
        counter_problems += 1;
        let _ = writeln!(
            out,
            "problem: the tree reaches {nodes} inodes, the checkpoint claims {claimed}"
        );
    }

    writeln!(
        out,
        "checked {nodes} inodes, {bytes} bytes, {sit_total} live blocks in {} segments",
        g.segment_count_main
    )?;
    if problems == 0 {
        writeln!(out, "no problems found")?;
    } else {
        writeln!(out, "{problems} problem(s) found")?;
    }
    Ok(CheckReport { problems, structural: problems - counter_problems })
}

/// Extracts a file, or a whole tree, under `dest`.
///
/// Names come from the volume and are therefore **untrusted**: a crafted volume can
/// contain `..` or an absolute-looking name.  Every component is taken as a single
/// path element and `..`/`.` are skipped, so nothing can be written outside `dest`.
///
/// Returns the number of files written.
///
/// # Errors
/// A missing source path, or any I/O failure while writing the destination.
pub fn extract(dev: &dyn BlockDevice, path: &str, dest: &Path) -> CliResult<usize> {
    let fs = F2fs::mount(dev)?;
    let inode = fs.lookup_path(path)?;
    std::fs::create_dir_all(dest)?;
    let mut written = 0usize;
    if inode.is_dir() {
        extract_dir(&fs, &inode, dest, &mut written)?;
    } else {
        write_file(&fs, &inode, dest, &mut written)?;
    }
    Ok(written)
}

fn extract_dir(fs: &F2fs<'_>, dir: &Inode, dest: &Path, written: &mut usize) -> CliResult<()> {
    let mut entries = Vec::new();
    fs.readdir(dir, |e| {
        entries.push(e);
        Ok(())
    })?;
    for e in entries {
        if f2fs_core::nt::is_dot_entry(&e.name) {
            continue;
        }
        let name = safe_component(&e.name)
            .ok_or_else(|| format!("refusing a name that is not a single path element: {e:?}"))?;
        let child = fs.inode(e.ino)?;
        let target = dest.join(&name);
        if child.is_dir() {
            std::fs::create_dir_all(&target)?;
            extract_dir(fs, &child, &target, written)?;
        } else {
            write_file(fs, &child, &target, written)?;
        }
    }
    Ok(())
}

fn write_file(fs: &F2fs<'_>, inode: &Inode, target: &Path, written: &mut usize) -> CliResult<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = if inode.is_symlink() {
        fs.readlink(inode)?
    } else {
        fs.read_all(inode)?
    };
    std::fs::write(target, &bytes)?;
    *written += 1;
    Ok(())
}

/// A name that is safe to use as one path component, or `None`.
///
/// Rejects the empty name and names containing a separator, and refuses `.`/`..`,
/// which are the two ways a filesystem name can escape a destination directory.
#[must_use]
pub fn safe_component(name: &[u8]) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let s = decode_name(name);
    if s == "." || s == ".." || s.contains('/') || s.contains('\\') || s.contains('\0') {
        return None;
    }
    Some(s)
}

/// Decodes an on-disk name for display, keeping it printable.
#[must_use]
pub fn decode_name(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The geometry of a device, for a caller that wants to plan without mounting.
///
/// # Errors
/// A device with no usable superblock.
pub fn geometry(dev: &dyn BlockDevice) -> CliResult<Geometry> {
    Ok(Superblock::read(dev)?.geometry)
}

/// A `PathBuf` for `dest` joined with one safe name, for callers that need it.
///
/// # Errors
/// If the name is not a single safe path element.
pub fn safe_join(dest: &Path, name: &[u8]) -> CliResult<PathBuf> {
    safe_component(name)
        .map(|n| dest.join(n))
        .ok_or_else(|| format!("unsafe name: {}", decode_name(name)).into())
}

/// `f2fsnt install` — everything an installer has to do, in one command.
///
/// The pieces live in `f2fs-install` and are tested there: the plan (alignment and the formatter's
/// floor), the partition table, the formatted volume, the payload copy, the boot files, and the
/// read-back that turns "it worked" into a measurement.  This function is the wiring, and its job is to
/// stop at the first thing that is wrong with a sentence the user can act on.
///
/// # Errors
/// An error whose message names the step that failed and why.
pub fn install(
    image: &std::path::Path,
    payload: &std::path::Path,
    boot_files: Option<&std::path::Path>,
    align: Option<u64>,
    verify_only: bool,
    out: &mut dyn Write,
) -> CliResult<()> {
    use f2fs_install::{Geometry, DEFAULT_BOOT_BYTES, SEGMENT_BYTES};

    let dev = f2fs_host::FileDevice::open(image, true).map_err(|e| format!("{e}"))?;
    let bytes = dev.block_count() * f2fs_core::BLK_SIZE as u64;
    let geometry = Geometry {
        bytes,
        optimal_io_size: align.unwrap_or(0),
        physical_block_size: 4096,
    };
    let plan = f2fs_install::plan(&geometry, DEFAULT_BOOT_BYTES)
        .map_err(|e| format!("cannot lay out a {bytes}-byte image: {e}"))?;

    let _ = writeln!(
        out,
        "layout: boot {:#x}..{:#x} ({} bytes), volume {:#x}..{:#x} ({} bytes, {} segments), align {}",
        plan.boot_offset,
        plan.boot_offset + plan.boot_bytes,
        plan.boot_bytes,
        plan.f2fs_offset,
        plan.f2fs_offset + plan.f2fs_bytes,
        plan.f2fs_bytes,
        plan.f2fs_bytes / SEGMENT_BYTES,
        plan.align
    );

    if !verify_only {
        f2fs_install::install(&dev, &plan, "F2FSBOOT", "F2FSDATA")
            .map_err(|e| format!("partition table or format failed: {e}"))?;
        let _ = writeln!(out, "formatted the volume");

        let copied = f2fs_install::populate::populate(&dev, &plan, payload)
            .map_err(|e| format!("copying {payload:?} failed: {e}"))?;
        let _ = writeln!(
            out,
            "copied {} directories and {} files ({})",
            copied.directories, copied.files, copied.bytes
        );

        if let Some(dir) = boot_files {
            let scratch = image.with_extension("install-scratch");
            // The tools are optional: without mtools the payload half still installs, and the report
            // says so rather than pretending the loader is in place.
            match f2fs_install::boot::Tools::discover() {
                Ok(tools) => {
                    let installed =
                        f2fs_install::boot::install_boot_files(&dev, &plan, dir, &tools, &scratch)
                            .map_err(|e| format!("installing the boot files failed: {e}"))?;
                    let _ = writeln!(
                        out,
                        "boot files: {} ({}), bootable: {}",
                        installed.files.join(" "),
                        installed.bytes,
                        installed.bootable
                    );
                    if !installed.bootable {
                        let _ = writeln!(
                            out,
                            "note: the boot partition has no volume boot record yet; a BIOS boot needs \
                             FreeLoader's VBR merged in (see docs/freeldr-f2fs.md)"
                        );
                    }
                }
                Err(e) => {
                    let _ = writeln!(out, "boot files SKIPPED: {e}");
                }
            }
        }
    }

    let report = f2fs_install::verify::verify(&dev, &plan, payload)
        .map_err(|e| format!("verification could not run: {e}"))?;
    for check in &report.checks {
        let _ = writeln!(
            out,
            "  [{}] {}: {}",
            if check.ok { "ok" } else { "FAIL" },
            check.name,
            check.detail
        );
    }
    if !report.ok() {
        return Err(format!(
            "{} check(s) failed; the image is not bootable as installed",
            report.failures().count()
        )
        .into());
    }
    let _ = writeln!(out, "verified: every check held");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2fs_core::blockdev::VecDevice;
    use f2fs_core::format::{format, FormatOptions};
    use f2fs_host::FileDevice;

    fn volume() -> VecDevice {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = f2fs_core::Writer::open(&dev).unwrap();
        let sub = w.mkdir(3, b"sub").unwrap();
        w.commit().unwrap();
        let mut w = f2fs_core::Writer::open(&dev).unwrap();
        w.create_file(3, b"hello.txt", b"hello, world\n").unwrap();
        w.create_file(sub, b"deep.bin", &vec![0x7E; 9000]).unwrap();
        w.commit().unwrap();
        dev
    }

    /// A hard link is a second **name**, not a second copy, and `check` must accept it.
    ///
    /// Measured on a guest: a volume carrying a hard link made `f2fsnt check` report "inode N is
    /// reachable twice" while `fsck.f2fs` accepted the same image -- the tool failing a volume the
    /// reference considers correct.  Two entries naming one inode is legal, and its link count is what
    /// says so; a *directory* reached twice is the corruption the old check was written for.
    #[test]
    fn a_hard_link_is_not_a_duplicate_reach() {
        let dev = volume();
        let ino = {
            let fs = f2fs_core::F2fs::mount(&dev).unwrap();
            let root = fs.inode(fs.root_ino()).unwrap();
            fs.lookup(&root, b"hello.txt", false).unwrap().expect("the fixture file")
        };
        let mut w = f2fs_core::Writer::open(&dev).unwrap();
        w.link(ino, 3, b"hello-link.txt").unwrap();
        w.commit().unwrap();

        let mut out = Vec::new();
        let problems = check(&dev, &mut out).expect("the volume checks");
        assert_eq!(problems, 0, "a hard link is not a problem:\n{}", text(&out));
    }

    /// `--verify` means "install **and** verify"; `--verify-only` means "do not touch the image".
    ///
    /// The flag used to be read the other way round, so the documented `install --verify` skipped the
    /// install and then failed to mount a file nobody had written -- which reads as a broken verifier
    /// rather than as a flag that did not do what its own usage line said.
    #[test]
    fn verify_only_does_not_write_and_verify_does() {
        let dir = std::env::temp_dir().join(format!("f2fsnt-verify-flag-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("payload")).unwrap();
        std::fs::write(dir.join("payload/one.txt"), b"one\n").unwrap();
        let payload = dir.join("payload");

        // verify-only on an image that was never installed: it must not install, and it must say why.
        let blank = dir.join("blank.img");
        let f = std::fs::File::create(&blank).unwrap();
        f.set_len(256 << 20).unwrap();
        drop(f);
        let mut out = Vec::new();
        let err = install(&blank, &payload, None, None, true, &mut out)
            .expect_err("verify-only cannot mount an image it did not write");
        assert!(
            err.to_string().contains("verification could not run"),
            "unexpected error: {err}"
        );

        // install + verify: the same image is written and every check holds.
        let mut out = Vec::new();
        install(&blank, &payload, None, None, false, &mut out).expect("the install succeeds");
        assert!(text(&out).contains("verified: every check held"), "{}", text(&out));

        std::fs::remove_dir_all(&dir).ok();
    }

    fn text(out: &[u8]) -> String {
        String::from_utf8_lossy(out).into_owned()
    }

    #[test]
    fn mode_strings_match_ls() {
        assert_eq!(mode_string(0o040755), "drwxr-xr-x");
        assert_eq!(mode_string(0o100644), "-rw-r--r--");
        assert_eq!(mode_string(0o120777), "lrwxrwxrwx");
        assert_eq!(mode_string(0o100600), "-rw-------");
        assert_eq!(mode_string(0o010000), "p---------");
    }

    #[test]
    fn uuid_rendering_swaps_the_first_three_groups() {
        // A UUID whose bytes are in order, so the swap is visible: the printed form
        // is the byte order Windows and `dump.f2fs` use.
        let mut u = [0u8; 16];
        for (i, b) in u.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert_eq!(uuid_string(&u), "03020100-0504-0706-0809-0a0b0c0d0e0f");
    }

    #[test]
    fn info_reports_the_geometry_it_was_given() {
        let dev = volume();
        let mut out = Vec::new();
        info(&dev, &mut out).unwrap();
        let s = text(&out);
        assert!(s.contains("uuid           :"), "{s}");
        assert!(s.contains("cleanly unmounted"), "a formatted volume is clean: {s}");
        assert!(s.contains("compacted summaries"), "{s}");
        assert!(s.contains("capacity       : "), "{s}");
        assert!(s.contains("free segments  : "), "{s}");
    }

    #[test]
    fn ls_lists_a_directory_and_recurses() {
        let dev = volume();
        let mut out = Vec::new();
        ls(&dev, "", false, &mut out).unwrap();
        let flat = text(&out);
        assert!(flat.contains("hello.txt"), "{flat}");
        assert!(flat.contains("sub"), "{flat}");
        assert!(!flat.contains("deep.bin"), "not recursive: {flat}");
        // The dot entries are real but are never listed.
        assert!(!flat.contains(" drwxr-xr-x") || !flat.contains(" .\n"), "{flat}");
        assert!(!flat.contains(" .."), "{flat}");

        let mut deep = Vec::new();
        ls(&dev, "", true, &mut deep).unwrap();
        let s = text(&deep);
        assert!(s.contains("/sub/deep.bin"), "recursive: {s}");
        assert!(s.contains("-rw-r--r--"), "{s}");

        // A single file lists as one line.
        let mut one = Vec::new();
        ls(&dev, "hello.txt", false, &mut one).unwrap();
        assert_eq!(text(&one).lines().count(), 1);
        assert!(text(&one).contains("hello.txt"));

        // A missing path is an error, not an empty listing.
        assert!(ls(&dev, "absent", false, &mut Vec::new()).is_err());
    }

    #[test]
    fn cat_returns_exactly_the_content() {
        let dev = volume();
        let mut out = Vec::new();
        cat(&dev, "hello.txt", &mut out).unwrap();
        assert_eq!(out, b"hello, world\n");
        // A nine-kilobyte file comes back with all of its bytes, which exercises the
        // block path rather than the inline one.
        let mut big = Vec::new();
        cat(&dev, "sub/deep.bin", &mut big).unwrap();
        assert_eq!(big.len(), 9000);
        assert!(big.iter().all(|b| *b == 0x7E));
        // A directory has no content.
        assert!(cat(&dev, "sub", &mut Vec::new()).is_err());
    }

    #[test]
    fn stat_prints_the_inode_it_resolved() {
        let dev = volume();
        let mut out = Vec::new();
        stat(&dev, "sub/deep.bin", &mut out).unwrap();
        let s = text(&out);
        assert!(s.contains("path      : sub/deep.bin"), "{s}");
        assert!(s.contains("size      : 9000 bytes"), "{s}");
        assert!(s.contains("blocks    : 4"), "its node block and three data blocks: {s}");
        assert!(s.contains("links     : 1"), "{s}");
    }

    #[test]
    fn xattr_reports_none_rather_than_failing() {
        let dev = volume();
        let mut out = Vec::new();
        xattr(&dev, "hello.txt", &mut out).unwrap();
        assert!(text(&out).contains("no extended attributes"), "{}", text(&out));
    }

    /// The audit must pass on a volume this implementation built, and must *report*
    /// a volume it broke -- otherwise it is a check that cannot fail.
    #[test]
    fn check_passes_on_a_good_volume_and_catches_a_broken_link_count() {
        let dev = volume();
        let mut out = Vec::new();
        let problems = check(&dev, &mut out).unwrap();
        assert_eq!(problems, 0, "a volume we built must audit clean:\n{}", text(&out));
        assert!(text(&out).contains("no problems found"));

        // Break it: give a file a link count nobody references.
        let sb = Superblock::read(&dev).unwrap();
        let ck = Checkpoint::read(&dev, &sb).unwrap();
        let nat = f2fs_core::nat::Nat::empty();
        let entry = nat.entry(&dev, &sb.geometry, &ck, 4).unwrap();
        let mut block = vec![0u8; BLK_SIZE];
        dev.read_block(u64::from(entry.block_addr), &mut block).unwrap();
        block[12] = 7; // i_links
        dev.write_block(u64::from(entry.block_addr), &block).unwrap();

        let mut out = Vec::new();
        let problems = check(&dev, &mut out).unwrap();
        assert!(problems >= 1, "a wrong link count must be reported:\n{}", text(&out));
        assert!(text(&out).contains("link count is 7"), "{}", text(&out));
    }

    /// The bounds of `i_addr` and `i_nid`, pinned rather than re-derived at a call site.
    ///
    /// The `block-address-past-end` corruption names a data pointer by index, so the index space has to be
    /// stated here: 923 direct pointers, then five `i_nid` levels selected by sentinels that begin one past
    /// the direct array.  The *usable* direct count is smaller when extra attributes or an inline-xattr tail
    /// are reserved, and those two reservations are exactly what separate it from the array length -- that
    /// identity is the honest bound, not "923 is the number of pointers this file has".
    #[test]
    fn i_addr_and_i_nid_bounds_are_the_measured_layout() {
        let dev = volume();
        let fs = F2fs::mount(&dev).unwrap();
        let inode = fs.inode(3).unwrap();
        assert_eq!(inode.i.i_addr.len(), 923, "DEF_ADDRS_PER_INODE");
        assert_eq!(inode.i.i_nid.len(), 5, "DEF_NIDS_PER_INODE");

        let reserved = inode.layout.extra_isize_units as usize + inode.layout.inline_xattr_addrs as usize;
        assert_eq!(inode.addrs_per_inode() as usize + reserved, 923);

        // 924, not 923: the first sentinel is one past the last direct index, and `i_nid_for` subtracts
        // that base.  Each level is addressable through exactly one `i_nid` slot.
        let mut pin = inode.i;
        for (level, sentinel) in [
            (0usize, f2fs_core::layout::NODE_DIR1_BLOCK),
            (1, f2fs_core::layout::NODE_DIR2_BLOCK),
            (2, f2fs_core::layout::NODE_IND1_BLOCK),
            (3, f2fs_core::layout::NODE_IND2_BLOCK),
            (4, f2fs_core::layout::NODE_DIND_BLOCK),
        ] {
            assert_eq!(sentinel, 923 + 1 + u32::try_from(level).unwrap());
            pin.i_nid[level] = 100 + u32::try_from(level).unwrap();
            assert_eq!(pin.i_nid_for(sentinel).unwrap(), pin.i_nid[level]);
        }
    }

    /// Dump an in-memory volume to a file, because `corrupt` takes a path and must do real I/O.
    fn image_file(name: &str, dev: VecDevice) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("f2fsnt-{name}-{}.img", std::process::id()));
        std::fs::write(&path, dev.into_inner()).unwrap();
        path
    }

    /// A volume with the two shapes the new corruption classes need: `data.bin`, a 9000-byte file that
    /// therefore has real data-block pointers, and `link`, a **fast symlink** whose target is its inline
    /// content.
    ///
    /// `Writer` has no `create_symlink`, so the link is made the way the format defines one: an inline-data
    /// inode whose mode says `S_IFLNK`.  The mode is changed through the core's inode codec, and the assertion
    /// below is what keeps the fixture honest -- if the writer ever stopped storing the target inline, this
    /// volume would not be the one the class is about and the test would say so rather than pass.
    fn volume_with_data_and_link(name: &str) -> std::path::PathBuf {
        let dev = VecDevice::zeroed(16384);
        format(&dev, &FormatOptions::default()).unwrap();
        let mut w = f2fs_core::Writer::open(&dev).unwrap();
        w.create_file(3, b"data.bin", &vec![b'D'; 9000]).unwrap();
        w.create_file(3, b"link", b"target.txt").unwrap();
        w.commit().unwrap();

        let fs = F2fs::mount(&dev).unwrap();
        let link = fs.lookup_path("link").unwrap();
        assert!(link.i.has_inline_data(), "the fixture's target must be stored inline");
        let mut i = link.i;
        i.i_mode = 0o120_777;
        let mut bytes = link.node.bytes.clone();
        i.write(&mut bytes);
        dev.write_block(u64::from(link.node.blk_addr), &bytes).unwrap();

        // Now that the mode says symlink, the reader must hand back the target -- which is what makes the
        // inline bytes the *recorded target* rather than merely some file content.
        let fs = F2fs::mount(&dev).unwrap();
        let link = fs.lookup_path("link").unwrap();
        assert_eq!(fs.readlink(&link).unwrap(), b"target.txt");

        image_file(name, dev)
    }

    /// `symlink-target`: the recorded target length is pushed past the inline area that holds the target, so
    /// the two halves of the record contradict each other.  Both the change and the audit must be observed.
    #[test]
    fn corrupt_symlink_target_makes_the_recorded_length_impossible() {
        let path = volume_with_data_and_link("symlink-target");
        let (size_before, cap, target) = {
            let dev = FileDevice::open_read_only(&path).unwrap();
            let fs = F2fs::mount(&dev).unwrap();
            let link = fs.lookup_path("link").unwrap();
            (link.size(), link.max_inline_data() as u64, fs.readlink(&link).unwrap())
        };
        assert_eq!(target.as_slice(), b"target.txt");

        corrupt(&path, "symlink-target").unwrap();

        let dev = FileDevice::open_read_only(&path).unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let link = fs.lookup_path("link").unwrap();
        assert_eq!(size_before, target.len() as u64, "the fixture's length was the target's length");
        assert_eq!(link.size(), cap + 1, "the recorded length is now one past the inline capacity");
        assert!(link.size() > link.max_inline_data() as u64);
        // The target bytes are untouched: what was corrupted is the record of how long the target is.  The
        // reader now returns the inline area's bytes and a zero tail, which is exactly the contradiction.
        let read_back = fs.readlink(&link).unwrap();
        assert_eq!(&read_back[..target.len()], target.as_slice());
        assert_eq!(read_back.len() as u64, cap + 1);

        let mut out = Vec::new();
        let problems = check(&dev, &mut out).unwrap();
        let s = text(&out);
        assert!(problems >= 1, "the audit must report an inline payload past its capacity:\n{s}");
        assert!(s.contains("/link") && s.contains("inline bytes"), "{s}");
        let _ = std::fs::remove_file(&path);
    }

    /// `block-address-past-end`: a file's first data pointer names the first block after the volume.  The
    /// audit used to swallow this -- `is_block_valid` *errors* on a non-main address, and the old
    /// `if let Ok(false)` dropped the error -- so this test is as much about the fixed check as the class.
    #[test]
    fn corrupt_block_address_past_the_end_is_reported_by_the_audit() {
        let path = volume_with_data_and_link("block-past-end");
        let (inline, first_before) = {
            let dev = FileDevice::open_read_only(&path).unwrap();
            let fs = F2fs::mount(&dev).unwrap();
            let f = fs.lookup_path("data.bin").unwrap();
            (f.i.has_inline_data(), fs.data_blkaddr(&f, 0).unwrap())
        };
        assert!(!inline, "data.bin must have a data-block pointer for this class to corrupt one");

        corrupt(&path, "block-address-past-end").unwrap();

        let dev = FileDevice::open_read_only(&path).unwrap();
        let fs = F2fs::mount(&dev).unwrap();
        let f = fs.lookup_path("data.bin").unwrap();
        let past = fs.geometry().block_count;
        assert!(past > u64::from(first_before));
        assert_eq!(u64::from(fs.data_blkaddr(&f, 0).unwrap()), past, "block 0 now names a block past the end");

        let mut out = Vec::new();
        let problems = check(&dev, &mut out).unwrap();
        let s = text(&out);
        assert!(problems >= 1, "the audit must report a data pointer outside the main area:\n{s}");
        assert!(s.contains("/data.bin") && s.contains("outside the main area"), "{s}");
        let _ = std::fs::remove_file(&path);
    }

    /// A class that cannot apply must **fail**, never return success having changed nothing: a silent no-op
    /// reads as a passing case in the differential harness, which is the bug that harness now guards against.
    #[test]
    fn corrupt_refuses_a_class_the_image_cannot_carry() {
        // The plain fixture has no `data.bin` and no `link`.
        let path = image_file("no-target", volume());
        assert!(corrupt(&path, "block-address-past-end").is_err());
        assert!(corrupt(&path, "symlink-target").is_err());
        assert!(corrupt(&path, "no-such-class").is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn extract_refuses_names_that_escape_the_destination() {
        // The guard itself: a name that is not one component is rejected.
        assert_eq!(safe_component(b"fine.txt").as_deref(), Some("fine.txt"));
        assert_eq!(safe_component(b"."), None);
        assert_eq!(safe_component(b".."), None);
        assert_eq!(safe_component(b"a/b"), None);
        assert_eq!(safe_component(b"a\\b"), None);
        assert_eq!(safe_component(b""), None);
    }

    fn workspace_root() -> std::path::PathBuf {
        // Walk up from the crate until the workspace manifest, so the test does not
        // depend on being run from any particular directory.
        let mut dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        loop {
            let manifest = dir.join("Cargo.toml");
            if manifest.is_file() {
                if let Ok(text) = std::fs::read_to_string(&manifest) {
                    if text.contains("[workspace]") {
                        return dir;
                    }
                }
            }
            if !dir.pop() {
                return std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            }
        }
    }

    /// Collect a fixture tree as `/`-separated relative paths.
    fn walk_fixture(root: &Path) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        let mut stack = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
                out.push((rel.clone(), is_dir));
                if is_dir {
                    stack.push((e.path(), rel));
                }
            }
        }
        out.sort();
        out
    }

    /// The strongest check available for the tool: run it against a real
    /// `mkfs.f2fs` + `sload.f2fs` image and compare with the tree that image was
    /// built from.  Skipped when the oracle has not been built, like the host
    /// oracle tests.
    #[test]
    fn ls_and_cat_agree_with_the_real_image_and_its_fixture_tree() {
        let root = workspace_root();
        let image = root.join("oracle/img/f2fs-base.img");
        let fixture = root.join("oracle/fixture");
        if !image.is_file() || !fixture.is_dir() {
            eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
            return;
        }
        let dev = FileDevice::open_read_only(&image).unwrap();

        let mut listing = Vec::new();
        ls(&dev, "", true, &mut listing).unwrap();
        let text = String::from_utf8_lossy(&listing).into_owned();

        let mut checked = 0usize;
        let mut skipped = Vec::new();
        for (rel, is_dir) in walk_fixture(&fixture) {
            // `sload.f2fs` does not carry special files, which the host oracle tests
            // assert separately.
            if rel == "fifo" {
                skipped.push(rel);
                continue;
            }
            let needle = format!("/{rel}");
            let Some(line) = text.lines().find(|l| l.ends_with(&needle)) else {
                panic!("`ls -R` did not list {rel}\n{text}");
            };
            if is_dir {
                assert!(line.starts_with('d'), "{rel} should be a directory: {line}");
                continue;
            }
            // `symlink_metadata`, not `metadata`: the latter follows a symlink and
            // would compare the *target file's* size against the symlink's, which is
            // how this test first failed.
            let meta = std::fs::symlink_metadata(fixture.join(&rel)).unwrap();
            let fields: Vec<&str> = line.split_whitespace().collect();
            let size: u64 = fields[1].parse().unwrap_or(u64::MAX);
            if meta.file_type().is_symlink() {
                // F2FS stores a symlink's target as the inode's content, so its size
                // is the target's length -- and the mode must say it is a link.
                let target = std::fs::read_link(fixture.join(&rel)).unwrap();
                let want = target.to_string_lossy().len() as u64;
                assert_eq!(size, want, "{rel}: a symlink's size is its target's length\n{line}");
                assert!(line.starts_with('l'), "{rel} should be a symlink: {line}");
            } else {
                assert_eq!(size, meta.len(), "{rel}: listing size disagrees\n{line}");
            }
            checked += 1;
        }
        assert_eq!(skipped, vec![String::from("fifo")]);

        // And the content itself: `cat` must reproduce every regular file, which for
        // the multi-megabyte fixtures means the data-block path, not the inline one.
        let mut bytes = 0u64;
        for (rel, is_dir) in walk_fixture(&fixture) {
            if is_dir || rel == "fifo" {
                continue;
            }
            // Symlinks are read as links by `cat`, so compare against the link target.
            let path = fixture.join(&rel);
            let want = match std::fs::read_link(&path) {
                Ok(target) => target.to_string_lossy().into_owned().into_bytes(),
                Err(_) => std::fs::read(&path).unwrap(),
            };
            let mut got = Vec::new();
            cat(&dev, &rel, &mut got).unwrap_or_else(|e| panic!("cat {rel}: {e}"));
            assert_eq!(got, want, "cat {rel} disagrees with the fixture");
            bytes += got.len() as u64;
        }
        assert!(checked > 600, "only {checked} files checked");
        eprintln!("verified `ls -R` on {checked} files and `cat` on {bytes} bytes against the real image");
    }

    /// The audit must pass on a **real** `mkfs.f2fs` + `sload.f2fs` image.  That is
    /// what makes it a check rather than a nuisance: a healthy volume built by the
    /// reference tools has to audit clean, including a 600-entry hashed directory
    /// and every symlink form, or the audit is reporting the format's own rules as
    /// defects.
    #[test]
    fn the_audit_passes_on_a_real_image() {
        let root = workspace_root();
        let image = root.join("oracle/img/f2fs-base.img");
        if !image.is_file() {
            eprintln!("SKIP: build the oracle first (oracle/build-image.sh)");
            return;
        }
        let dev = FileDevice::open_read_only(&image).unwrap();
        let mut out = Vec::new();
        let problems = check(&dev, &mut out).unwrap();
        let text = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(problems, 0, "a healthy reference image must audit clean:\n{text}");
        assert!(text.contains("no problems found"), "{text}");
        // And it really did look at the tree, rather than returning early.
        assert!(text.contains("checked 62"), "{text}");
    }

    #[test]
    fn extract_writes_the_tree_under_the_destination() {
        let dev = volume();
        let dir = std::env::temp_dir().join(format!("f2fsnt-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written = extract(&dev, "", &dir).unwrap();
        assert_eq!(written, 2, "hello.txt and sub/deep.bin");
        assert_eq!(std::fs::read(dir.join("hello.txt")).unwrap(), b"hello, world\n");
        let deep = std::fs::read(dir.join("sub").join("deep.bin")).unwrap();
        assert_eq!(deep.len(), 9000);
        assert!(deep.iter().all(|b| *b == 0x7E));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every name in [`CORRUPT_CLASSES`] must reach an arm of `corrupt`, and the error for a name that
    /// does not must name all of them.
    ///
    /// This is the drift guard for a hand-written list: the list is what the help text and the two
    /// errors read, the `match` is what actually exists, and nothing in the type system connects them.
    /// Without this, adding a class to the list and forgetting the arm would advertise a class that
    /// always fails with "unknown class".  A *fresh* image per name, because `corrupt` mutates: reusing
    /// one would let the first class destroy the fixture the rest are judged against.
    #[test]
    fn every_documented_class_is_reachable() {
        for class in CORRUPT_CLASSES {
            let path = image_file("classes", volume());
            let message = match corrupt(&path, class) {
                Ok(()) => String::new(),
                Err(e) => e.to_string(),
            };
            assert!(
                !message.contains("unknown class"),
                "{class} is in CORRUPT_CLASSES but no arm of `corrupt` handles it: {message}"
            );
            let _ = std::fs::remove_file(&path);
        }
        // And the other direction: an unknown name is refused *and* the refusal is the documentation.
        let path = image_file("classes-unknown", volume());
        let err = corrupt(&path, "no-such-class").unwrap_err().to_string();
        let _ = std::fs::remove_file(&path);
        assert!(err.contains("unknown class no-such-class"), "{err}");
        for class in CORRUPT_CLASSES {
            assert!(err.contains(class), "the refusal must name {class}:\n{err}");
        }
    }
}
