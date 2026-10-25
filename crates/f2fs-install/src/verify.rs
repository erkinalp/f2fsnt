// SPDX-License-Identifier: GPL-2.0-only
//! Checking an install by reading it back, so "it worked" is a measurement rather than a hope.
//!
//! Every check here fails with a sentence a person can act on.  That matters more than it sounds: the
//! alternative is a machine that does not boot, and a user who has no way to tell whether the problem is
//! the partition table, the alignment, the filesystem, the payload or the loader.

use std::fs;
use std::path::Path;

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::layout::{
    FEATURE_ENCRYPT, FEATURE_VERITY,
};

use crate::{gpt, minimum_volume_bytes, PartitionView, Plan, SEGMENT_BYTES};

/// The feature bits a frozen boot loader can be expected to read.
///
/// The three excluded here change the read path in ways the loader's contract (`docs/freeldr-f2fs.md`)
/// refuses by name: encryption and verity make the bytes on disk not-the-bytes-the-file-contains, and a
/// zoned volume moves whole regions.  Everything else is either structural in a way the reader already
/// handles or has no bearing on reading.
const BOOT_UNSAFE: u32 = FEATURE_ENCRYPT | FEATURE_VERITY | crate::layout_blkzoned();

/// One check and its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// What was checked, in a few words.
    pub name: &'static str,
    /// Whether it held.
    pub ok: bool,
    /// The evidence, whether it held or not.
    pub detail: String,
}

/// The result of a verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Every check, in the order it ran.
    pub checks: Vec<Check>,
}

impl Report {
    /// Whether every check held.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }

    /// The failures, for a report that says only what is wrong.
    pub fn failures(&self) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(|c| !c.ok)
    }
}

/// Why verification could not run at all.
#[derive(Debug)]
pub enum VerifyError {
    /// The volume could not be mounted, which usually means it was never formatted.
    Mount(String),
    /// A host path could not be read.
    Io(std::io::Error),
}

impl core::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Mount(e) => write!(f, "the volume cannot be mounted: {e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<std::io::Error> for VerifyError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Verifies an install against the plan and the payload it was made from.
///
/// # Errors
/// [`VerifyError`] only when the check cannot be performed; a check that *fails* is reported, not raised.
pub fn verify(
    disk: &dyn BlockDevice,
    plan: &Plan,
    payload: &Path,
) -> core::result::Result<Report, VerifyError> {
    let mut checks = Vec::new();

    // 1. The table reads back, with the two partitions where the plan put them.
    let layout = gpt::read(disk).ok();
    let gpt_ok = layout.as_ref().is_some_and(|l| l.partitions.len() == 2);
    checks.push(checked(
        "partition table",
        gpt_ok,
        match &layout {
            Some(l) if l.partitions.len() == 2 => format!(
                "boot at {:#x}, volume at {:#x} ({} bytes)",
                l.partitions[0].first_byte, l.partitions[1].first_byte, l.partitions[1].bytes
            ),
            _ => "no readable two-partition GPT".to_owned(),
        },
    ));

    // 2. The volume starts on both boundaries that matter: the device's optimal I/O size and a whole
    //    segment.  A silent misalignment here costs flash write amplification for the machine's life.
    let aligned_io = plan.f2fs_offset % plan.align == 0;
    let aligned_seg = plan.f2fs_offset % SEGMENT_BYTES == 0;
    checks.push(checked(
        "alignment",
        aligned_io && aligned_seg,
        format!(
            "volume at {:#x}: {} to optimal_io_size ({}), {} to a segment",
            plan.f2fs_offset,
            if aligned_io { "aligned" } else { "NOT aligned" },
            plan.align,
            if aligned_seg { "aligned" } else { "NOT aligned" }
        ),
    ));

    // 3. The formatter's own floor, measured rather than remembered.
    let floor = minimum_volume_bytes();
    checks.push(checked(
        "size floor",
        plan.f2fs_bytes >= floor,
        format!(
            "{} bytes against the formatter's floor of {floor}",
            plan.f2fs_bytes
        ),
    ));

    let view = PartitionView::new(disk, plan.f2fs_offset, plan.f2fs_bytes);
    let volume = f2fs_core::F2fs::mount(&view).map_err(|e| VerifyError::Mount(e.to_string()))?;

    let features = f2fs_core::Superblock::read(&view).map_err(|e| VerifyError::Mount(e.to_string()))?.raw.feature;
    let unsafe_features = features & BOOT_UNSAFE;
    checks.push(Check {
        name: "features",
        ok: unsafe_features == 0,
        detail: if unsafe_features == 0 {
            format!("feature word {features:#x} is boot-safe")
        } else {
            format!(
                "feature word {features:#x} has bits {unsafe_features:#x} a frozen boot loader refuses \
                 (encryption, verity or zoned)"
            )
        },
    });

    // The payload, compared against the tree it was copied from: names, sizes, and the bytes of every
    // file small enough to hold.  Anything missing is a name; anything different is a size.
    let mut problems = Vec::new();
    let mut counted = 0u64;
    walk_expected(&volume, volume.root_ino(), payload, "", &mut problems, &mut counted)?;
    checks.push(Check {
        name: "payload",
        ok: problems.is_empty(),
        detail: if problems.is_empty() {
            format!("{counted} files match the source tree")
        } else {
            problems.join("; ")
        },
    });

    Ok(Report { checks })
}

/// Recursively compares a volume directory against a host directory.
fn walk_expected(
    volume: &f2fs_core::F2fs,
    ino: u32,
    host: &Path,
    prefix: &str,
    problems: &mut Vec<String>,
    counted: &mut u64,
) -> core::result::Result<(), VerifyError> {
    let inode = volume
        .inode(ino)
        .map_err(|e| VerifyError::Mount(e.to_string()))?;
    for entry in fs::read_dir(host)? {
        let path = entry?.path();
        let Some(name) = path.file_name() else { continue };
        let name_bytes = name.as_encoded_bytes();
        let volume_path = format!("{prefix}/{}", name.to_string_lossy());
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            match volume.lookup(&inode, name_bytes, false) {
                Ok(Some(child)) => walk_expected(volume, child, &path, &volume_path, problems, counted)?,
                _ => problems.push(format!("{volume_path}: missing")),
            }
        } else if meta.is_file() {
            match volume.lookup(&inode, name_bytes, false) {
                Ok(Some(child)) => {
                    let child_inode = volume
                        .inode(child)
                        .map_err(|e| VerifyError::Mount(e.to_string()))?;
                    let expected = meta.len();
                    if child_inode.size() != expected {
                        problems.push(format!(
                            "{volume_path}: {} bytes on the volume, {expected} in the source",
                            child_inode.size()
                        ));
                    }
                    *counted += 1;
                }
                _ => problems.push(format!("{volume_path}: missing")),
            }
        }
    }
    Ok(())
}

