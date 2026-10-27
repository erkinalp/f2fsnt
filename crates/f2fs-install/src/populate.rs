// SPDX-License-Identifier: GPL-2.0-only
//! Copying a payload tree into the f2fs partition.
//!
//! The walk is deliberately dull: directories become directories, files are created empty and then
//! streamed in chunks, and nothing is held in memory whole.  A 13 MiB payload is not special here --
//! it is just more chunks -- which is what makes the indirect node levels get exercised by an ordinary
//! install rather than by a test that has to remember to.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::Writer;

use crate::{PartitionView, Plan};

/// How much of a file is read into memory at a time.
const CHUNK: usize = 1024 * 1024;

/// What the copy did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Copied {
    /// Directories created.
    pub directories: u64,
    /// Files created.
    pub files: u64,
    /// Bytes written into files.
    pub bytes: u64,
}

/// Why a payload could not be copied in.
#[derive(Debug)]
pub enum PopulateError {
    /// A host file could not be read.
    Io(std::io::Error),
    /// The volume refused an operation -- a name collision, a full volume, corruption.
    Core(f2fs_core::Error),
}

impl core::fmt::Display for PopulateError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Core(e) => write!(f, "the volume refused: {e}"),
        }
    }
}

impl std::error::Error for PopulateError {}

impl From<std::io::Error> for PopulateError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<f2fs_core::Error> for PopulateError {
    fn from(error: f2fs_core::Error) -> Self {
        Self::Core(error)
    }
}

/// Copies `source` into the root of the f2fs partition described by `plan`.
///
/// The volume is left **cleanly unmounted** at the end: an installer is not mounting the volume, and a
/// freshly installed system that has to be repaired before its first boot would be a poor first
/// impression.  (The OS driver does the opposite -- it marks dirty on mount -- which is what makes the
/// flag mean something.)
///
/// # Errors
/// [`PopulateError`] if a host file cannot be read or the volume refuses an operation.
pub fn populate(
    disk: &dyn BlockDevice,
    plan: &Plan,
    source: &Path,
) -> core::result::Result<Copied, PopulateError> {
    if !source.is_dir() {
        return Err(PopulateError::Io(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("{} is not a directory", source.display()),
        )));
    }
    let view = PartitionView::new(disk, plan.f2fs_offset, plan.f2fs_bytes);
    let mut writer = Writer::open(&view)?;
    // The root inode comes from the superblock, which is the format's own answer rather than a
    // constant we remember.  (It is 3 today, and the day it is not, this line still works.)
    let root = f2fs_core::Superblock::read(&view)?.raw.root_ino;

    let mut copied = Copied::default();
    walk(&mut writer, root, source, &mut copied)?;
    // One clean checkpoint, so the installed volume is complete on media rather than in a cache.
    // **One checkpoint for the whole tree: the installer writes back.**
    //
    // Every file's blocks and node entries go into the log as they are written; this single checkpoint
    // publishes them.  That is the right default here for reasons that do not transfer to a mounted volume:
    // nothing reads the image while it is being populated, so the only reason to commit earlier -- making a
    // write visible -- never applies, and the volume is finished, so the checkpoint is **clean**
    // (`CP_UMOUNT_FLAG`), which is what an installer should leave behind.  A driver cannot do this: its reads
    // interleave with its writes, and an uncommitted write is not replayed on the next mount (measured in
    // `f2fs-nt`'s `an_uncommitted_write_is_NOT_replayed_by_the_next_mount`), so it needs a read view instead.
    writer.checkpoint(true)?;
    Ok(copied)
}

/// Copies one directory's contents, recursing.
fn walk(
    writer: &mut Writer<'_>,
    parent: u32,
    dir: &Path,
    copied: &mut Copied,
) -> core::result::Result<(), PopulateError> {
    // Sorted, so two runs of the same install produce the same volume and a diff of two installs is a
    // diff of what changed rather than of readdir order.
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();

    for path in entries {
        let name = path.file_name().map(|n| n.to_owned()).ok_or_else(|| {
            PopulateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "nameless entry"))
        })?;
        let name_bytes = name.as_encoded_bytes();
        let meta = fs::symlink_metadata(&path)?;

        if meta.is_dir() {
            let child = writer.mkdir(parent, name_bytes)?;
            copied.directories += 1;
            walk(writer, child, &path, copied)?;
        } else if meta.is_file() {
            copy_file(writer, parent, name_bytes, &path, copied)?;
        } else {
            // Symlinks, FIFOs and device nodes are not part of a boot payload, and silently copying
            // them as empty files would be a lie about what is on the volume.
            return Err(PopulateError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("{} is not a regular file or directory", path.display()),
            )));
        }
    }
    Ok(())
}

