// SPDX-License-Identifier: GPL-2.0-only
//! `f2format` — create an F2FS volume.
//!
//! Exit status: `0` created (or, with `--dry-run`, described), `1` failed, `2` usage,
//! `3` refused (an existing volume without `--force`, or a feature this writer cannot
//! honour), `4` written but not verifiable.

#![deny(missing_docs)]

use std::process::ExitCode;

use f2fs_cli::format::{feature_table, run, FormatRequest};
use f2fs_host::FileDevice;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&argv) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("f2format: {e}");
            ExitCode::from(1)
        }
    }
}

fn dispatch(argv: &[String]) -> Result<u8, Box<dyn std::error::Error>> {
    let mut req = FormatRequest::default();
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let mut value = |name: &str| -> Result<String, Box<dyn std::error::Error>> {
            i += 1;
            argv.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} needs a value").into())
        };
        match arg {
            "-h" | "--help" => {
                usage();
                return Ok(0);
            }
            "-V" | "--version" => {
                println!("f2format {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "-n" | "--dry-run" => req.dry_run = true,
            "-f" | "--force" => req.force = true,
            "-F" | "--features" => req.features = value("--features")?,
            "-l" | "--label" => req.label = value("--label")?,
            "-U" | "--uuid" => req.uuid = value("--uuid")?,
            "-o" | "--overprovision" => {
                req.overprovision_segments = Some(value("--overprovision")?.parse()?);
            }
            "-r" | "--reserved" => {
                req.reserved_segments = Some(value("--reserved")?.parse()?);
            }
            "-s" | "--segs-per-sec" => {
                req.segs_per_sec = value("--segs-per-sec")?.parse()?;
            }
            "-O" | "--list-features" => {
                for (name, bit, writable) in feature_table() {
                    println!(
                        "{name:<22} {bit:#06x} {}",
                        if writable {
                            "can be written"
                        } else {
                            "refused: this writer does not honour it"
                        }
                    );
                }
                return Ok(0);
            }
            other if other.starts_with('-') => return Err(format!("unknown option {other:?}").into()),
            other => {
                if target.is_some() {
                    return Err("only one target may be given".into());
                }
                target = Some(other.to_string());
            }
        }
        i += 1;
    }
    let Some(path) = target else {
        usage();
        return Ok(2);
    };
    let dev = FileDevice::open(&path, true)?;
    run(&dev, &req, &mut std::io::stdout())
}

#[allow(clippy::unnecessary_wraps)]
fn usage() {
    println!(
        "usage: f2format [options] <device or image>\n\
         \n\
         Creates an F2FS volume.  An existing F2FS volume is refused unless --force is\n\
         given; --dry-run prints the layout it would create and writes nothing.\n\
         \n\
         \x20 -n, --dry-run          derive and print the layout, write nothing\n\
         \x20 -f, --force            overwrite an existing F2FS volume\n\
         \x20 -F, --features LIST    comma-separated feature names (see -O)\n\
         \x20 -l, --label NAME       volume label\n\
         \x20 -U, --uuid UUID        volume uuid, canonical 8-4-4-4-12 form\n\
         \x20 -o, --overprovision N  overprovision segments\n\
         \x20 -r, --reserved N       reserved (GC) segments\n\
         \x20 -s, --segs-per-sec N   segments per section (mkfs.f2fs -s; a section is N x 2 MiB).\n\
         \x20                        This is a layout knob, not a single field: it zone-aligns the\n\
         \x20                        volume, so the whole layout moves.  The value must be at least\n\
         \x20                        1 and leave the main area at least 9 sections (the kernel's\n\
         \x20                        own floor); a value the device cannot hold is refused, not\n\
         \x20                        clamped.\n\
         \x20 -O, --list-features    list the feature names and which can be written\n\
         \x20 -V, --version"
    );
}
