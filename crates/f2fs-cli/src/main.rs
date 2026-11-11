// SPDX-License-Identifier: GPL-2.0-only
//! `f2fsnt` — inspect and audit F2FS volumes.
//!
//! The commands themselves live in the library so they can be tested without
//! spawning a process; this file only parses arguments and maps results onto exit
//! statuses.
//!
//! Exit status: `0` success, `1` a command failed or the audit found problems, `2`
//! usage.

#![deny(missing_docs)]

use std::io;
use std::process::ExitCode;

use f2fs_cli::CliResult;
use f2fs_host::FileDevice;

fn main() -> ExitCode {
    match dispatch() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("f2fsnt: {e}");
            ExitCode::from(1)
        }
    }
}

fn dispatch() -> CliResult<ExitCode> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some((cmd, rest)) = argv.split_first() else {
        usage();
        return Ok(ExitCode::from(2));
    };
    // Flags and positionals are separated rather than parsed in order: no command here
    // takes a value that could be mistaken for a flag.
    let flags: Vec<&str> = rest
        .iter()
        .filter(|a| a.starts_with('-'))
        .map(String::as_str)
        .collect();
    let pos: Vec<&str> = rest
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    let recursive = flags
        .iter()
        .any(|f| matches!(*f, "-R" | "-r" | "--recursive"));

    // `<command> --help` has to work.  It is the first thing anyone types, and a command that
    // answers "--class=<name> is required" to `corrupt --help` has told the user nothing about
    // what the class names are.  Handled here, before dispatch, so every command gets it.
    if flags.iter().any(|f| matches!(*f, "-h" | "--help")) {
        usage();
        return Ok(ExitCode::SUCCESS);
    }

    // The volume is always opened read-only: every command inspects, and `extract`
    // writes only outside the volume.
    let device = |idx: usize| -> CliResult<FileDevice> {
        let path = pos
            .get(idx)
            .ok_or_else(|| format!("{cmd}: a volume (image or device path) is required"))?;
        Ok(FileDevice::open_read_only(path)?)
    };
    let path_arg = |idx: usize| -> String { pos.get(idx).copied().unwrap_or("").to_string() };

    match cmd.as_str() {
        "version" | "--version" | "-V" => {
            println!("f2fsnt {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        "help" | "--help" | "-h" => {
            usage();
            Ok(ExitCode::SUCCESS)
        }
        "info" => {
            f2fs_cli::info(&device(0)?, &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        "ls" => {
            f2fs_cli::ls(&device(0)?, &path_arg(1), recursive, &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        "cat" => {
            f2fs_cli::cat(&device(0)?, &path_arg(1), &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        // Staging the boot chain onto a disk: the MBR, the FAT16 boot partition with the loader, and the F2FS
        // system partition behind it, then a read-back of everything it just wrote.
        "stage-boot" => {
            let value = |name: &str| -> Option<String> {
                flags
                    .iter()
                    .find_map(|f| f.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
                    .map(str::to_owned)
            };
            let disk = pos
                .first()
                .ok_or_else(|| String::from("stage-boot: a disk image (to create or verify) is required"))?;
            let f2fs = value("--f2fs")
                .ok_or_else(|| String::from("stage-boot: --f2fs=<f2fs-partition.image> is required"))?;
            let loader_dir = value("--loader-dir")
                .ok_or_else(|| String::from("stage-boot: --loader-dir=<build/boot/freeldr> is required"))?;
            let ini = value("--ini");
            let size = match value("--size") {
                Some(v) => v
                    .parse::<u64>()
                    .map_err(|_| format!("stage-boot: --size={v} is not a byte count"))?,
                None => f2fs_cli::stage::DEFAULT_DISK_BYTES,
            };
            let code = f2fs_cli::stage::run(
                std::path::Path::new(disk),
                std::path::Path::new(&f2fs),
                std::path::Path::new(&loader_dir),
                ini.as_deref().map(std::path::Path::new),
                size,
                flags.contains(&"--verify-only"),
                &mut io::stdout(),
            )?;
            Ok(ExitCode::from(code))
        }
        // A second name for an existing file, which is what the boot fixture needs for a hive the loader
        // asks for in another case.  Writable by design, like `install`.
        "alias" => {
            let path = pos
                .first()
                .ok_or_else(|| String::from("alias: a volume (image or device path) is required"))?;
            let existing = pos
                .get(1)
                .ok_or_else(|| String::from("alias: the path to alias is required"))?;
            let new_name = pos
                .get(2)
                .ok_or_else(|| String::from("alias: the new name is required"))?;
            let dev = FileDevice::open(path, true)?;
            f2fs_cli::alias(&dev, existing, new_name, &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        // Renaming inside one directory: what a case-sensitive tree needs when the loader asks for another case.
        "rename" => {
            let path = pos
                .first()
                .ok_or_else(|| String::from("rename: a volume (image or device path) is required"))?;
            let existing = pos
                .get(1)
                .ok_or_else(|| String::from("rename: the path to rename is required"))?;
            let new_name = pos
                .get(2)
                .ok_or_else(|| String::from("rename: the new name is required"))?;
            let dev = FileDevice::open(path, true)?;
            f2fs_cli::rename(&dev, existing, new_name, &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        "stat" => {
            f2fs_cli::stat(&device(0)?, &path_arg(1), &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        "xattr" => {
            f2fs_cli::xattr(&device(0)?, &path_arg(1), &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        // `fsck` is accepted as an alias because that is the word a user reaches for,
        // but this is a read-only audit: it reports and never
        // repairs.
        "check" | "fsck" => {
            let problems = f2fs_cli::check(&device(0)?, &mut io::stdout())?;
            Ok(if problems == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        // In-place repair of derived state: the operation a boot-time check performs automatically.
        "install" => {
            // Flags carry their values with `=`, because the parser above separates flags from
            // positionals by the leading dash and a bare value would be read as the image path.
            let value = |name: &str| -> Option<String> {
                flags
                    .iter()
                    .find_map(|f| f.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
                    .map(str::to_owned)
            };
            let image = pos
                .first()
                .ok_or_else(|| String::from("install: an image or device path is required"))?;
            let payload = value("--payload")
                .ok_or_else(|| String::from("install: --payload=<dir> is required"))?;
            let boot = value("--boot-files");
            let align = match value("--align") {
                Some(v) => Some(
                    v.parse::<u64>()
                        .map_err(|_| format!("install: --align={v} is not a byte count"))?,
                ),
                None => None,
            };
            // **`--verify` is not `--verify-only`.**  The usage line promises that `--verify` lays the
            // image out, formats it, populates it *and* verifies it -- and verification is what install
            // does anyway.  Reading the flag as "verify only" made `install --verify` skip the install
            // and then fail to mount a file nobody had written, which reads as a broken verifier.
            let verify_only = flags.contains(&"--verify-only");
            f2fs_cli::install(
                std::path::Path::new(image),
                std::path::Path::new(&payload),
                boot.as_deref().map(std::path::Path::new),
                align,
                verify_only,
                &mut io::stdout(),
            )?;
            Ok(ExitCode::SUCCESS)
        }
        // Deliberately destructive: exists for the differential harness, so that it does not carry its own
        // copy of the on-disk layout.
        "corrupt" => {
            let class = flags
                .iter()
                .find_map(|f| f.strip_prefix("--class="))
                .ok_or_else(|| {
                    // The help text tells the user this command lists its class names, so it has to:
                    // one source for the list, in the library where `corrupt` itself reads it.
                    format!(
                        "corrupt: --class=<name> is required\n  known classes: {}",
                        f2fs_cli::CORRUPT_CLASSES.join(", ")
                    )
                })?;
            let path = pos
                .first()
                .ok_or_else(|| String::from("corrupt: a volume path is required"))?;
            f2fs_cli::corrupt(std::path::Path::new(path), class)?;
            Ok(ExitCode::SUCCESS)
        }
        "repair" => {
            let path = pos
                .first()
                .ok_or_else(|| String::from("repair: a volume path is required"))?;
            f2fs_cli::repair(std::path::Path::new(path), &mut io::stdout())?;
            Ok(ExitCode::SUCCESS)
        }
        "extract" => {
            let dest = pos
                .get(2)
                .ok_or_else(|| String::from("extract: a destination directory is required"))?;
            let written =
                f2fs_cli::extract(&device(0)?, &path_arg(1), std::path::Path::new(dest))?;
            println!("extracted {written} file(s) to {dest}");
            Ok(ExitCode::SUCCESS)
        }
        other => {
            eprintln!("f2fsnt: unknown command {other:?}\n");
            usage();
            Ok(ExitCode::from(2))
        }
    }
}

fn usage() {
    println!(
        "usage: f2fsnt <command> <volume> [args]\n\
         \n\
         commands:\n\
         \x20 info    <volume>              superblock, layout and checkpoint summary\n\
         \x20 ls  [-R] <volume> [path]      list a directory, recursively with -R\n\
         \x20 cat     <volume> <path>       write a file's content to stdout\n\
         \x20 stat    <volume> <path>       one inode in detail\n\
         \x20 xattr   <volume> <path>       list extended attributes\n\
         \x20 check   <volume>              read-only consistency audit\n\
         \x20 repair  <volume>              reconcile derived state so a dirty volume opens\n\
         \x20 extract <volume> <path> <dir>  copy a file or tree out of the volume\n\
         \x20 install <image> --payload=<dir> [--boot-files=<dir>] [--align=<bytes>] [--verify-only]\n\
         \x20                            lay out, format, populate and verify a bootable install\n\
         \x20 corrupt <volume> --class=<name>\n\
         \x20                            **destructive**: corrupt a copy on purpose, for the\n\
         \x20                            differential harness against fsck.f2fs.  The class names\n\
         \x20                            are listed by `f2fsnt corrupt <volume>` with no --class.\n\
         \x20 version\n\
         \n\
         \x20 <volume> is an image file or a device path, always opened read-only -- except by\n\
         \x20 `install` and `corrupt`, which write by design."
    );
}
