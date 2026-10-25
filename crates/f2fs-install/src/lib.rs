// SPDX-License-Identifier: GPL-2.0-only
//! The layout an F2FS boot install needs, computed without touching a device.
//!
//! Everything here is a pure function of the device's geometry.  That is the point: the rules that
//! matter -- alignment to the device's optimal I/O size, the boot partition coming first, and the
//! formatter's own minimum volume -- are decided and tested before any byte is written, because a
//! misaligned install is silent: it works, and then writes more flash than it should for the life of
//! the machine.
//!
//! See `docs/freeldr-f2fs.md` for why the boot files live on the small FAT partition and the payload
//! on the f2fs volume.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod boot;
pub mod gpt;
pub mod verify;
pub mod populate;

/// The conventional first usable offset for a GPT-partitioned disk: LBA 2048, one mebibyte in.
pub const FIRST_USABLE_BYTE: u64 = 2048 * 512;

/// The size the boot filesystem gets when the caller does not say.  FreeLoader, its config and fonts
/// are a few hundred KiB; 32 MiB is generous, and a FAT filesystem wants some room to be well formed.
pub const DEFAULT_BOOT_BYTES: u64 = 32 * 1024 * 1024;

/// A f2fs segment is 2 MiB, and the volume's main area is made of whole segments, so the f2fs
/// partition is sized in these units: a partial segment at the end is space the formatter cannot use.
pub const SEGMENT_BYTES: u64 = 2 * 1024 * 1024;

/// The sectors a GPT keeps for its backup: one header plus a 16 KiB entry array.
pub const GPT_TAIL_SECTORS: u64 = 1 + 32;

/// What the plan needs to know about the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// The device's size in bytes.
    pub bytes: u64,
    /// The device's `optimal_io_size`, or 0 when it does not report one.
    pub optimal_io_size: u64,
    /// The device's physical block size, or 0 when unknown.
    pub physical_block_size: u64,
}

impl Geometry {
    /// The alignment an installer should use.
    ///
    /// `optimal_io_size` if the device reports one -- on flash it is usually a multiple of the erase
    /// block, which is exactly what a log-structured filesystem wants its partition to start on --
    /// else the physical block size, else one mebibyte.  Never below one sector.
    #[must_use]
    pub fn alignment(&self) -> u64 {
        let candidate = if self.optimal_io_size > 0 {
            self.optimal_io_size
        } else if self.physical_block_size > 0 {
            self.physical_block_size
        } else {
            1024 * 1024
        };
        candidate.max(512)
    }
}

/// Why a device cannot take an install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanError {
    /// The device could not hold the boot partition plus the formatter's minimum volume.
    TooSmall {
        /// Bytes the plan needs.
        need: u64,
        /// Bytes the device has.
        have: u64,
    },
    /// The requested boot partition leaves no room for a volume.
    BootTooLarge {
        /// The requested boot size.
        requested: u64,
        /// The most that would fit.
        maximum: u64,
    },
}

impl core::fmt::Display for PlanError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooSmall { need, have } => write!(
                f,
                "device is too small for a bootable f2fs install: need {need} bytes \
                 (boot partition + the formatter's minimum volume), have {have}"
            ),
            Self::BootTooLarge { requested, maximum } => write!(
                f,
                "boot partition of {requested} bytes leaves no room for a volume; \
                 the most that fits is {maximum}"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

/// Where everything goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// The alignment every offset is a multiple of.
    pub align: u64,
    /// The boot partition's first byte.
    pub boot_offset: u64,
    /// The boot partition's size.
    pub boot_bytes: u64,
    /// The f2fs partition's first byte -- a multiple of `align`, which is the whole point.
    pub f2fs_offset: u64,
    /// The f2fs partition's size, a whole number of segments.
    pub f2fs_bytes: u64,
}

/// Rounds `value` up to a multiple of `align`.  `align` must be non-zero.
#[must_use]
pub const fn round_up(value: u64, align: u64) -> u64 {
    if align == 0 {
        return value;
    }
    value.div_ceil(align) * align
}

/// Rounds `value` down to a multiple of `align`.  `align` must be non-zero.
#[must_use]
pub const fn round_down(value: u64, align: u64) -> u64 {
    if align == 0 {
        return value;
    }
    (value / align) * align
}

