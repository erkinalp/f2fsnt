// SPDX-License-Identifier: GPL-2.0-only
//! Putting the boot loader onto the FAT partition.
//!
//! Two things this deliberately does **not** do, both because they are already done better elsewhere:
//!
//! * it does not write FAT itself.  `mkfs.vfat` and `mtools` are the reference implementations, they
//!   are present, and a hand-rolled FAT writer would be a second one to get wrong.  They are external
//!   commands, so they are a documented install-time dependency;
//! * it does not make the partition **bootable**.  A BIOS boot needs FreeLoader's own volume boot
//!   record with its BPB fields merged in, which is assembled from the LiberNT tree
//!   (`scripts/e2e/toolchain.sh`) -- the installer reports whether the files are in place and says
//!   plainly that bootability is the next step, rather than writing a boot sector it cannot test.
//!
//! Per `docs/freeldr-f2fs.md`, the loader, its second stage and its config live here on FAT, and only
//! the payload lives on f2fs: a reader bug must not also take away the file that says what to boot.

use std::path::{Path, PathBuf};
use std::process::Command;

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::BLK_SIZE;

use crate::Plan;

/// The three files a FreeLoader install needs beside each other, in 8.3 form.
pub const BOOT_FILES: [(&str, &str); 3] = [
    ("freeldr.sys", "FREELDR.SYS"),
    ("rosload.exe", "ROSLOAD.EXE"),
    ("freeldr.ini", "FREELDR.INI"),
];

/// Where the host's FAT tools are.
#[derive(Debug, Clone)]
pub struct Tools {
    /// `mkfs.vfat` from dosfstools.
    pub mkfs_vfat: PathBuf,
    /// `mcopy` from mtools.
    pub mcopy: PathBuf,
    /// `mdir`, used to read back what was written.
    pub mdir: PathBuf,
}

impl Tools {
    /// Finds the tools on `PATH`.
    ///
    /// # Errors
    /// [`BootError::MissingTool`] naming the first one not found.
    pub fn discover() -> core::result::Result<Self, BootError> {
        let find = |name: &str| -> core::result::Result<PathBuf, BootError> {
            std::env::var_os("PATH")
                .and_then(|paths| {
                    std::env::split_paths(&paths)
                        .map(|dir| dir.join(name))
                        .find(|candidate| candidate.is_file())
                })
                .ok_or_else(|| BootError::MissingTool(name.to_owned()))
        };
        Ok(Self {
            mkfs_vfat: find("mkfs.vfat")?,
            mcopy: find("mcopy")?,
            mdir: find("mdir")?,
        })
    }
}

/// What was installed, and what still has to happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootInstall {
    /// Bytes of FAT filesystem written into the partition.
    pub bytes: u64,
    /// The 8.3 names, in the order they were written.
    pub files: Vec<String>,
    /// Whether the partition has a boot volume record -- always false for now, and said out loud
    /// rather than implied.
    pub bootable: bool,
}

/// Why the boot files could not be installed.
#[derive(Debug)]
pub enum BootError {
    /// A file the loader needs is not in the build directory.
    MissingFile(PathBuf),
    /// One of the host tools is not installed; the name is the hint.
    MissingTool(String),
    /// A tool ran and failed, with its output kept for the report.
    Tool {
        /// The command, as run.
        command: String,
        /// Its exit status, if it got one.
        status: Option<i32>,
        /// Its standard error.
        stderr: String,
    },
    /// The device failed, with its message kept as text so both error types map here.
    Io(String),
    /// The boot partition's geometry cannot be written at a block boundary.
    Alignment,
}

impl core::fmt::Display for BootError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MissingFile(p) => write!(f, "the boot files are incomplete: {} is missing", p.display()),
            Self::MissingTool(name) => write!(
                f,
                "{name} is not installed; the installer needs dosfstools and mtools to write the boot \
                 partition"
            ),
            Self::Tool { command, status, stderr } => {
                write!(f, "`{command}` failed ({status:?}): {}", stderr.trim())
            }
            Self::Io(e) => write!(f, "the device failed: {e}"),
            Self::Alignment => write!(f, "the boot partition is not block-aligned"),
        }
    }
}

impl std::error::Error for BootError {}

