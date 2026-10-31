// SPDX-License-Identifier: GPL-2.0-only
//! `stage-boot` — put the boot chain on a FAT partition, so a disk starts the F2FS system root by itself.
//!
//! Phase E's install writes a complete ReactOS tree onto an F2FS volume and that volume boots, but the chain
//! from the BIOS to the loader has to live somewhere, and f2fs's loader code is far more complex than FAT's.
//! So the chain lives on a small FAT16 partition: MBR -> VBR -> `freeldr.sys` -> `rosload.exe` -> the F2FS root.
//!
//! Every rule below exists because a measurement said so (`docs/phase-e3-bootloader-staging.md`,
//! `docs/vm-evidence.md`):
//!
//! * **the BPB geometry must be the geometry the BIOS uses for its CHS calls.**  The same partition image boots
//!   from a 34 MiB disk with `16 heads / 63 sectors` and answers `Ldr not found` on a 1.5 GiB disk, because above
//!   roughly 504 MiB the BIOS translates those calls with 255 heads.  With `255/63` in the BPB the big disk boots.
//! * **the VBR is merged into the partition's own boot sector, never written over it.**  `fat.bin` carries its own
//!   BPB; writing all 512 bytes makes the volume stop matching its FAT.  ReactOS's own installer does exactly this
//!   merge (`base/setup/lib/fsutil.c:482-486`, `InstallFatBootCode`).
//! * **the MBR code is 440 bytes**, because bytes 440..512 are the partition table.  `dosmbr.bin` is a whole
//!   sector; writing it after a partitioner erased the table in the first attempt of this phase.
//! * **hidden sectors are the partition's start sector**, and the FAT16 BPB has to say so (a standalone image has
//!   zero there, which is what broke the first fixtures).
//!
//! The tool is deterministic on purpose: it makes the FAT16 filesystem itself instead of calling `mkfs.vfat`, the
//! partition table instead of calling `fdisk`, and it reads the result back through [`verify`] rather than trusting
//! that the writes landed.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::CliResult;
use std::path::Path;

/// One sector, the unit everything here works in.
pub const SECTOR: usize = 512;
/// Where the code starts in a FAT12/16 boot sector: the BPB runs from `OemName` (3) to here.
pub const FAT_BPB_END: usize = 0x3E;
/// The MBR's code half; the partition table owns the rest of the sector.
pub const MBR_CODE_LEN: usize = 440;
/// Above this, the BIOS translates CHS with 255 heads and the BPB has to agree.
pub const SMALL_DISK_LIMIT: u64 = 504 * 1024 * 1024;
/// Partition types this tool writes.
pub const FAT16_PART_TYPE: u8 = 0x06;
/// The F2FS partition's type, which is what `mkfs.f2fs` users on Linux use.
pub const F2FS_PART_TYPE: u8 = 0x83;

/// Geometry (heads, sectors per track) to put in the FAT BPB for a disk of this size.
///
/// The thresholds are the BIOS's, not ours: below the translation limit the surface geometry is used, above it
/// the BIOS reports `255/63` for CHS calls regardless of the surface.
#[must_use]
pub fn geometry_for(disk_bytes: u64) -> (u16, u16) {
    if disk_bytes > SMALL_DISK_LIMIT {
        (255, 63)
    } else {
        (16, 63)
    }
}

/// A CHS triple for a sector address, in the BIOS's packed layout (cylinder high bits live in the sector byte).
#[must_use]
pub fn chs_for(lba: u64, heads: u16, sectors_per_track: u16) -> (u8, u8, u8) {
    let head = u16::try_from(lba / u64::from(sectors_per_track) % u64::from(heads.max(1))).unwrap_or(0);
    let sector = u16::try_from(lba % u64::from(sectors_per_track.max(1)) + 1).unwrap_or(1);
    let cylinder = u32::try_from(lba / (u64::from(sectors_per_track.max(1)) * u64::from(heads.max(1))))
        .unwrap_or(0xFFFF_FFFF);
    let cyl_low = (cylinder & 0xFF) as u8;
    let cyl_high = ((cylinder >> 8) & 0x3) as u8;
    (
        u8::try_from(head).unwrap_or(0xFE),
        (cyl_low),
        u8::try_from(sector).unwrap_or(63) | (cyl_high << 6),
    )
}

/// One 16-byte MBR partition entry.
#[must_use]
pub fn partition_entry(kind: u8, bootable: bool, start: u64, sectors: u64, geometry: (u16, u16)) -> [u8; 16] {
    let (heads, spt) = geometry;
    let mut entry = [0u8; 16];
    entry[0] = if bootable { 0x80 } else { 0x00 };
    let (h0, c0, s0) = chs_for(start, heads, spt);
    entry[1] = h0;
    entry[2] = c0;
    entry[3] = s0;
    entry[4] = kind;
    let (h1, c1, s1) = chs_for(start + sectors.saturating_sub(1), heads, spt);
    entry[5] = h1;
    entry[6] = c1;
    entry[7] = s1;
    entry[8..12].copy_from_slice(&u32::try_from(start).unwrap_or(u32::MAX).to_le_bytes());
    entry[12..16].copy_from_slice(&u32::try_from(sectors).unwrap_or(u32::MAX).to_le_bytes());
    entry
}