/// The smallest volume the formatter will actually create.
///
/// Measured from `f2fs-core`'s own formatter rather than restated as a constant: a second copy of
/// this number is a copy that can drift.  The search is a few attempts and each one formats a small
/// in-memory device.
#[must_use]
pub fn minimum_volume_bytes() -> u64 {
    let mut low = 8 * 1024 * 1024u64;
    let mut high = 256 * 1024 * 1024u64;
    // `high` is known good: the formatter's own boundary test is well inside it.
    while high - low > 1024 * 1024 {
        let mid = round_down((low + high) / 2, 1024 * 1024);
        if formatter_accepts(mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    high
}

/// Whether the formatter accepts a device of exactly `bytes`.
fn formatter_accepts(bytes: u64) -> bool {
    let blocks = bytes / f2fs_core::BLK_SIZE as u64;
    let device = f2fs_core::blockdev::VecDevice::zeroed(blocks);
    f2fs_core::format(&device, &f2fs_core::FormatOptions::default()).is_ok()
}

/// Computes the layout.
///
/// The boot partition goes first, and the f2fs partition starts on the alignment boundary after it --
/// so the padding between them is charged to the boot partition's size, and the f2fs partition's own
/// front matter (its superblock area, one segment) is therefore aligned too.
///
/// # Errors
/// [`PlanError`] when the device cannot hold the install.
pub fn plan(geometry: &Geometry, boot_bytes: u64) -> Result<Plan, PlanError> {
    let align = geometry.alignment();
    let boot = round_up(boot_bytes.max(1024 * 1024), align);
    // The volume starts on the *larger* of the device's alignment and one segment: a log-structured
    // volume whose first segment straddles a boundary starts every write misaligned, which is the
    // thing alignment was for.  Found by the verifier, which checks the segment boundary separately.
    let step = align.max(SEGMENT_BYTES);
    let f2fs_offset = round_up(FIRST_USABLE_BYTE + boot, step);
    // The backup GPT lives in the last 33 sectors, and a partition running to the end of the device
    // would sit on top of it -- a table that reads back correctly until the day it does not.  So the
    // tail is reserved, rounded up so the reservation itself stays aligned.
    let tail = round_up(GPT_TAIL_SECTORS * 512, step);
    let available = geometry.bytes.saturating_sub(f2fs_offset + tail);
    let f2fs_bytes = round_down(available, step);
    let floor = round_up(minimum_volume_bytes(), SEGMENT_BYTES);

    if f2fs_bytes < floor {
        // Two different disappointments, told apart so the message can be acted on: a device too
        // small for *any* install, versus a boot partition request that eats the room a volume needs.
        let floor_padded = round_up(floor, align);
        let need = round_up(FIRST_USABLE_BYTE + floor_padded, align);
        if geometry.bytes < need {
            return Err(PlanError::TooSmall {
                need,
                have: geometry.bytes,
            });
        }
        let maximum = round_down(
            geometry.bytes.saturating_sub(FIRST_USABLE_BYTE + floor_padded),
            align,
        );
        return Err(PlanError::BootTooLarge {
            requested: boot,
            maximum,
        });
    }
    Ok(Plan {
        align,
        boot_offset: FIRST_USABLE_BYTE,
        boot_bytes: boot,
        f2fs_offset,
        f2fs_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(bytes: u64, optimal: u64, physical: u64) -> Geometry {
        Geometry {
            bytes,
            optimal_io_size: optimal,
            physical_block_size: physical,
        }
    }

    /// The alignment preference, in the order the plan documents it.
    #[test]
    fn alignment_prefers_the_devices_own_advice() {
        assert_eq!(geometry(64 << 30, 4 << 20, 4096).alignment(), 4 << 20);
        assert_eq!(geometry(64 << 30, 0, 4096).alignment(), 4096);
        assert_eq!(geometry(64 << 30, 0, 0).alignment(), 1 << 20);
        // A device claiming something absurdly small still gets one sector, never zero.
        assert_eq!(geometry(64 << 30, 0, 1).alignment(), 512);
    }

    /// The property the whole crate exists for: **the f2fs partition starts on the alignment
    /// boundary**, and it is a whole number of segments.  A silent misalignment here costs flash
    /// write amplification for the life of the machine.
    #[test]
    fn the_volume_starts_aligned_and_is_a_whole_number_of_segments() {
        for optimal in [0u64, 4096, 1 << 20, 4 << 20, 16 << 20] {
            for boot in [1u64 << 20, 32 << 20, 100 << 20] {
                let g = geometry(256 << 30, optimal, 4096);
                let p = plan(&g, boot).expect("a 256 GiB device takes the plan");
                assert_eq!(p.f2fs_offset % p.align, 0, "f2fs offset {:#x} not aligned to {optimal}", p.f2fs_offset);
                assert_eq!(p.f2fs_bytes % SEGMENT_BYTES, 0, "the volume is whole segments");
                assert!(p.boot_offset >= FIRST_USABLE_BYTE, "GPT needs the first mebibyte");
                assert!(
                    p.boot_offset + p.boot_bytes <= p.f2fs_offset,
                    "the partitions must not overlap"
                );
                assert!(p.f2fs_offset + p.f2fs_bytes <= g.bytes, "the volume must fit");
            }
        }
    }

    /// The floor is the formatter's, not ours: it is measured, and the plan must enforce it.
    #[test]
    fn the_floor_is_the_formatters_and_the_plan_enforces_it() {
        let floor = minimum_volume_bytes();
        // Measured, so it lands on the documented 64 MiB boundary rather than near it.
        assert_eq!(floor, 64 * 1024 * 1024, "the formatter's floor moved: {floor}");
        assert!(!formatter_accepts(floor - f2fs_core::BLK_SIZE as u64));
        assert!(formatter_accepts(floor));

        // A device that cannot hold *any* install is TooSmall, with the numbers in the message.
        let too_small = FIRST_USABLE_BYTE + floor - (1 << 20);
        let err = plan(&geometry(too_small, 0, 4096), DEFAULT_BOOT_BYTES).unwrap_err();
        match err {
            PlanError::TooSmall { need, have } => {
                assert_eq!(have, too_small);
                assert!(need > have, "the message must say what was needed");
            }
            other => panic!("expected TooSmall, got {other:?}"),
        }
        assert!(err.to_string().contains("too small"), "{err}");

        // One megabyte short of boot + floor is a *different* answer, and correctly so: the device
        // could still take a smaller boot partition, so the request is what does not fit.
        let cramped = FIRST_USABLE_BYTE + DEFAULT_BOOT_BYTES + floor - (1 << 20);
        match plan(&geometry(cramped, 0, 1 << 20), DEFAULT_BOOT_BYTES).unwrap_err() {
            PlanError::BootTooLarge { requested, maximum } => {
                assert_eq!(requested, DEFAULT_BOOT_BYTES);
                assert_eq!(maximum, 31 << 20, "31 MiB of boot still fits");
            }
            other => panic!("a cramped device is not a too-small device: {other:?}"),
        }
    }

    /// An absurd boot request has to say what would fit, not just fail.
    #[test]
    fn an_oversized_boot_partition_reports_the_maximum() {
        let g = geometry(FIRST_USABLE_BYTE + DEFAULT_BOOT_BYTES + (64 << 20), 0, 512);
        let err = plan(&g, 1 << 40).unwrap_err();
        assert!(matches!(err, PlanError::BootTooLarge { .. }), "{err:?}");
        assert!(err.to_string().contains("most that fits"), "{err}");
    }
}

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::layout::BLK_SIZE;

/// A window onto part of a device, so the formatter can write a whole filesystem into a partition
/// without knowing anything about partitions.
pub struct PartitionView<'a> {
    device: &'a dyn BlockDevice,
    base_block: u64,
    blocks: u64,
}

impl<'a> PartitionView<'a> {
    /// A view of `bytes` starting at byte `offset` of `device`.
    #[must_use]
    pub fn new(device: &'a dyn BlockDevice, offset: u64, bytes: u64) -> Self {
        Self {
            device,
            base_block: offset / BLK_SIZE as u64,
            blocks: bytes / BLK_SIZE as u64,
        }
    }
}

impl BlockDevice for PartitionView<'_> {
    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), f2fs_core::IoError> {
        self.device.read_block(self.base_block + block, buf)
    }

    fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), f2fs_core::IoError> {
        self.device.write_block(self.base_block + block, buf)
    }

    fn flush(&self) -> core::result::Result<(), f2fs_core::IoError> {
        self.device.flush()
    }

    /// A window is as writable as what it looks through -- and the formatter refuses a view that does
    /// not say so, which is how this was found.
    fn is_writable(&self) -> bool {
        self.device.is_writable()
    }
}

