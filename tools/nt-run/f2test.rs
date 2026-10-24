//! In-VM probe for the F2FS driver.
//!
//! It reports what the kernel offers, then tries to reach the F2FS volume three ways, because which
//! one works is something only the running system can say:
//!
//! * `\\.\PhysicalDriveN` -- opens the disk underneath, which is what makes the I/O manager probe
//!   filesystems and send `IRP_MN_MOUNT_VOLUME` to a registered one;
//! * `\\.\X:` for every letter -- opens a mounted volume, which is what a filesystem that has
//!   claimed a drive letter answers;
//! * a path such as `X:\hello.txt` -- what the whole thing is for.
//!
//! Nothing here assumes which of those ReactOS supports; it prints what happened for each.

use std::io::Read;

fn main() {
    println!("=== f2fs driver probe ===");

    // 1. The disks.  A successful open of a disk with an unpartitioned F2FS filesystem at offset 0
    //    is where a mount attempt begins.
    for n in 0..4u32 {
        let name = format!(r"\\.\PhysicalDrive{n}");
        match std::fs::File::open(&name) {
            Ok(mut f) => {
                let mut head = [0u8; 16];
                let got = f.read(&mut head).unwrap_or(0);
                // The F2FS superblock is at 1024 and every copy starts with magic 0xF2F52010.
                let mut sb = [0u8; 8];
                let sb_ok = std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(1024)).is_ok()
                    && f.read(&mut sb).unwrap_or(0) == 8;
                println!(
                    "{name}: OPEN, first {got} bytes {:02x?}, superblock@1024 = {:02x?}{}",
                    &head[..got],
                    sb,
                    if sb_ok && u32::from_le_bytes([sb[0], sb[1], sb[2], sb[3]]) == 0xF2F5_2010 {
                        "  <-- F2FS magic"
                    } else {
                        ""
                    }
                );
            }
            Err(e) => println!("{name}: {e}"),
        }
    }

    // 2. The drive letters.
    for letter in b'C'..=b'Z' {
        let c = letter as char;
        let name = format!(r"\\.\{c}:");
        match std::fs::metadata(format!("{c}:\\")) {
            Ok(_) => println!("{c}: is a filesystem"),
            Err(e) => {
                if e.raw_os_error() != Some(2) {
                    println!("{c}: {e}");
                }
            }
        }
        let _ = name;
    }

    // 3. Read the files sload.f2fs put there, from every letter that answered.
    for letter in b'C'..=b'Z' {
        let c = letter as char;
        let path = format!(r"{c}:\hello.txt");
        if let Ok(mut f) = std::fs::File::open(&path) {
            let mut s = String::new();
            let _ = f.read_to_string(&mut s);
            println!("READ {path} -> {s:?}");
        }
    }

    println!("=== done ===");
}