/// Puts the boot code's first 440 bytes into an MBR sector, leaving the partition table alone.
pub fn write_mbr_code(mbr: &mut [u8], code: &[u8]) -> Result<(), String> {
    if mbr.len() < SECTOR {
        return Err(format!("an MBR sector is {SECTOR} bytes, not {}", mbr.len()));
    }
    if code.len() < MBR_CODE_LEN {
        return Err(format!(
            "the MBR code is {MBR_CODE_LEN} bytes, the file has {}",
            code.len()
        ));
    }
    mbr[..MBR_CODE_LEN].copy_from_slice(&code[..MBR_CODE_LEN]);
    // The table and its signature stay exactly as the caller wrote them.
    Ok(())
}

/// Merges a VBR's **code** into a partition's existing boot sector, keeping the partition's BPB.
///
/// Bytes `[0,3)` (jump and OEM name) and `[FAT_BPB_END,512)` come from the source; `[3,0x3E)` -- the BPB, the
/// extended BPB and the volume label -- stay the partition's own.  This is the same split ReactOS's installer
/// makes, and getting it wrong is not cosmetic: a sector that carries another volume's BPB describes a filesystem
/// that is not there.
pub fn merge_vbr(partition: &[u8], vbr: &[u8]) -> Result<[u8; SECTOR], String> {
    if partition.len() < SECTOR || vbr.len() < SECTOR {
        return Err(String::from("a boot sector is 512 bytes"));
    }
    let part_sig = u16::from_le_bytes([partition[0x1FE], partition[0x1FF]]);
    if part_sig != 0xAA55 {
        return Err(format!(
            "the partition's boot sector has no 0xAA55 signature (found {part_sig:#06x}); refusing to build on it"
        ));
    }
    let mut merged = [0u8; SECTOR];
    merged.copy_from_slice(&partition[..SECTOR]);
    merged[0..3].copy_from_slice(&vbr[0..3]);
    merged[FAT_BPB_END..SECTOR].copy_from_slice(&vbr[FAT_BPB_END..SECTOR]);
    Ok(merged)
}

/// The geometry a FAT16 partition of `total_sectors` with `spc` sectors per cluster needs in its FAT.
#[must_use]
pub fn fat16_sectors_per_fat(total_sectors: u32, reserved: u16, root_entries: u16, spc: u8) -> u16 {
    let root_sectors = (u32::from(root_entries) * 32).div_ceil(u32::from(512u16));
    let mut fatsz = 1u32;
    loop {
        let data = total_sectors.saturating_sub(u32::from(reserved) + 2 * fatsz + root_sectors);
        let clusters = data / u32::from(spc);
        let needed = ((u64::from(clusters) + 2) * 2).div_ceil(512);
        if needed <= u64::from(fatsz) {
            return u16::try_from(fatsz).unwrap_or(u16::MAX);
        }
        fatsz += 1;
    }
}

/// A FAT16 partition being built in memory.
pub struct Fat16 {
    /// The sectors per cluster this filesystem uses.
    pub spc: u8,
    /// Hidden sectors, i.e. where the partition starts on the disk.
    pub hidden: u32,
    /// The geometry the BPB carries.
    pub geometry: (u16, u16),
    total_sectors: u32,
    reserved: u16,
    root_entries: u16,
    fatsz: u16,
    image: Vec<u8>,
    next_cluster: u32,
    root_slot: usize,
}

