// SPDX-License-Identifier: GPL-2.0-only
//! `f2format` — create an F2FS volume, optionally without writing anything.
//!
//! The interesting part is not the call to [`f2fs_core::format`] but what happens
//! around it: an existing volume is refused unless it is asked for explicitly, a
//! request that cannot be honoured is refused *before* a byte is written, `--dry-run`
//! derives and prints the geometry without touching the device, and the result is
//! probed again afterwards rather than assumed.

use std::io::Write;

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::error::Error;
use f2fs_core::format::{format, plan, FormatOptions, ALLOWED_WRITE_FEATURES};
use f2fs_core::layout::{feature_bit, feature_list, FEATURE_NAMES};
use f2fs_core::superblock::Superblock;
use f2fs_core::vfs::{probe_volume, ProbeOutcome};

use crate::CliResult;

/// Exit status when the target already holds a volume and `--force` was not given.
pub const EXIT_REFUSED: u8 = 3;
/// Exit status when the volume could not be probed back after being written.
pub const EXIT_UNVERIFIED: u8 = 4;

/// What the user asked for.
#[derive(Debug, Clone)]
pub struct FormatRequest {
    /// Derive and print the geometry, writing nothing.
    pub dry_run: bool,
    /// Write even if the target already holds a mountable volume.
    pub force: bool,
    /// A comma-separated list of feature names, or empty for none.
    pub features: String,
    /// The volume label.
    pub label: String,
    /// The volume uuid in canonical form, or empty for a generated one.
    pub uuid: String,
    /// Overprovision segments, if the user overrode the derived value.
    pub overprovision_segments: Option<u32>,
    /// Reserved (GC) segments, if the user overrode the derived value.
    pub reserved_segments: Option<u32>,
    /// Segments per section (`mkfs.f2fs -s N`), the superblock's `segs_per_sec`.
    pub segs_per_sec: u32,
    /// Write the metadata only, leaving the rest of the device untouched (`mkfs.f2fs`'s default behaviour).
    ///
    /// Without this the whole device is zeroed first, which makes an image reproducible but costs one write per
    /// block: on a 1.5 GiB volume through ReactOS under TCG that is hours, so the installer's format asks for the
    /// quick form.  The metadata written is identical either way.
    pub quick: bool,
}

impl Default for FormatRequest {
    fn default() -> Self {
        Self {
            dry_run: false,
            force: false,
            features: String::new(),
            label: String::from("f2fsnt"),
            uuid: String::new(),
            overprovision_segments: None,
            reserved_segments: None,
            segs_per_sec: 1,
            quick: false,
        }
    }
}

/// The feature names this tool knows, and whether it can actually write each.
///
/// A name that is known but unsupported is refused *by name* rather than as an
/// unknown string, because "cannot write `inode_checksum`" is actionable and
/// "unknown feature" is not.
#[must_use]
pub fn feature_table() -> Vec<(&'static str, u32, bool)> {
    FEATURE_NAMES
        .iter()
        .map(|(name, bit)| (*name, *bit, bit & ALLOWED_WRITE_FEATURES != 0))
        .collect()
}

/// Turns a comma-separated feature list into a mask, refusing anything unwritable.
///
/// # Errors
/// Names the feature that cannot be written, or the one that is not a feature.
pub fn parse_features(list: &str) -> Result<u32, String> {
    let mut mask = 0u32;
    for raw in list.split(',') {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let Some(bit) = feature_bit(name) else {
            let known: Vec<&str> = FEATURE_NAMES.iter().map(|(n, _)| *n).collect();
            return Err(format!(
                "unknown feature {name:?}; this tool knows {}",
                known.join(", ")
            ));
        };
        if bit & ALLOWED_WRITE_FEATURES == 0 {
            return Err(format!(
                "feature {name:?} cannot be written yet: a volume that claims it while \
                 the writer does not honour it is wrong from the moment it is created \
                 (features this tool can write: {})",
                feature_list(ALLOWED_WRITE_FEATURES)
            ));
        }
        mask |= bit;
    }
    Ok(mask)
}