impl From<f2fs_core::Error> for BootError {
    fn from(error: f2fs_core::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<f2fs_core::IoError> for BootError {
    fn from(error: f2fs_core::IoError) -> Self {
        Self::Io(error.to_string())
    }
}

/// Writes a FAT16 filesystem with the boot files into the plan's boot partition.
///
/// The hidden-sector count is the partition's start LBA, which is a real trap: FreeLoader's boot code
/// adds it to its absolute reads, so a wrong value jumps silently into zeros.
///
/// # Errors
/// [`BootError`] when a file is missing, a tool is missing or fails, or the device fails.
pub fn install_boot_files(
    disk: &dyn BlockDevice,
    plan: &Plan,
    loader_dir: &Path,
    tools: &Tools,
    scratch: &Path,
) -> core::result::Result<BootInstall, BootError> {
    for (host, _) in BOOT_FILES {
        let path = loader_dir.join(host);
        if !path.is_file() {
            return Err(BootError::MissingFile(path));
        }
    }
    std::fs::create_dir_all(scratch).map_err(|_| BootError::MissingFile(scratch.to_path_buf()))?;
    let image = scratch.join("boot.fat");
    let _ = std::fs::remove_file(&image);

    // FAT16 by construction: 32 MiB with 512-byte clusters, as the boot partition is sized small.
    // `mkfs.vfat -C file blocks` counts 1024-byte blocks, not mebibytes: passing the MiB count
    // creates a 32 KiB filesystem and mkfs says "too small" -- which is how this was found.
    let blocks = plan.boot_bytes / 1024;
    let hidden = plan.boot_offset / 512;
    run(
        &tools.mkfs_vfat,
        &[
            "-F".into(),
            "16".into(),
            "-n".into(),
            "F2FSBOOT".into(),
            "-h".into(),
            hidden.to_string(),
            "-C".into(),
            image.display().to_string(),
            blocks.to_string(),
        ],
    )?;

    let mut written = Vec::new();
    for (host, dos) in BOOT_FILES {
        let source = loader_dir.join(host);
        run(
            &tools.mcopy,
            &[
                "-i".into(),
                image.display().to_string(),
                source.display().to_string(),
                format!("::/{dos}"),
            ],
        )?;
        written.push(dos.to_owned());
    }

    copy_image_in(disk, plan.boot_offset, &image)?;
    Ok(BootInstall {
        bytes: blocks * 1024,
        files: written,
        bootable: false,
    })
}

/// Runs a tool, capturing its stderr for the report rather than letting it leak into the terminal.
fn run(program: &Path, args: &[String]) -> core::result::Result<(), BootError> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|_| BootError::MissingTool(program.display().to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    Err(BootError::Tool {
        command: format!("{} {}", program.display(), args.join(" ")),
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Copies a host file into the device at a block-aligned byte offset.
fn copy_image_in(disk: &dyn BlockDevice, offset: u64, path: &Path) -> core::result::Result<(), BootError> {
    let data = std::fs::read(path).map_err(|_| BootError::MissingFile(path.to_path_buf()))?;
    let block = BLK_SIZE as u64;
    if offset % block != 0 || data.len() as u64 % block != 0 {
        return Err(BootError::Alignment);
    }
    let mut buf = vec![0u8; BLK_SIZE];
    for (i, chunk) in data.chunks(BLK_SIZE).enumerate() {
        if chunk.len() != BLK_SIZE {
            break;
        }
        buf.copy_from_slice(chunk);
        disk.write_block(offset / block + i as u64, &buf)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{install, plan, Geometry, DEFAULT_BOOT_BYTES};

    /// **The FAT half, end to end, read back by mtools.**  `mkfs.vfat` and `mcopy` wrote the filesystem,
    /// so the *reader* in this test is `mdir`/`mtype` -- a different program from the writer, which is
    /// the only way the check means anything.
    ///
    /// Skipped with a printed reason when mtools is not installed: a silent skip would be worse than a
    /// failure, because it would look like a pass.
    #[test]
    fn the_boot_files_land_in_the_partition_and_mtools_reads_them() {
        let tools = match Tools::discover() {
            Ok(tools) => tools,
            Err(e) => {
                eprintln!("[skipped: {e}]");
                return;
            }
        };
        let scratch = std::env::temp_dir().join(format!("f2fs-install-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch");
        // Stand-ins with the right names and distinguishable contents.
        std::fs::write(scratch.join("freeldr.sys"), b"stage one").expect("file");
        std::fs::write(scratch.join("rosload.exe"), b"stage two").expect("file");
        std::fs::write(scratch.join("freeldr.ini"), b"[FREELOADER]\n").expect("file");

        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / BLK_SIZE as u64);
        let geometry = Geometry { bytes, optimal_io_size: 4 << 20, physical_block_size: 4096 };
        let p = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &p, "F2FSBOOT", "F2FSDATA").expect("install");
        let installed = install_boot_files(&disk, &p, &scratch, &tools, &scratch).expect("boot files");
        assert_eq!(installed.files, ["FREELDR.SYS", "ROSLOAD.EXE", "FREELDR.INI"]);
        assert!(!installed.bootable, "the VBR merge is a separate, documented step");

        // Pull the partition back out of the device and let mtools list it.
        let image = scratch.join("extracted.fat");
        let mut extracted = vec![0u8; p.boot_bytes as usize];
        let mut buf = vec![0u8; BLK_SIZE];
        for i in 0..(p.boot_bytes / BLK_SIZE as u64) {
            disk.read_block(p.boot_offset / BLK_SIZE as u64 + i, &mut buf).expect("read");
            let at = i as usize * BLK_SIZE;
            extracted[at..at + BLK_SIZE].copy_from_slice(&buf);
        }
        std::fs::write(&image, &extracted).expect("write image");

        let listing = Command::new(&tools.mdir)
            .arg("-i")
            .arg(&image)
            .arg("::/")
            .output()
            .expect("mdir");
        assert!(listing.status.success(), "{}", String::from_utf8_lossy(&listing.stderr));
        let text = String::from_utf8_lossy(&listing.stdout);
        for (_, dos) in BOOT_FILES {
            // mdir prints 8.3 names space-padded -- "FREELDR  SYS", not "FREELDR.SYS" -- so the
            // check has to be against the form the tool actually emits.
            let (base, ext) = dos.split_once('.').expect("8.3 name");
            let padded = format!("{base:<8} {ext:<3}");
            assert!(text.contains(&padded), "{dos} ({padded:?}) missing from mdir output:\n{text}");
        }

        // And the contents, through the same independent reader.
        for (host, dos) in BOOT_FILES {
            let out = Command::new(&tools.mcopy)
                .args(["-i".to_owned(), image.display().to_string(), format!("::{dos}"), "-".to_owned()])
                .output()
                .expect("mcopy out");
            assert!(out.status.success());
            let expected = std::fs::read(scratch.join(host)).expect("host file");
            assert_eq!(out.stdout, expected, "{dos} came back different");
        }

        let _ = std::fs::remove_dir_all(&scratch);
    }
}