impl Fat16 {
    /// Formats a FAT16 filesystem of `total_sectors` sectors, one sector per cluster.
    ///
    /// One sector per cluster is what the measured-working fixture uses; it keeps the cluster count high and the
    /// data area contiguous, which is what matters for a handful of boot files.
    #[must_use]
    pub fn format(total_sectors: u32, hidden: u32, geometry: (u16, u16)) -> Self {
        let spc = 1u8;
        let reserved = 4u16;
        let root_entries = 512u16;
        let fatsz = fat16_sectors_per_fat(total_sectors, reserved, root_entries, spc);
        let mut image = vec![0u8; total_sectors as usize * SECTOR];

        image[0] = 0xEB;
        image[1] = 0x3C;
        image[2] = 0x90;
        image[3..11].copy_from_slice(b"F2FSNT  ");
        image[11..13].copy_from_slice(&512u16.to_le_bytes());
        image[13] = spc;
        image[14..16].copy_from_slice(&reserved.to_le_bytes());
        image[16] = 2;
        image[17..19].copy_from_slice(&root_entries.to_le_bytes());
        image[19..21].copy_from_slice(&u16::try_from(total_sectors).unwrap_or(0).to_le_bytes());
        image[21] = 0xF8;
        image[22..24].copy_from_slice(&fatsz.to_le_bytes());
        image[24..26].copy_from_slice(&geometry.1.to_le_bytes());
        image[26..28].copy_from_slice(&geometry.0.to_le_bytes());
        image[28..32].copy_from_slice(&hidden.to_le_bytes());
        image[32..36].copy_from_slice(&0u32.to_le_bytes());
        image[36] = 0x80;
        image[38] = 0x29;
        image[39..43].copy_from_slice(&0xF2F5_0001u32.to_le_bytes());
        image[43..54].copy_from_slice(b"F2FS BOOT  ");
        image[54..62].copy_from_slice(b"FAT16   ");
        image[510] = 0x55;
        image[511] = 0xAA;

        let fat_bytes = vec![0u8; fatsz as usize * SECTOR];
        for n in 0..2usize {
            let off = reserved as usize * SECTOR + n * fat_bytes.len();
            image[off..off + fat_bytes.len()].copy_from_slice(&fat_bytes);
            let fat = &mut image[off..off + fat_bytes.len()];
            fat[0..2].copy_from_slice(&0xFFF8u16.to_le_bytes());
            fat[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
        }

        Self {
            spc,
            hidden,
            geometry,
            total_sectors,
            reserved,
            root_entries,
            fatsz,
            image,
            next_cluster: 2,
            root_slot: 0,
        }
    }

    fn cluster_size(&self) -> usize {
        usize::from(self.spc) * SECTOR
    }

    fn root_start_sector(&self) -> u32 {
        u32::from(self.reserved) + 2 * u32::from(self.fatsz)
    }

    fn data_start_sector(&self) -> u32 {
        self.root_start_sector() + (u32::from(self.root_entries) * 32).div_ceil(SECTOR as u32)
    }

    fn set_fat(&mut self, cluster: u32, value: u16) {
        for n in 0..2usize {
            let base = u32::from(self.reserved) * SECTOR as u32 + n as u32 * u32::from(self.fatsz) * SECTOR as u32;
            let off = base as usize + cluster as usize * 2;
            self.image[off..off + 2].copy_from_slice(&value.to_le_bytes());
        }
    }

    /// Space-pads one half of an 8.3 name.
fn pad_name(half: &str, width: usize) -> Vec<u8> {
    let mut out = vec![b' '; width];
    for (i, b) in half.bytes().enumerate().take(width) {
        out[i] = b;
    }
    out
}

/// Adds a file under an 8.3 name; returns the first cluster it occupies.
    ///
    /// The name is upper-cased because FAT stores it that way and the loader compares against upper case, and it is
    /// refused rather than mangled if it cannot be an 8.3 name -- a silently renamed boot file is a boot failure
    /// that looks like a filesystem bug.
    pub fn put(&mut self, name: &str, data: &[u8]) -> Result<u32, String> {
        let (base, ext) = name.split_once('.').unwrap_or((name, ""));
        if base.is_empty() || base.len() > 8 || ext.len() > 3 || !base.bytes().all(|b| b.is_ascii_graphic() && b != b'.') {
            return Err(format!("{name:?} is not an 8.3 name"));
        }
        let clusters = data.len().div_ceil(self.cluster_size());
        let first = if clusters == 0 { 0 } else { self.next_cluster };
        for i in 0..clusters {
            let cluster = self.next_cluster + i as u32;
            let last = i + 1 == clusters;
            self.set_fat(cluster, if last { 0xFFFF } else { u16::try_from(cluster + 1).unwrap_or(0xFFFF) });
            let off = (self.data_start_sector() + (cluster - 2) * u32::from(self.spc)) as usize * SECTOR;
            let chunk = &data[i * self.cluster_size()..((i + 1) * self.cluster_size()).min(data.len())];
            self.image[off..off + chunk.len()].copy_from_slice(chunk);
        }
        self.next_cluster += u32::try_from(clusters).unwrap_or(0);

        if self.root_slot >= usize::from(self.root_entries) {
            return Err(String::from("the FAT16 root directory is full"));
        }
        let entry = self.root_start_sector() as usize * SECTOR + self.root_slot * 32;
        let mut bytes = [0u8; 32];
        // FAT stores the name space-padded, not NUL-padded: a NUL in the middle reads as end-of-directory
        // to some readers and as part of the name to others.
        bytes[..8].copy_from_slice(&Self::pad_name(&base.to_ascii_uppercase(), 8));
        bytes[8..11].copy_from_slice(&Self::pad_name(&ext.to_ascii_uppercase(), 3));
        bytes[11] = 0x20;
        bytes[26..28].copy_from_slice(&u16::try_from(first).unwrap_or(0).to_le_bytes());
        bytes[28..32].copy_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_le_bytes());
        self.image[entry..entry + 32].copy_from_slice(&bytes);
        self.root_slot += 1;
        Ok(first)
    }

