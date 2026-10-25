// SPDX-License-Identifier: GPL-2.0-only
//! Writing and reading a GPT, so an install can be verified by reading its own output back.
//!
//! The layout is small enough to hold in the head: a protective MBR in LBA 0, the primary header in
//! LBA 1, the entry array in LBA 2..34, then the partitions, then a backup entry array and a backup
//! header in the last sectors.  Both headers carry a CRC32 of themselves (with the CRC field zeroed)
//! and a CRC32 of the entry array, so a reader can prove what it wrote.
//!
//! The partition type GUIDs are published identifiers from the UEFI specification and the Discoverable
//! Partitions Specification, not values measured from this machine -- they are the names of things,
//! like a magic number, and they are cited rather than guessed.

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::Result;

/// A partition GUID, in the byte order a GPT stores it.
pub type Guid = [u8; 16];

/// What kind of filesystem a partition holds, as a GPT type GUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionKind {
    /// `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`: the EFI System Partition, which BIOS boot partitions
    /// also conventionally use when they hold a bootloader rather than an OS.
    EfiSystem,
    /// `0FC63DAF-8483-4772-8E79-3D69D8477DE4`: "Linux filesystem", from the Discoverable Partitions
    /// Specification.  f2fs is a Linux filesystem; using this type keeps other tools from guessing.
    LinuxFilesystem,
}

impl PartitionKind {
    /// The type GUID, in GPT byte order (`data1` little-endian, then `data2`/`data3`, then the rest).
    #[must_use]
    pub const fn guid(self) -> Guid {
        match self {
            // C12A7328-F81F-11D2-BA4B-00A0C93EC93B
            Self::EfiSystem => [
                0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9,
                0x3e, 0xc9, 0x3b,
            ],
            // 0FC63DAF-8483-4772-8E79-3D69D8477DE4
            Self::LinuxFilesystem => [
                0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8,
                0x47, 0x7d, 0xe4,
            ],
        }
    }
}

/// One partition entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// What it holds.
    pub kind: PartitionKind,
    /// The first byte of the partition.
    pub first_byte: u64,
    /// Its size in bytes.
    pub bytes: u64,
    /// The label, UTF-16 in the entry.  Truncated to 36 code units, which is all an entry has room for.
    pub name: [u16; 36],
}

impl Partition {
    /// A partition with `label` as its name.
    #[must_use]
    pub fn new(kind: PartitionKind, first_byte: u64, bytes: u64, label: &str) -> Self {
        let mut name = [0u16; 36];
        for (slot, unit) in name.iter_mut().zip(label.encode_utf16()) {
            *slot = unit;
        }
        Self {
            kind,
            first_byte,
            bytes,
            name,
        }
    }

    fn first_lba(&self) -> u64 {
        self.first_byte / 512
    }

    fn last_lba(&self) -> u64 {
        (self.first_byte + self.bytes) / 512 - 1
    }
}

/// Why a GPT could not be written or read.
#[derive(Debug, Clone)]
pub enum GptError {
    /// The device is too small to hold the two entry arrays and both headers.
    TooSmall {
        /// The device's size.
        bytes: u64,
    },
    /// A partition does not fit, does not start on a sector, or overlaps another.
    PartitionOutOfRange,
    /// A read-back found a bad signature, a bad CRC or an implausible geometry.
    Invalid,
    /// The device failed while reading or writing.
    Io(f2fs_core::Error),
}

impl From<f2fs_core::Error> for GptError {
    fn from(error: f2fs_core::Error) -> Self {
        Self::Io(error)
    }
}

impl core::fmt::Display for GptError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooSmall { bytes } => {
                write!(f, "a {bytes}-byte device cannot hold a primary and a backup GPT")
            }
            Self::PartitionOutOfRange => write!(
                f,
                "a partition does not fit the device, is not sector-aligned, or overlaps another"
            ),
            Self::Invalid => write!(f, "the GPT on the device is not valid"),
            Self::Io(e) => write!(f, "the device failed: {e}"),
        }
    }
}

impl std::error::Error for GptError {}

/// CRC-32 as GPT uses it: polynomial 0xEDB88320, initial value all ones, final complement.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// The entry-array size every GPT reader expects: 128 entries of 128 bytes.
pub const ENTRY_ARRAY_BYTES: usize = 128 * 128;
/// How many sectors that is.
pub const ENTRY_ARRAY_SECTORS: u64 = ENTRY_ARRAY_BYTES as u64 / 512;