/// Creates an empty file and streams its contents in, which is what makes a large payload ordinary.
fn copy_file(
    writer: &mut Writer<'_>,
    parent: u32,
    name: &[u8],
    path: &Path,
    copied: &mut Copied,
) -> core::result::Result<(), PopulateError> {
    // **Small files are created with their content**, so they land in the inode's inline-data area rather
    // than occupying a block.  That is not an optimisation here, it is a correctness-of-coverage one: the
    // boot-stage reader has an inline-data path, and an installer that never produces an inline file means
    // nothing ever exercises it.  3500 bytes is comfortably inside f2fs's inline capacity; the exact
    // figure depends on the volume's geometry, which the writer knows and this does not.
    const INLINE_CAP: u64 = 3500;
    let size = fs::metadata(path)?.len();
    if size > 0 && size <= INLINE_CAP {
        let content = fs::read(path)?;
        writer.create_file(parent, name, &content)?;
        copied.files += 1;
        copied.bytes += content.len() as u64;
        return Ok(());
    }

    let ino = writer.create_file(parent, name, &[])?;
    copied.files += 1;
    let mut file = fs::File::open(path)?;
    let mut buf = vec![0u8; CHUNK];
    let mut offset = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_at(ino, offset, &buf[..n])?;
        offset += n as u64;
        copied.bytes += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{install, plan, Geometry, DEFAULT_BOOT_BYTES};

    /// **The installer, end to end, on a real tree.**  Install into a 96 MiB device, copy a payload that
    /// includes a file past the direct-node boundary, then mount the volume and read the bytes back.
    ///
    /// 96 MiB rather than the 64 MiB floor is not arbitrary: a 64 MiB volume cannot hold a payload
    /// larger than 11.56 MiB -- sload.f2fs runs out of free blocks -- and this test is the one that
    /// would produce that failure in our own installer.
    #[test]
    fn a_payload_larger_than_the_direct_nodes_survives_the_install() {
        let scratch = std::env::temp_dir().join(format!("f2fs-install-populate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(scratch.join("nested/deeper")).expect("mkdir");
        fs::write(scratch.join("hello.txt"), b"hello from the installer\n").expect("file");
        fs::write(scratch.join("nested/mid.txt"), b"mid\n").expect("file");
        // 13 MiB: past 12 120 064, so the reader must walk i_nid[2].
        let big: Vec<u8> = (0..13 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(scratch.join("nested/deeper/big.bin"), &big).expect("big file");

        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64);
        let geometry = Geometry { bytes, optimal_io_size: 4 << 20, physical_block_size: 4096 };
        let p = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &p, "F2FSBOOT", "F2FSDATA").expect("install");
        let copied = populate(&disk, &p, &scratch).expect("populate");

        assert_eq!(copied.files, 3);
        assert_eq!(copied.directories, 2);
        let hello_bytes = b"hello from the installer\n".len() as u64;
        assert_eq!(copied.bytes, hello_bytes + b"mid\n".len() as u64 + big.len() as u64);

        // Read it back through the reader, not through the writer: the two agreeing is the point.
        let view = PartitionView::new(&disk, p.f2fs_offset, p.f2fs_bytes);
        let volume = f2fs_core::F2fs::mount(&view).expect("mount");
        let root = volume.inode(volume.root_ino()).expect("root");
        let nested = volume.lookup(&root, b"nested", false).expect("lookup").expect("nested exists");
        let nested_inode = volume.inode(nested).expect("nested inode");
        let deeper = volume.lookup(&nested_inode, b"deeper", false).expect("lookup").expect("deeper");
        let deeper_inode = volume.inode(deeper).expect("deeper inode");
        let bin = volume.lookup(&deeper_inode, b"big.bin", false).expect("lookup").expect("big.bin");
        let bin_inode = volume.inode(bin).expect("inode");
        assert_eq!(bin_inode.size(), big.len() as u64);

        let mut got = vec![0u8; big.len()];
        volume.read(&bin_inode, 0, &mut got).expect("read back");
        assert_eq!(got, big, "the payload must survive the round trip byte for byte");

        let hello = volume.lookup(&root, b"hello.txt", false).expect("lookup").expect("hello");
        let hello_inode = volume.inode(hello).expect("inode");
        // The inline-data path the boot reader has must be reachable from a plain install.
        assert!(
            hello_inode.i.i_inline & f2fs_core::layout::INLINE_DATA != 0,
            "a 26-byte file should be stored inline, not in a block"
        );
        assert!(
            hello_inode.i.i_flags & f2fs_core::layout::F2FS_INLINE_DATA_FL != 0,
            "and the inline flag must be mirrored into i_flags, as the kernel does"
        );
        assert!(
            bin_inode.i.i_inline & f2fs_core::layout::INLINE_DATA == 0,
            "a 13 MiB file must not be inline"
        );
        let mut text = vec![0u8; hello_inode.size() as usize];
        volume.read(&hello_inode, 0, &mut text).expect("read");
        assert_eq!(text, b"hello from the installer\n");

        let _ = fs::remove_dir_all(&scratch);
    }

    /// A payload containing something that is not a file or a directory is refused rather than
    /// silently flattened into an empty file -- an install that lies about its contents is worse than
    /// one that stops.
    #[test]
    fn a_symlink_in_the_payload_is_refused() {
        let scratch = std::env::temp_dir().join(format!("f2fs-install-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).expect("mkdir");
        std::os::unix::fs::symlink("/etc/passwd", scratch.join("link")).expect("symlink");

        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64);
        let geometry = Geometry { bytes, optimal_io_size: 0, physical_block_size: 4096 };
        let p = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &p, "B", "D").expect("install");
        let err = populate(&disk, &p, &scratch).expect_err("a symlink must be refused");
        assert!(err.to_string().contains("not a regular file"), "{err}");
        let _ = fs::remove_dir_all(&scratch);
    }
}