    /// The finished filesystem.
    #[must_use]
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    /// Total sectors this filesystem occupies.
    #[must_use]
    pub fn total_sectors(&self) -> u32 {
        self.total_sectors
    }
}

/// What a staged disk is expected to hold; the input to both the writer and the checker.
pub struct Staging {
    /// The disk image to create.
    pub disk: std::path::PathBuf,
    /// Total size of the disk in bytes.
    pub disk_bytes: u64,
    /// The F2FS system partition image to append.
    pub f2fs: std::path::PathBuf,
    /// The files that go on the FAT partition, by name.
    pub files: Vec<(String, std::path::PathBuf)>,
    /// `dosmbr.bin`, of which the first 440 bytes are used.
    pub mbr: std::path::PathBuf,
    /// `fat.bin`, merged into the FAT partition's boot sector.
    pub vbr: std::path::PathBuf,
}

/// Where the boot partition starts, in sectors.
pub const BOOT_PART_START: u64 = 2048;
/// The boot partition's size in sectors: 16 MiB.
pub const BOOT_PART_SECTORS: u64 = 16 * 1024 * 1024 / SECTOR as u64;
/// Where the F2FS partition starts, in sectors: straight after the boot partition.
pub const F2FS_PART_START: u64 = BOOT_PART_START + BOOT_PART_SECTORS;

/// The `freeldr.ini` a staged disk carries: the system root is the F2FS partition behind the boot partition.
///
/// Two forms of the debug switch live here on purpose: `[FREELOADER] Debug=` is the *loader's* syntax and takes
/// slashes, `Options=` is parsed by the kernel and its tokens are bare.  Getting that backwards produces a boot
/// with no serial output, which is indistinguishable from a crash.
#[must_use]
pub fn boot_ini(system_partition: u32) -> String {
    format!(
        "[FREELOADER]\r\nDefaultOS=ReactOS\r\nTimeOut=3\r\nDebug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200\r\n\r\n\
         [Display]\r\nTitleText=ReactOS on F2FS\r\nMinimalUI=Yes\r\n\r\n\
         [Operating Systems]\r\nReactOS=\"ReactOS (F2FS system root)\"\r\n\r\n\
         [ReactOS]\r\nBootType=Windows2003\r\n\
         SystemPath=multi(0)disk(0)rdisk(0)partition({system_partition})\\ReactOS\r\n\
         Kernel=ntoskrnl.exe\r\nOptions=DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS\r\n"
    )
}

/// A disk of this size is the fixture E3 measured: a 16 MiB boot partition and the rest for the system root.
pub const DEFAULT_DISK_BYTES: u64 = 1536 * 1024 * 1024;

/// The command behind `f2fsnt stage-boot`.
///
/// `loader_dir` is a build's `boot/freeldr` directory: `bootsect/dosmbr.bin`, `bootsect/fat.bin`,
/// `freeldr/freeldr.sys` and `freeldr/rosload.exe` are taken from it, so the tool stages exactly the loader the
/// tree just built rather than a copy that has drifted.
pub fn run(
    disk: &Path,
    f2fs: &Path,
    loader_dir: &Path,
    ini: Option<&Path>,
    disk_bytes: u64,
    verify_only: bool,
    out: &mut dyn Write,
) -> CliResult<u8> {
    if verify_only {
        let problems = verify(disk)?;
        if problems.is_empty() {
            writeln!(out, "{}: holds", disk.display())?;
            return Ok(0);
        }
        for problem in &problems {
            writeln!(out, "{}: {problem}", disk.display())?;
        }
        return Ok(1);
    }

    let ini_bytes = match ini {
        Some(path) => std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?,
        None => boot_ini(2).into_bytes(),
    };
    let ini_path = std::env::temp_dir().join("f2fsnt-stage-boot.ini");
    std::fs::write(&ini_path, &ini_bytes).map_err(|e| format!("{}: {e}", ini_path.display()))?;

    let plan = Staging {
        disk: disk.to_path_buf(),
        disk_bytes,
        f2fs: f2fs.to_path_buf(),
        files: vec![
            (String::from("FREELDR.SYS"), loader_dir.join("freeldr/freeldr.sys")),
            (String::from("ROSLOAD.EXE"), loader_dir.join("freeldr/rosload.exe")),
            (String::from("FREELDR.INI"), ini_path.clone()),
        ],
        mbr: loader_dir.join("bootsect/dosmbr.bin"),
        vbr: loader_dir.join("bootsect/fat.bin"),
    };
    let summary = stage(&plan)?;
    writeln!(out, "{summary}")?;
    let problems = verify(disk)?;
    let _ = std::fs::remove_file(&ini_path);
    if problems.is_empty() {
        writeln!(out, "{}: holds", disk.display())?;
        Ok(0)
    } else {
        for problem in &problems {
            writeln!(out, "{}: {problem}", disk.display())?;
        }
        Ok(1)
    }
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(buf)
}