/// Why an install could not be completed.
#[derive(Debug)]
pub enum InstallError {
    /// The partition table could not be written or read back.
    Gpt(gpt::GptError),
    /// The formatter refused the volume -- most often because it is below the minimum size.
    Format(f2fs_core::Error),
}

impl core::fmt::Display for InstallError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Gpt(e) => write!(f, "{e}"),
            Self::Format(e) => write!(f, "the formatter refused the volume: {e}"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<gpt::GptError> for InstallError {
    fn from(error: gpt::GptError) -> Self {
        Self::Gpt(error)
    }
}

/// Writes the partition table and formats the f2fs partition, in that order.
///
/// The boot partition is left unformatted: writing a FAT16/FAT32 filesystem is a separate job (and on
/// the host it is `mkfs.vfat`'s), while the f2fs side is ours and is written here with the same
/// formatter the rest of the project is tested against.
///
/// The feature word is the **boot-safe baseline** from `docs/freeldr-f2fs.md`: nothing that a frozen
/// boot loader would have to refuse.  A caller that wants more can format the partition itself.
///
/// # Errors
/// [`InstallError`] when the table does not fit or the formatter refuses the volume.
pub fn install(
    disk: &dyn BlockDevice,
    plan: &Plan,
    boot_label: &str,
    f2fs_label: &str,
) -> core::result::Result<(), InstallError> {
    let partitions = [
        gpt::Partition::new(gpt::PartitionKind::EfiSystem, plan.boot_offset, plan.boot_bytes, boot_label),
        gpt::Partition::new(
            gpt::PartitionKind::LinuxFilesystem,
            plan.f2fs_offset,
            plan.f2fs_bytes,
            f2fs_label,
        ),
    ];
    // A stable disk GUID, derived from the geometry, so re-running an install does not look like a
    // different disk to anything that cached it.
    let mut disk_guid = [0u8; 16];
    disk_guid[..8].copy_from_slice(&plan.f2fs_offset.to_le_bytes());
    disk_guid[8..].copy_from_slice(&plan.f2fs_bytes.to_le_bytes());
    gpt::write(disk, &partitions, disk_guid)?;

    let view = PartitionView::new(disk, plan.f2fs_offset, plan.f2fs_bytes);
    let options = f2fs_core::FormatOptions::default();
    f2fs_core::format(&view, &options).map_err(InstallError::Format)?;
    Ok(())
}

#[cfg(test)]
mod install_tests {
    use super::*;

    /// **The whole installer, end to end, without a disk.**  A 128 MiB device in memory: the plan, the
    /// partition table, the formatter, then read it back two ways -- the GPT parses, and the f2fs
    /// partition mounts as a real volume with the root inode the formatter wrote.
    ///
    /// This is the test that would have caught writing the filesystem at the wrong offset: the view is
    /// the only thing standing between "format succeeded" and "format wrote over the partition table".
    #[test]
    fn an_install_produces_a_mountable_f2fs_partition() {
        let bytes = 128u64 << 20;
        let disk = f2fs_core::blockdev::VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64);
        let geometry = Geometry {
            bytes,
            optimal_io_size: 4 << 20,
            physical_block_size: 4096,
        };
        let plan = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
        install(&disk, &plan, "F2FSBOOT", "F2FSDATA").expect("install");

        // 1. The table reads back, and the offsets are the plan's -- aligned to the device's own advice.
        let layout = gpt::read(&disk).expect("the GPT must read back");
        assert_eq!(layout.partitions.len(), 2, "boot + data");
        assert_eq!(layout.partitions[0].first_byte, plan.boot_offset);
        assert_eq!(layout.partitions[1].first_byte, plan.f2fs_offset);
        assert_eq!(layout.partitions[1].first_byte % plan.align, 0, "aligned to optimal_io_size");
        assert_eq!(layout.partitions[1].first_byte % SEGMENT_BYTES, 0, "and to a segment");

        // 2. The f2fs partition is a volume, with the formatter's own root inode.
        let view = PartitionView::new(&disk, plan.f2fs_offset, plan.f2fs_bytes);
        let volume = f2fs_core::F2fs::mount(&view).expect("the partition must mount");
        assert_eq!(volume.root_ino(), 3);
        assert_eq!(view.block_count(), plan.f2fs_bytes / f2fs_core::BLK_SIZE as u64);

        // 3. And nothing of the partition table survived being written over: the backup header is still
        //    where it was, which a formatter writing past its window would have destroyed.
        // The backup header occupies the last 512-byte sector, which is the second half of the last
        // 4096-byte block -- reading from the start of the block looks at the backup *entry array*.
        let mut last = alloc_vec();
        disk.read_block(disk.block_count() - 1, &mut last).expect("read the last block");
        assert_eq!(
            &last[f2fs_core::BLK_SIZE - 512..f2fs_core::BLK_SIZE - 504],
            b"EFI PART",
            "the backup GPT header must be intact"
        );
    }

    fn alloc_vec() -> Vec<u8> {
        vec![0u8; f2fs_core::BLK_SIZE]
    }

    /// The alignment the installer promises is the alignment the file system gets: the f2fs partition
    /// starts where the device said it should, for a range of devices.
    #[test]
    fn the_volume_always_starts_on_the_devices_optimal_boundary() {
        for (bytes, optimal) in [(128u64 << 20, 4096u64), (256 << 20, 1 << 20), (512 << 20, 4 << 20), (512 << 20, 16 << 20)] {
            let geometry = Geometry {
                bytes,
                optimal_io_size: optimal,
                physical_block_size: 4096,
            };
            let plan = plan(&geometry, DEFAULT_BOOT_BYTES).expect("plan");
            assert_eq!(plan.f2fs_offset % optimal, 0, "{bytes} bytes at {optimal} alignment");
        }
    }
}

/// `F2FS_FEATURE_BLKZONED`, re-exported for the verifier's boot-safe test.
#[must_use]
pub const fn layout_blkzoned() -> u32 {
    f2fs_core::layout::FEATURE_BLKZONED
}