/// Parses a canonical `8-4-4-4-12` uuid into its on-disk byte order.
///
/// The inverse of [`crate::uuid_string`], including the mixed endianness: the first
/// three groups are printed most-significant byte first and stored little-endian.
///
/// # Errors
/// If the text is not a canonical uuid.
pub fn parse_uuid(text: &str) -> Result<[u8; 16], String> {
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("{text:?} is not a uuid of the form 8-4-4-4-12"));
    }
    let byte = |i: usize| -> u8 {
        u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("checked as hex above")
    };
    let mut out = [0u8; 16];
    // Groups 1-3 are stored least-significant byte first, group 4 in order.
    for (i, slot) in out.iter_mut().take(4).enumerate() {
        *slot = byte(3 - i);
    }
    for (i, slot) in out.iter_mut().skip(4).take(2).enumerate() {
        *slot = byte(5 - i);
    }
    for i in 0..2 {
        out[6 + i] = byte(7 - i);
    }
    for i in 0..8 {
        out[8 + i] = byte(8 + i);
    }
    Ok(out)
}

/// A uuid from the kernel's random source, or a time-derived one if that fails.
fn generate_uuid() -> [u8; 16] {
    let mut out = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut out))
        .is_ok()
    {
        // Version 4, variant 1, so the result is a well-formed random uuid.
        out[6] = (out[6] & 0x0f) | 0x40;
        out[8] = (out[8] & 0x3f) | 0x80;
        return out;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    for (i, b) in out.iter_mut().enumerate() {
        *b = ((nanos >> ((i % 16) * 8)) & 0xff) as u8 ^ (i as u8).wrapping_mul(31);
    }
    out[6] = (out[6] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

/// The derived geometry, in the same shape `info` reports a mounted volume.
fn plan_text(geo: &f2fs_core::superblock::Geometry, req: &FormatRequest, uuid: &[u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "volume name    : {}", req.label);
    let _ = writeln!(s, "uuid           : {}", crate::uuid_string(uuid));
    let _ = writeln!(
        s,
        "features       : {:#010x} ({})",
        geo.feature,
        feature_list(geo.feature)
    );
    let _ = writeln!(
        s,
        "layout         : {} blocks of {} bytes, {} segments ({} main), {} per segment",
        geo.block_count,
        f2fs_core::layout::BLK_SIZE,
        geo.segment_count,
        geo.segment_count_main,
        geo.blocks_per_seg
    );
    // A section is `segs_per_sec` segments of 2 MiB: the layout knob `mkfs.f2fs -s` sets, shown
    // with the section size it implies rather than as a bare number.
    let _ = writeln!(
        s,
        "sections       : {} segments per section ({} MiB each), {} sections",
        geo.segs_per_sec,
        geo.segs_per_sec * 2,
        geo.sections
    );
    let _ = writeln!(
        s,
        "areas          : cp={} sit={} nat={} ssa={} main={}",
        geo.cp_blkaddr, geo.sit_blkaddr, geo.nat_blkaddr, geo.ssa_blkaddr, geo.main_blkaddr
    );
    // `user_block_count` lives in the *checkpoint*, which a dry run does not have, so
    // this reports the main area itself rather than the usable figure.
    let _ = writeln!(
        s,
        "main area      : {} blocks ({} bytes) before overprovision",
        u64::from(geo.segment_count_main) * u64::from(geo.blocks_per_seg),
        u64::from(geo.segment_count_main) * u64::from(geo.blocks_per_seg)
            * f2fs_core::layout::BLK_SIZE as u64
    );
    s
}

impl FormatRequest {
    fn options(&self, uuid: &[u8; 16]) -> Result<FormatOptions, String> {
        let features = parse_features(&self.features)?;
        // `-s 0` is not representable: `segs_per_sec` is a divisor, the kernel and `fsck.f2fs`
        // both reject a zero, and `mkfs.f2fs -s 0` dies of SIGFPE rather than reporting anything
        // (measured, exit 136).  Refused here, before a byte is written.
        if self.segs_per_sec == 0 {
            return Err(String::from(
                "--segs-per-sec must be at least 1: F2FS's segs_per_sec divides segments into \
                 sections, the kernel and fsck.f2fs reject a zero in it, and there is no \
                 zero-segment section to mean",
            ));
        }
        // The on-disk field is a fixed-size string, so an over-long label is refused
        // rather than silently truncated: a truncation would be invisible afterwards.
        let mut label = self.label.clone();
        if label.len() > 512 {
            return Err(format!("label {:?} is longer than 512 bytes", self.label));
        }
        Ok(FormatOptions {
            label: core::mem::take(&mut label),
            uuid: *uuid,
            version: String::from(env!("CARGO_PKG_VERSION")),
            reserved_segments: self.reserved_segments,
            overprovision_segments: self.overprovision_segments,
            segs_per_sec: self.segs_per_sec,
            features,
            zero_whole_device: !self.quick,
        })
    }
}

/// Creates a volume, or reports what would be created.
///
/// # Errors
/// If the target already holds a volume and `force` is unset, if the request cannot
/// be honoured, or if the result does not probe back as a mountable F2FS volume.
pub fn run(dev: &dyn BlockDevice, req: &FormatRequest, out: &mut dyn Write) -> CliResult<u8> {
    let uuid = if req.uuid.is_empty() {
        generate_uuid()
    } else {
        parse_uuid(&req.uuid).map_err(std::io::Error::other)?
    };
    let opts = match req.options(&uuid) {
        Ok(opts) => opts,
        Err(reason) => {
            // A request that cannot be honoured is a refusal rather than a failure:
            // nothing has been touched, and the exit status says which it was.
            writeln!(out, "{reason}")?;
            return Ok(EXIT_REFUSED);
        }
    };

    // Refuse to destroy a filesystem that is there, unless asked.  `probe_volume` is
    // the same recogniser a mount uses, so this refuses exactly the volumes the
    // driver would claim rather than a guess about what is on the device.
    match probe_volume(dev) {
        ProbeOutcome::Mountable { .. } if !req.force => {
            writeln!(
                out,
                "refusing to write: the target already holds an F2FS volume (pass --force \
                 to overwrite it)"
            )?;
            return Ok(EXIT_REFUSED);
        }
        ProbeOutcome::Mountable { .. } => {
            writeln!(out, "warning: overwriting the existing F2FS volume on this target")?;
        }
        _ => {}
    }

    if req.dry_run {
        let geo = match plan(dev.block_count(), &opts) {
            Ok(geo) => geo,
            // A layout the format cannot represent (`--segs-per-sec` too large for this device, or
            // a device too small for one) is a refusal with the reason, exactly like a feature the
            // writer cannot honour: nothing has been touched.
            Err(Error::Unsupported { what }) => {
                writeln!(out, "refusing to format: {what}")?;
                return Ok(EXIT_REFUSED);
            }
            Err(e) => return Err(e.into()),
        };
        write!(
            out,
            "would create (nothing written):\n{}",
            plan_text(&geo, req, &uuid)
        )?;
        return Ok(0);
    }

    let report = match format(dev, &opts) {
        Ok(report) => report,
        Err(Error::UnsupportedFeature { feature }) => {
            writeln!(out, "cannot write features: {}", feature_list(feature))?;
            return Ok(EXIT_REFUSED);
        }
        // `format()` derives the geometry *before* it writes anything, so an unrepresentable
        // `--segs-per-sec` is still a refusal rather than a half-formatted device.
        Err(Error::Unsupported { what }) => {
            writeln!(out, "refusing to format: {what}")?;
            return Ok(EXIT_REFUSED);
        }
        Err(e) => return Err(e.into()),
    };
    // `IoError` is the core's own type and does not implement `std::error::Error`, so
    // it is wrapped rather than converted.
    dev.flush().map_err(Error::Io)?;

    // Prove it: read the superblock and the checkpoint back the way a mount would.
    let sb = Superblock::read(dev)?;
    if !probe_volume(dev).is_mountable() {
        writeln!(out, "the volume written cannot be mounted back; not claiming success")?;
        return Ok(EXIT_UNVERIFIED);
    }
    let ck = f2fs_core::checkpoint::Checkpoint::read(dev, &sb)?;
    writeln!(
        out,
        "formatted {} blocks, {} usable",
        sb.geometry.block_count,
        ck.raw.user_block_count * f2fs_core::layout::BLK_SIZE as u64
    )?;
    writeln!(out, "volume name    : {}", sb.volume_name())?;
    writeln!(out, "uuid           : {}", crate::uuid_string(&sb.raw.uuid))?;
    writeln!(
        out,
        "features       : {:#010x} ({})",
        sb.raw.feature,
        feature_list(sb.raw.feature)
    )?;
    writeln!(out, "state          : {}", crate::state_string(&ck))?;
    writeln!(out, "blocks written : {}", report.blocks_written)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2fs_core::blockdev::VecDevice;
    use f2fs_host::FileDevice;

    #[test]
    fn the_feature_table_separates_known_from_writable() {
        let table = feature_table();
        assert!(table.len() >= 10);
        // `extra_attr` is the one bit the writer honours, and it is a real one.
        assert!(table.contains(&("extra_attr", 0x8, true)));
        assert!(table.contains(&("inode_checksum", 0x20, false)));
    }

    #[test]
    fn features_are_refused_by_name_not_as_unknown_text() {
        assert_eq!(parse_features("").unwrap(), 0);
        assert_eq!(parse_features("extra_attr").unwrap(), 0x8);
        assert_eq!(parse_features(" extra_attr , extra_attr ").unwrap(), 0x8);
        // Known but unwritable: the message must name it and say why.
        let e = parse_features("inode_checksum").unwrap_err();
        assert!(e.contains("inode_checksum"), "{e}");
        assert!(e.contains("cannot be written"), "{e}");
        // Not a feature at all: a different, honest complaint.
        let e = parse_features("nonsense").unwrap_err();
        assert!(e.contains("unknown feature"), "{e}");
    }

    /// **The flag, through the same path the binary uses.**  `run()` is what `f2format` calls after
    /// parsing `-s`, so this covers the plumbing from the request to the on-disk field: the numbers
    /// are the reference's for a 128 MiB image at `-s 4` (`dump.f2fs` on `mkfs.f2fs -s 4`, measured).
    #[test]
    fn segs_per_sec_reaches_the_superblock_and_impossible_values_are_refused() {
        let dev = VecDevice::zeroed(32_768);
        let req = FormatRequest { segs_per_sec: 4, ..Default::default() };
        let mut out = Vec::new();
        assert_eq!(run(&dev, &req, &mut out).unwrap(), 0);
        let sb = Superblock::read(&dev).expect("read back what we formatted");
        assert_eq!(sb.raw.segs_per_sec, 4, "the flag reached segs_per_sec");
        assert_eq!(sb.raw.section_count, 13, "sections for 128 MiB at -s 4");
        assert_eq!(sb.raw.segment_count_main, 52);
        assert_eq!(sb.raw.segment0_blkaddr, 2_048, "the volume is zone-aligned");

        // Zero: refused (exit 3) with the reason, and nothing written.
        let dev = VecDevice::zeroed(32_768);
        let mut out = Vec::new();
        let req = FormatRequest { segs_per_sec: 0, ..Default::default() };
        assert_eq!(run(&dev, &req, &mut out).unwrap(), EXIT_REFUSED);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("--segs-per-sec"), "{text}");
        assert!(text.contains("at least 1"), "{text}");
        assert!(!probe_volume(&dev).is_mountable(), "a refusal writes nothing");

        // A value the device cannot hold: refused with the reason, also writing nothing.
        let mut out = Vec::new();
        let req = FormatRequest { segs_per_sec: 40, ..Default::default() };
        assert_eq!(run(&dev, &req, &mut out).unwrap(), EXIT_REFUSED);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("refusing to format"), "{text}");
        assert!(text.contains("larger than the volume's segment count"), "{text}");
        assert!(!probe_volume(&dev).is_mountable());
    }

    #[test]
    fn a_uuid_round_trips_through_the_printer() {
        let text = "5c8ec570-4022-4000-874a-653351ab10f0";
        let bytes = parse_uuid(text).unwrap();
        assert_eq!(crate::uuid_string(&bytes), text);
        // And the mixed endianness is real: the first four bytes are reversed.
        assert_eq!(bytes[0], 0x70);
        assert_eq!(bytes[1], 0xc5);
        assert_eq!(bytes[15], 0xf0);
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let dev = VecDevice::zeroed(16384);
        let snapshot = |dev: &VecDevice| -> Vec<Vec<u8>> {
            (0..4u64)
                .map(|b| {
                    let mut buf = vec![0u8; f2fs_core::layout::BLK_SIZE];
                    dev.read_block(b, &mut buf).expect("read");
                    buf
                })
                .collect()
        };
        let before = snapshot(&dev);
        let req = FormatRequest { dry_run: true, ..FormatRequest::default() };
        let mut out = Vec::new();
        assert_eq!(run(&dev, &req, &mut out).unwrap(), 0);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("nothing written"), "{text}");
        assert!(text.contains("features"), "{text}");
        // Every block is still zero, and the volume is not mountable.
        assert_eq!(snapshot(&dev), before, "a dry run must not touch the device");
        assert!(!probe_volume(&dev).is_mountable());
    }

    #[test]
    fn an_existing_volume_is_refused_without_force() {
        let dev = VecDevice::zeroed(16384);
        let mut out = Vec::new();
        assert_eq!(run(&dev, &FormatRequest::default(), &mut out).unwrap(), 0);
        assert!(probe_volume(&dev).is_mountable());

        // Second run: refused, and the volume is left alone.
        let req = FormatRequest::default();
        let mut out = Vec::new();
        assert_eq!(run(&dev, &req, &mut out).unwrap(), EXIT_REFUSED);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("already holds"), "{text}");
        assert!(probe_volume(&dev).is_mountable());

        // With --force it goes through.
        let req = FormatRequest { force: true, ..FormatRequest::default() };
        let mut out = Vec::new();
        assert_eq!(run(&dev, &req, &mut out).unwrap(), 0);
    }

    #[test]
    fn the_writable_feature_actually_appears_in_the_superblock() {
        let dev = VecDevice::zeroed(16384);
        let req = FormatRequest {
            features: String::from("extra_attr"),
            ..FormatRequest::default()
        };
        let mut out = Vec::new();
        assert_eq!(run(&dev, &req, &mut out).unwrap(), 0);
        let sb = Superblock::read(&dev).unwrap();
        assert_eq!(sb.geometry.feature & 0x8, 0x8, "extra_attr is set");
        assert_eq!(
            sb.unsupported_features(),
            0,
            "the volume must not claim a feature the core cannot read"
        );
    }

    #[test]
    fn an_unwritable_feature_is_refused_before_anything_is_written() {
        let dev = VecDevice::zeroed(16384);
        let req = FormatRequest {
            features: String::from("inode_checksum"),
            ..FormatRequest::default()
        };
        let mut out = Vec::new();
        // Refused, not failed: the exit status distinguishes them, and the message
        // has to name the feature and say why it cannot be written.
        assert_eq!(run(&dev, &req, &mut out).unwrap(), EXIT_REFUSED);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("inode_checksum"), "{text}");
        assert!(text.contains("cannot be written"), "{text}");
        assert!(!probe_volume(&dev).is_mountable(), "nothing may have been written");
    }
    /// The external verdict, and the only test here that matters to a stranger: does
    /// `fsck.f2fs` accept a volume `f2format` created, without repairing anything?
    ///
    /// Skipped when the reference tools are absent, like the host oracle tests.
    #[test]
    fn fsck_f2fs_accepts_a_volume_this_formatter_created() {
        if std::process::Command::new("fsck.f2fs").arg("-V").output().is_err() {
            eprintln!("SKIP: no fsck.f2fs");
            return;
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../oracle/img")
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from("oracle/img"));
        std::fs::create_dir_all(&dir).expect("img dir");
        let image = dir.join("f2format-out.img");
        {
            let f = std::fs::File::create(&image).expect("create image");
            f.set_len(64 << 20).expect("size the image");
        }
        let req = FormatRequest {
            features: String::from("extra_attr"),
            label: String::from("f2format"),
            uuid: String::from("5c8ec570-4022-4000-874a-653351ab10f0"),
            ..FormatRequest::default()
        };
        let mut out = Vec::new();
        {
            let dev = FileDevice::open(&image, true).expect("open writable");
            assert_eq!(run(&dev, &req, &mut out).unwrap(), 0);
            dev.flush().expect("flush");
        }
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.contains("extra_attr"), "{text}");
        assert!(text.contains("5c8ec570"), "the uuid the user chose: {text}");

        // Our own recogniser agrees.
        {
            let dev = FileDevice::open_read_only(&image).expect("reopen");
            assert!(f2fs_core::vfs::probe_volume(&dev).is_mountable());
        }

        // And the reference checker has to accept it without acting.
        let o = std::process::Command::new("fsck.f2fs")
            .arg("-f")
            .arg(&image)
            .output()
            .expect("fsck.f2fs");
        let fsck = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        eprintln!("--- fsck.f2fs after f2format ---\n{fsck}");
        let problems: Vec<&str> = fsck
            .lines()
            .filter(|l| {
                l.starts_with("[FIX]")
                    || l.starts_with("[ASSERT]")
                    || l.starts_with("Error:")
                    || l.contains("[Not Ok")
                    || l.contains("[Fail]")
            })
            .collect();
        assert!(problems.is_empty(), "fsck.f2fs had to act:\n{problems:#?}\n{fsck}");
        assert!(
            fsck.contains("extra_attr"),
            "fsck should see the extra_attr the formatter set:\n{fsck}"
        );
    }

}