/// Builds the disk described by `plan`: partition table, FAT16 boot partition with the loader, F2FS partition.
pub fn stage(plan: &Staging) -> Result<String, String> {
    let geometry = geometry_for(plan.disk_bytes);
    let f2fs = read_file(&plan.f2fs)?;
    let mbr_code = read_file(&plan.mbr)?;
    let vbr = read_file(&plan.vbr)?;

    let disk_sectors = plan.disk_bytes.div_ceil(SECTOR as u64);
    if disk_sectors <= F2FS_PART_START {
        return Err(format!(
            "a {} byte disk has no room after the boot partition",
            plan.disk_bytes
        ));
    }
    let f2fs_sectors = u64::try_from(f2fs.len()).map_err(|_| String::from("the F2FS image is too large"))?
        .div_ceil(SECTOR as u64);
    if F2FS_PART_START + f2fs_sectors > disk_sectors {
        return Err(format!(
            "the F2FS partition ({} sectors) does not fit in the disk ({} sectors)",
            f2fs_sectors, disk_sectors
        ));
    }

    let mut fat = Fat16::format(u32::try_from(BOOT_PART_SECTORS).unwrap(), u32::try_from(BOOT_PART_START).unwrap(), geometry);
    for (name, path) in &plan.files {
        let data = read_file(path)?;
        fat.put(name, &data)?;
    }
    let boot = merge_vbr(fat.image(), &vbr)?;

    let mut disk = vec![0u8; usize::try_from(disk_sectors).unwrap() * SECTOR];
    write_mbr_code(&mut disk, &mbr_code)?;
    disk[446..462].copy_from_slice(&partition_entry(
        FAT16_PART_TYPE,
        true,
        BOOT_PART_START,
        BOOT_PART_SECTORS,
        geometry,
    ));
    let f2fs_part_sectors = disk_sectors - F2FS_PART_START;
    disk[462..478].copy_from_slice(&partition_entry(
        F2FS_PART_TYPE,
        false,
        F2FS_PART_START,
        f2fs_part_sectors,
        geometry,
    ));
    disk[510] = 0x55;
    disk[511] = 0xAA;

    let boot_off = usize::try_from(BOOT_PART_START).unwrap() * SECTOR;
    let mut boot_bytes = fat.image().to_vec();
    boot_bytes[..SECTOR].copy_from_slice(&boot);
    disk[boot_off..boot_off + boot_bytes.len()].copy_from_slice(&boot_bytes);

    let f2fs_off = usize::try_from(F2FS_PART_START).unwrap() * SECTOR;
    disk[f2fs_off..f2fs_off + f2fs.len()].copy_from_slice(&f2fs);

    std::fs::write(&plan.disk, &disk).map_err(|e| format!("{}: {e}", plan.disk.display()))?;
    Ok(format!(
        "staged {}: MBR + FAT16 {} MiB at sector {BOOT_PART_START} (geometry {} heads/{} spt) + F2FS {} MiB at sector {F2FS_PART_START}",
        plan.disk.display(),
        BOOT_PART_SECTORS * SECTOR as u64 / (1024 * 1024),
        geometry.0,
        geometry.1,
        f2fs.len() / (1024 * 1024)
    ))
}