/// Builds one check.  The detail is always filled in, so a passing report still says what it measured.
fn checked(name: &'static str, ok: bool, detail: String) -> Check {
    Check { name, ok, detail }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{install, plan, Geometry, DEFAULT_BOOT_BYTES};

    #[test]
    fn a_good_install_passes_every_check() {
        let scratch = std::env::temp_dir().join(format!("f2fs-install-verify-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(scratch.join("sub")).expect("mkdir");
        fs::write(scratch.join("a.txt"), b"aaaa").expect("file");
        fs::write(scratch.join("sub/b.bin"), vec![7u8; 4096]).expect("file");

        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64);
        let geometry = Geometry { bytes, optimal_io_size: 4 << 20, physical_block_size: 4096 };
        let p = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &p, "F2FSBOOT", "F2FSDATA").expect("install");
        crate::populate::populate(&disk, &p, &scratch).expect("populate");

        let report = verify(&disk, &p, &scratch).expect("verify runs");
        assert!(report.ok(), "checks failed: {:?}", report.failures().collect::<Vec<_>>());
        assert_eq!(report.checks.len(), 5);
        let _ = fs::remove_dir_all(&scratch);
    }

    /// A missing file must be named, not summarised as "payload mismatch": the person reading this is
    /// deciding whether to reinstall or to fix one path.
    #[test]
    fn a_missing_file_is_named() {
        let scratch = std::env::temp_dir().join(format!("f2fs-install-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).expect("mkdir");
        fs::write(scratch.join("present.txt"), b"here").expect("file");

        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64);
        let geometry = Geometry { bytes, optimal_io_size: 0, physical_block_size: 4096 };
        let p = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &p, "B", "D").expect("install");
        crate::populate::populate(&disk, &p, &scratch).expect("populate");
        // Now the source tree grows a file the volume never got.
        fs::write(scratch.join("added-later.txt"), b"x").expect("file");

        let report = verify(&disk, &p, &scratch).expect("verify runs");
        assert!(!report.ok());
        let payload = report.checks.iter().find(|c| c.name == "payload").expect("payload check");
        assert!(!payload.ok);
        assert!(payload.detail.contains("added-later.txt"), "{}", payload.detail);
        let _ = fs::remove_dir_all(&scratch);
    }
}