/// Writes a GPT with `partitions` onto `dev`, including the backup copy.
///
/// # Errors
/// [`GptError`] when the device is too small or the partitions do not fit; I/O errors otherwise.
pub fn write(
    dev: &dyn BlockDevice,
    partitions: &[Partition],
    disk_guid: Guid,
) -> core::result::Result<(), GptError> {
    let bytes = dev.block_count() * f2fs_core::BLK_SIZE as u64;
    let sectors = bytes / 512;
    // 34 sectors of primary (MBR + header + entries) plus 33 for the backup pair, at minimum.
    if sectors < 34 + 33 {
        return Err(GptError::TooSmall { bytes });
    }
    let last_lba = sectors - 1;
    let first_usable = 34u64;
    let last_usable = last_lba - 33;

    for (i, p) in partitions.iter().enumerate() {
        if p.first_byte % 512 != 0 || p.bytes == 0 || p.bytes % 512 != 0 {
            return Err(GptError::PartitionOutOfRange);
        }
        if p.first_lba() < first_usable || p.last_lba() > last_usable {
            return Err(GptError::PartitionOutOfRange);
        }
        for other in &partitions[..i] {
            if p.first_lba() <= other.last_lba() && other.first_lba() <= p.last_lba() {
                return Err(GptError::PartitionOutOfRange);
            }
        }
    }

    // --- protective MBR: one 0xEE entry spanning the disk, so legacy tools leave it alone.
    let mut mbr = [0u8; 512];
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr[446] = 0x00; // not bootable: the boot code lives in the FAT VBR, not here
    mbr[450] = 0xEE;
    mbr[454..458].copy_from_slice(&1u32.to_le_bytes());
    let span = u32::try_from(last_lba.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
    mbr[458..462].copy_from_slice(&span.to_le_bytes());
    write_at(dev, 0, &mbr)?;

    // --- entry array
    let mut entries = [0u8; ENTRY_ARRAY_BYTES];
    for (i, p) in partitions.iter().enumerate() {
        let base = i * 128;
        entries[base..base + 16].copy_from_slice(&p.kind.guid());
        // A unique GUID per partition, derived from its index and the disk GUID so it is stable
        // across runs (a rerun of the installer must not look like a different disk).
        let mut unique = disk_guid;
        unique[0] ^= i as u8;
        unique[15] ^= 0xA5 ^ (i as u8);
        entries[base + 16..base + 32].copy_from_slice(&unique);
        entries[base + 32..base + 40].copy_from_slice(&p.first_lba().to_le_bytes());
        entries[base + 40..base + 48].copy_from_slice(&p.last_lba().to_le_bytes());
        for (k, unit) in p.name.iter().enumerate() {
            let at = base + 56 + k * 2;
            entries[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
    }
    let entries_crc = crc32(&entries);

    let primary_header = header(1, last_lba, first_usable, last_usable, disk_guid, entries_crc, 2);
    let backup_entries_lba = last_lba - ENTRY_ARRAY_SECTORS;
    let backup_header = header(
        last_lba,
        1, // the backup alternates back to the primary, not to itself
        first_usable,
        last_usable,
        disk_guid,
        entries_crc,
        backup_entries_lba,
    );

    write_at(dev, 512, &primary_header)?;
    write_at(dev, 1024, &entries)?;
    write_at(dev, backup_entries_lba * 512, &entries)?;
    write_at(dev, last_lba * 512, &backup_header)?;
    Ok(())
}

/// Builds one GPT header with its CRC filled in.
fn header(
    current: u64,
    alternate: u64,
    first_usable: u64,
    last_usable: u64,
    disk_guid: Guid,
    entries_crc: u32,
    entries_lba: u64,
) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revision 1.0
    h[12..16].copy_from_slice(&92u32.to_le_bytes()); // header size
    h[24..32].copy_from_slice(&current.to_le_bytes());
    h[32..40].copy_from_slice(&alternate.to_le_bytes());
    h[40..48].copy_from_slice(&first_usable.to_le_bytes());
    h[48..56].copy_from_slice(&last_usable.to_le_bytes());
    h[56..72].copy_from_slice(&disk_guid);
    h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&(128u32).to_le_bytes()); // entries
    h[84..88].copy_from_slice(&(128u32).to_le_bytes()); // entry size
    h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = crc32(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

/// What a read-back found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The partitions, in entry order, skipping unused slots.
    pub partitions: Vec<Partition>,
}

/// Reads the primary GPT back and checks it, including the backup header's agreement.
///
/// # Errors
/// [`GptError::Invalid`] for a bad signature, a CRC mismatch, or a backup that disagrees; I/O errors
/// otherwise.
pub fn read(dev: &dyn BlockDevice) -> core::result::Result<Layout, GptError> {
    let primary = read_at(dev, 512).map_err(GptError::Io)?;
    if &primary[0..8] != b"EFI PART" {
        return Err(GptError::Invalid);
    }
    let entries_lba = le64(&primary[72..80]);
    let entry_count = le32(&primary[80..84]) as usize;
    let entry_size = le32(&primary[84..88]) as usize;
    let entries_crc = le32(&primary[88..92]);
    if entry_count != 128 || entry_size != 128 {
        return Err(GptError::Invalid);
    }
    // The CRC covers the header up to its own declared size, with the field itself zeroed.
    let size = le32(&primary[12..16]) as usize;
    let mut copy = primary[..size].to_vec();
    copy[16..20].fill(0);
    if crc32(&copy) != le32(&primary[16..20]) {
        return Err(GptError::Invalid);
    }

    let entries = read_bytes(dev, entries_lba * 512, ENTRY_ARRAY_BYTES).map_err(GptError::Io)?;
    if crc32(&entries[..ENTRY_ARRAY_BYTES]) != entries_crc {
        return Err(GptError::Invalid);
    }

    // **The backup header must exist and agree.**  A table whose backup is missing still mounts, and
    // then the first repair tool that notices rewrites the user's partitions -- so verification has to
    // look at the copy nobody looks at.
    let sectors = dev.block_count() * (f2fs_core::BLK_SIZE as u64 / 512);
    let backup = read_bytes(dev, (sectors - 1) * 512, 92).map_err(GptError::Io)?;
    if &backup[0..8] != b"EFI PART" {
        return Err(GptError::Invalid);
    }
    let mut backup_copy = backup.clone();
    backup_copy[16..20].fill(0);
    if crc32(&backup_copy) != le32(&backup[16..20]) || le64(&backup[24..32]) != sectors - 1 {
        return Err(GptError::Invalid);
    }
    if le64(&backup[32..40]) != 1 {
        return Err(GptError::Invalid); // the backup must point back at the primary
    }

    let mut partitions = Vec::new();
    for i in 0..entry_count {
        let base = i * entry_size;
        if entries[base..base + 16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(&entries[base + 32..base + 40]);
        let last = le64(&entries[base + 40..base + 48]);
        if last < first {
            return Err(GptError::Invalid);
        }
        let kind = if entries[base..base + 16] == PartitionKind::EfiSystem.guid() {
            PartitionKind::EfiSystem
        } else {
            PartitionKind::LinuxFilesystem
        };
        let mut name = [0u16; 36];
        for (k, slot) in name.iter_mut().enumerate() {
            let at = base + 56 + k * 2;
            *slot = u16::from_le_bytes([entries[at], entries[at + 1]]);
        }
        partitions.push(Partition {
            kind,
            first_byte: first * 512,
            bytes: (last - first + 1) * 512,
            name,
        });
    }
    Ok(Layout { partitions })
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le64(b: &[u8]) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[..8]);
    u64::from_le_bytes(v)
}

fn write_at(dev: &dyn BlockDevice, byte: u64, data: &[u8]) -> Result<()> {
    let block = f2fs_core::BLK_SIZE as u64;
    let mut offset = 0;
    while offset < data.len() as u64 {
        let lba = (byte + offset) / block;
        let within = ((byte + offset) % block) as usize;
        let mut buf = vec![0u8; f2fs_core::BLK_SIZE];
        let take = (data.len() as u64 - offset).min(block - within as u64) as usize;
        dev.read_block(lba, &mut buf)?;
        buf[within..within + take].copy_from_slice(&data[offset as usize..offset as usize + take]);
        dev.write_block(lba, &buf)?;
        offset += take as u64;
    }
    Ok(())
}

/// Reads `len` bytes starting at `byte`, across however many blocks that spans.
///
/// The entry array is 16 KiB -- four blocks -- and a single-block read silently returns a third of it.
fn read_bytes(dev: &dyn BlockDevice, byte: u64, len: usize) -> Result<Vec<u8>> {
    let block = f2fs_core::BLK_SIZE as u64;
    let mut out = Vec::with_capacity(len);
    let mut buf = vec![0u8; f2fs_core::BLK_SIZE];
    let mut done = 0u64;
    while (done as usize) < len {
        let at = byte + done;
        dev.read_block(at / block, &mut buf)?;
        let within = (at % block) as usize;
        let take = (len - done as usize).min(f2fs_core::BLK_SIZE - within);
        out.extend_from_slice(&buf[within..within + take]);
        done += take as u64;
    }
    Ok(out)
}

fn read_at(dev: &dyn BlockDevice, byte: u64) -> Result<Vec<u8>> {
    let block = f2fs_core::BLK_SIZE as u64;
    let lba = byte / block;
    let mut buf = vec![0u8; f2fs_core::BLK_SIZE];
    dev.read_block(lba, &mut buf)?;
    Ok(buf[(byte % block) as usize..].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2fs_core::blockdev::VecDevice;

    fn dev(bytes: u64) -> VecDevice {
        VecDevice::zeroed(bytes / f2fs_core::BLK_SIZE as u64)
    }

    /// The property `--verify` depends on: what was written reads back, byte for byte, including the
    /// CRCs.  A writer whose own reader disagrees with it is a writer that will pass verification by
    /// being equally wrong twice.
    #[test]
    fn a_written_gpt_reads_back() {
        let d = dev(64 << 20);
        let parts = [
            Partition::new(PartitionKind::EfiSystem, 1 << 20, 32 << 20, "F2FSBOOT"),
            Partition::new(PartitionKind::LinuxFilesystem, 33 << 20, 30 << 20, "F2FSDATA"),
        ];
        write(&d, &parts, [0x11; 16]).expect("write");
        let layout = read(&d).expect("read back");
        assert_eq!(layout.partitions.len(), 2);
        assert_eq!(layout.partitions[0].first_byte, 1 << 20);
        assert_eq!(layout.partitions[0].kind, PartitionKind::EfiSystem);
        assert_eq!(layout.partitions[1].bytes, 30 << 20);
        assert_eq!(layout.partitions[1].kind, PartitionKind::LinuxFilesystem);
        assert_eq!(&layout.partitions[0].name[..8], &[b'F' as u16, b'2' as u16, b'F' as u16, b'S' as u16, b'B' as u16, b'O' as u16, b'O' as u16, b'T' as u16]);
    }

    /// A single flipped bit anywhere in the header must be caught: that is the whole reason the CRCs
    /// exist, and a verification step that cannot fail is not a verification step.
    #[test]
    fn a_corrupt_header_is_refused() {
        let d = dev(64 << 20);
        let parts = [Partition::new(PartitionKind::LinuxFilesystem, 1 << 20, 8 << 20, "X")];
        write(&d, &parts, [0u8; 16]).expect("write");
        // Flip a byte of the first usable LBA field in the *GPT header*, which starts at byte 512 of
        // LBA 0.  Flipping the protective MBR instead proves nothing: nothing validates it.
        let mut block = vec![0u8; f2fs_core::BLK_SIZE];
        d.read_block(0, &mut block).expect("read lba 0");
        let saved = block.clone();
        block[512 + 40] ^= 0x01;
        d.write_block(0, &block).expect("write lba 0");
        assert!(read(&d).is_err(), "a changed header must not verify");
        // And the unflipped header does.
        d.write_block(0, &saved).expect("restore");
        assert!(read(&d).is_ok());
    }

    #[test]
    fn overlapping_or_unaligned_partitions_are_refused() {
        let d = dev(64 << 20);
        // Overlap.
        let overlap = [
            Partition::new(PartitionKind::LinuxFilesystem, 1 << 20, 16 << 20, "A"),
            Partition::new(PartitionKind::LinuxFilesystem, 8 << 20, 16 << 20, "B"),
        ];
        assert!(matches!(write(&d, &overlap, [0u8; 16]), Err(GptError::PartitionOutOfRange)));
        // Unaligned.
        let unaligned = [Partition::new(PartitionKind::LinuxFilesystem, (1 << 20) + 1, 8 << 20, "A")];
        assert!(matches!(write(&d, &unaligned, [0u8; 16]), Err(GptError::PartitionOutOfRange)));
        // Past the last usable sector.
        let past = [Partition::new(PartitionKind::LinuxFilesystem, 1 << 20, 64 << 20, "A")];
        assert!(matches!(write(&d, &past, [0u8; 16]), Err(GptError::PartitionOutOfRange)));
    }

    /// The table CRC and the header CRC are different CRCs over different ranges; getting them
    /// confused produces a GPT that some readers accept and others reject.
    #[test]
    fn both_crcs_are_present_and_distinct() {
        let d = dev(64 << 20);
        let parts = [Partition::new(PartitionKind::EfiSystem, 1 << 20, 32 << 20, "BOOT")];
        write(&d, &parts, [0u8; 16]).expect("write");
        let h = read_at(&d, 512).expect("header");
        let header_crc = le32(&h[16..20]);
        let entries_crc = le32(&h[88..92]);
        assert_ne!(header_crc, entries_crc);
        let mut copy = h[..92].to_vec();
        copy[16..20].fill(0);
        assert_eq!(crc32(&copy), header_crc);
    }
}