/// Reads a staged disk back and lists every expectation it does not meet.  An empty list means it holds.
pub fn verify(disk_path: &Path) -> Result<Vec<String>, String> {
    let mut f = File::open(disk_path).map_err(|e| format!("{}: {e}", disk_path.display()))?;
    let len = f
        .metadata()
        .map_err(|e| format!("{}: {e}", disk_path.display()))?
        .len();
    let mut problems = Vec::new();
    let geometry = geometry_for(len);

    let mut mbr = [0u8; SECTOR];
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    f.read_exact(&mut mbr).map_err(|e| e.to_string())?;
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        problems.push(String::from("the MBR has no 0xAA55 signature"));
    }
    let boot_entry = &mbr[446..462];
    if boot_entry[0] != 0x80 {
        problems.push(String::from("the FAT partition is not marked bootable"));
    }
    if boot_entry[4] != FAT16_PART_TYPE {
        problems.push(format!("the FAT partition's type is {:#04x}", boot_entry[4]));
    }
    let start = u32::from_le_bytes([boot_entry[8], boot_entry[9], boot_entry[10], boot_entry[11]]);
    if u64::from(start) != BOOT_PART_START {
        problems.push(format!("the FAT partition starts at sector {start}, not {BOOT_PART_START}"));
    }
    let f2fs_entry = &mbr[462..478];
    if f2fs_entry[4] != F2FS_PART_TYPE {
        problems.push(format!("the F2FS partition's type is {:#04x}", f2fs_entry[4]));
    }
    let f2fs_start = u32::from_le_bytes([f2fs_entry[8], f2fs_entry[9], f2fs_entry[10], f2fs_entry[11]]);
    if u64::from(f2fs_start) != F2FS_PART_START {
        problems.push(format!("the F2FS partition starts at sector {f2fs_start}, not {F2FS_PART_START}"));
    }

    let mut bpb = [0u8; SECTOR];
    f.seek(SeekFrom::Start(BOOT_PART_START * SECTOR as u64))
        .map_err(|e| e.to_string())?;
    f.read_exact(&mut bpb).map_err(|e| e.to_string())?;
    if bpb[510] != 0x55 || bpb[511] != 0xAA {
        problems.push(String::from("the FAT boot sector has no 0xAA55 signature"));
    }
    let hidden = u32::from_le_bytes([bpb[28], bpb[29], bpb[30], bpb[31]]);
    if u64::from(hidden) != BOOT_PART_START {
        problems.push(format!(
            "the BPB says {hidden} hidden sectors, the partition starts at {BOOT_PART_START}"
        ));
    }
    let spt = u16::from_le_bytes([bpb[24], bpb[25]]);
    let heads = u16::from_le_bytes([bpb[26], bpb[27]]);
    if (heads, spt) != geometry {
        problems.push(format!(
            "the BPB geometry is {heads} heads/{spt} spt, the BIOS uses {} heads/{} spt on a {} MiB disk",
            geometry.0,
            geometry.1,
            len / (1024 * 1024)
        ));
    }
    if &bpb[54..62] != b"FAT16   " {
        problems.push(String::from("the BPB does not name FAT16"));
    }

    // The loader files must be in the root directory with a non-zero size, which is what the loader looks for.
    let reserved = u16::from_le_bytes([bpb[14], bpb[15]]);
    let fatsz = u16::from_le_bytes([bpb[22], bpb[23]]);
    let root_entries = u16::from_le_bytes([bpb[17], bpb[18]]);
    let root_start = BOOT_PART_START + u64::from(reserved) + 2 * u64::from(fatsz);
    let mut root = vec![0u8; usize::from(root_entries) * 32];
    f.seek(SeekFrom::Start(root_start * SECTOR as u64))
        .map_err(|e| e.to_string())?;
    f.read_exact(&mut root).map_err(|e| e.to_string())?;
    let mut names = [false; 3];
    for slot in root.chunks_exact(32) {
        let name = String::from_utf8_lossy(&slot[0..11])
            .trim_end_matches([' ', '\0'])
            .replace(' ', "");
        let size = u32::from_le_bytes([slot[28], slot[29], slot[30], slot[31]]);
        for (i, expected) in ["FREELDRSYS", "ROSLOADEXE", "FREELDRINI"].iter().enumerate() {
            if name == *expected {
                names[i] = true;
                if size == 0 {
                    problems.push(format!("{expected} is empty"));
                }
            }
        }
    }
    for (i, expected) in ["FREELDRSYS", "ROSLOADEXE", "FREELDRINI"].iter().enumerate() {
        if !names[i] {
            problems.push(format!("{expected} is missing from the root directory"));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fat_partition_geometry() -> (u16, u16) {
        geometry_for(1536 * 1024 * 1024)
    }

    #[test]
    fn geometry_follows_the_bios_translation_threshold() {
        assert_eq!(geometry_for(34 * 1024 * 1024), (16, 63));
        assert_eq!(geometry_for(SMALL_DISK_LIMIT), (16, 63));
        assert_eq!(geometry_for(SMALL_DISK_LIMIT + 1), (255, 63));
        assert_eq!(geometry_for(1536 * 1024 * 1024), (255, 63));
    }

    #[test]
    fn the_vbr_merge_keeps_the_partitions_bpb_and_takes_the_code() {
        let mut partition = [0u8; SECTOR];
        partition[3..11].copy_from_slice(b"PARTBPB ");
        partition[11..13].copy_from_slice(&512u16.to_le_bytes());
        partition[13] = 4;
        partition[28..32].copy_from_slice(&2048u32.to_le_bytes());
        partition[54..62].copy_from_slice(b"FAT16   ");
        partition[510] = 0x55;
        partition[511] = 0xAA;
        let mut vbr = [0xAAu8; SECTOR];
        vbr[0] = 0xEB;
        vbr[1] = 0x3C;
        vbr[2] = 0x90;
        vbr[510] = 0x55;
        vbr[511] = 0xAA;

        let merged = merge_vbr(&partition, &vbr).expect("both sectors are valid");
        assert_eq!(&merged[0..3], &[0xEB, 0x3C, 0x90], "the jump comes from the source");
        assert_eq!(&merged[3..11], b"PARTBPB ", "the OEM name and BPB stay the partition's");
        assert_eq!(merged[13], 4, "sectors per cluster stays the partition's");
        assert_eq!(&merged[28..32], &2048u32.to_le_bytes(), "hidden sectors stay the partition's");
        assert_eq!(&merged[54..62], b"FAT16   ", "the filesystem name stays the partition's");
        assert_eq!(&merged[FAT_BPB_END..510], &vbr[FAT_BPB_END..510], "the code comes from the source");
        assert_eq!(&merged[510..512], &[0x55, 0xAA], "and so does the signature");
    }

    #[test]
    fn a_partition_without_a_signature_is_refused() {
        let partition = [0u8; SECTOR];
        let vbr = [0u8; SECTOR];
        let err = merge_vbr(&partition, &vbr).expect_err("a boot sector without 0xAA55 is not a boot sector");
        assert!(err.contains("0xAA55"), "{err}");
    }

    #[test]
    fn the_mbr_write_leaves_the_partition_table_alone() {
        let mut mbr = [0u8; SECTOR];
        for (i, b) in mbr[440..512].iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap();
        }
        let table: Vec<u8> = mbr[440..512].to_vec();
        let mut code = vec![0u8; SECTOR];
        for (i, b) in code.iter_mut().enumerate() {
            *b = u8::try_from(i % 253).unwrap();
        }
        write_mbr_code(&mut mbr, &code).expect("a full sector of code is enough");
        assert_eq!(&mbr[..MBR_CODE_LEN], &code[..MBR_CODE_LEN], "the code is written");
        assert_eq!(&mbr[440..512], &table[..], "the table and its signature are untouched");
    }

    #[test]
    fn a_short_mbr_file_is_refused_instead_of_half_written() {
        let mut mbr = [0u8; SECTOR];
        let code = [0u8; 100];
        let err = write_mbr_code(&mut mbr, &code).expect_err("100 bytes of code cannot fill 440");
        assert!(err.contains("440"), "{err}");
    }

    #[test]
    fn a_fat16_partition_has_the_geometry_and_hidden_sectors_it_was_given() {
        let geometry = fat_partition_geometry();
        let fat = Fat16::format(u32::try_from(BOOT_PART_SECTORS).unwrap(), u32::try_from(BOOT_PART_START).unwrap(), geometry);
        let bpb = fat.image();
        assert_eq!(&bpb[54..62], b"FAT16   ");
        assert_eq!(u16::from_le_bytes([bpb[24], bpb[25]]), geometry.1);
        assert_eq!(u16::from_le_bytes([bpb[26], bpb[27]]), geometry.0);
        assert_eq!(
            u32::from_le_bytes([bpb[28], bpb[29], bpb[30], bpb[31]]),
            u32::try_from(BOOT_PART_START).unwrap()
        );
        assert_eq!(bpb[13], 1, "one sector per cluster, as the fixture uses");
    }

    #[test]
    fn the_fat_is_large_enough_for_the_clusters_it_describes() {
        let total = u32::try_from(BOOT_PART_SECTORS).unwrap();
        let fatsz = fat16_sectors_per_fat(total, 4, 512, 1);
        let root = 512u32 * 32 / 512;
        let data = total - (4 + 2 * u32::from(fatsz) + root);
        let clusters = u64::from(data);
        let entries_that_fit = u64::from(fatsz) * 512 / 2;
        assert!(entries_that_fit >= clusters + 2, "{} < {} + 2", entries_of(fatsz), clusters);
        // and one sector fewer would not be enough, so the loop stopped at the right place
        let smaller = u64::from(fatsz - 1) * 512 / 2;
        assert!(smaller < clusters + 2, "the FAT could have been one sector smaller");
    }

    fn entries_of(fatsz: u16) -> u64 {
        u64::from(fatsz) * 512 / 2
    }

    #[test]
    fn a_file_is_placed_where_the_directory_says_it_is() {
        let mut fat = Fat16::format(32768, 2048, (16, 63));
        let payload = vec![0x5Au8; 3000];
        let first = fat.put("FREELDR.SYS", &payload).expect("8.3 name");
        assert_eq!(first, 2, "the first file starts at cluster 2");
        let image = fat.image();
        let reserved = u16::from_le_bytes([image[14], image[15]]);
        let fatsz = u16::from_le_bytes([image[22], image[23]]);
        let data_start = u32::from(reserved) + 2 * u32::from(fatsz) + 32;
        let off = (data_start + (first - 2)) as usize * SECTOR;
        assert_eq!(&image[off..off + payload.len()], &payload[..]);
        // and the FAT chain describes ceil(3000/512) = 6 clusters, linked and terminated
        let clusters = 3000u32.div_ceil(512);
        let fat_off = u32::from(reserved) as usize * SECTOR;
        for c in 2..2 + clusters {
            let at = fat_off + c as usize * 2;
            let value = u16::from_le_bytes([image[at], image[at + 1]]);
            let expected = if c + 1 == 2 + clusters { 0xFFFF } else { u16::try_from(c + 1).unwrap() };
            assert_eq!(value, expected, "FAT entry for cluster {c}");
        }
    }

    #[test]
    fn a_name_that_cannot_be_8_3_is_refused() {
        let mut fat = Fat16::format(32768, 2048, (16, 63));
        assert!(fat.put("averylongname.sys", &[0u8; 4]).is_err());
        assert!(fat.put("FREELDR.SYST", &[0u8; 4]).is_err());
        assert!(fat.put("FREELDR.SYS", &[0u8; 4]).is_ok());
    }

    #[test]
    fn partition_entries_carry_the_type_the_flag_and_the_start() {
        let geometry = (255u16, 63u16);
        let entry = partition_entry(FAT16_PART_TYPE, true, BOOT_PART_START, BOOT_PART_SECTORS, geometry);
        assert_eq!(entry[0], 0x80);
        assert_eq!(entry[4], FAT16_PART_TYPE);
        assert_eq!(
            u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]),
            u32::try_from(BOOT_PART_START).unwrap()
        );
        let f2fs = partition_entry(F2FS_PART_TYPE, false, F2FS_PART_START, 1000, geometry);
        assert_eq!(f2fs[0], 0x00);
        assert_eq!(f2fs[4], F2FS_PART_TYPE);
    }

    #[test]
    fn the_ini_names_the_system_partition_and_both_debug_forms() {
        let ini = boot_ini(2);
        assert!(ini.contains(r"SystemPath=multi(0)disk(0)rdisk(0)partition(2)\ReactOS"), "{ini}");
        assert!(ini.contains("Debug=/DEBUG /DEBUGPORT=COM1"), "the loader's form takes slashes");
        assert!(ini.contains("Options=DEBUG DEBUGPORT=COM1"), "the kernel's form does not");
    }

    #[test]
    fn staging_a_disk_and_reading_it_back_reports_then_catches_a_tampered_field() {
        let dir = std::env::temp_dir().join(format!("f2fsnt-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bootsect")).expect("temp dir");
        std::fs::create_dir_all(dir.join("freeldr")).expect("temp dir");

        let f2fs = dir.join("f2fs.img");
        std::fs::write(&f2fs, vec![0xA5u8; 4096]).expect("synthetic system partition");

        let mut mbr = vec![0u8; 512];
        mbr[0] = 0x33;
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        std::fs::write(dir.join("bootsect/dosmbr.bin"), &mbr).expect("mbr");
        let mut vbr = vec![0xBBu8; 512];
        vbr[0] = 0xEB;
        vbr[1] = 0x3C;
        vbr[2] = 0x90;
        vbr[510] = 0x55;
        vbr[511] = 0xAA;
        std::fs::write(dir.join("bootsect/fat.bin"), &vbr).expect("vbr");
        std::fs::write(dir.join("freeldr/freeldr.sys"), vec![1u8; 5000]).expect("loader");
        std::fs::write(dir.join("freeldr/rosload.exe"), vec![2u8; 3000]).expect("second stage");
        let ini = dir.join("freeldr.ini");
        std::fs::write(&ini, boot_ini(2)).expect("ini");

        let disk = dir.join("disk.img");
        let plan = Staging {
            disk: disk.clone(),
            disk_bytes: 64 * 1024 * 1024,
            f2fs,
            files: vec![
                (String::from("FREELDR.SYS"), dir.join("freeldr/freeldr.sys")),
                (String::from("ROSLOAD.EXE"), dir.join("freeldr/rosload.exe")),
                (String::from("FREELDR.INI"), ini),
            ],
            mbr: dir.join("bootsect/dosmbr.bin"),
            vbr: dir.join("bootsect/fat.bin"),
        };
        stage(&plan).expect("a 64 MiB disk has room for both partitions");
        assert_eq!(verify(&disk).expect("readable"), Vec::<String>::new(), "a fresh staging holds");

        // Tamper with the hidden-sector field of the boot sector: the partition table and the BPB now disagree.
        let mut bytes = std::fs::read(&disk).expect("read back");
        let at = usize::try_from(BOOT_PART_START).unwrap() * SECTOR + 28;
        bytes[at] ^= 0xFF;
        std::fs::write(&disk, &bytes).expect("write back");
        let problems = verify(&disk).expect("readable");
        assert!(
            problems.iter().any(|p| p.contains("hidden sectors")),
            "the checker must name the field it found wrong: {problems:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chs_encoding_matches_the_geometry_it_is_given() {
        // sector 2048 with 255 heads / 63 sectors: cylinder 0, head 32, sector 33
        let (head, cyl_low, sector_and_cyl_high) = chs_for(2048, 255, 63);
        assert_eq!(head, 32);
        assert_eq!(cyl_low, 0);
        assert_eq!(sector_and_cyl_high & 0x3F, 33);
        // and with 16 heads: cylinder 2, head 0, sector 33 (2:0:33)
        let (head, cyl_low, sector_and_cyl_high) = chs_for(2048, 16, 63);
        assert_eq!(head, 0);
        assert_eq!(cyl_low, 2);
        assert_eq!(sector_and_cyl_high & 0x3F, 33);
    }
}
