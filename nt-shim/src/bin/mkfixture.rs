// SPDX-License-Identifier: GPL-2.0-only
//! Builds the one fixture the CLI cannot: a **dirty but consistent** F2FS volume.
//!
//! `f2fsnt corrupt` makes volumes *damaged*; what `Chkdsk`'s `CheckOnlyIfDirty` parameter needs is a
//! volume that is undamaged but was not cleanly unmounted.  The project's own writer produces exactly
//! that: `Writer::checkpoint(false)` clears `CP_UMOUNT_FLAG`
//! (`crates/f2fs-core/src/mutate.rs:2245-2255`) and commits, which is what a crash leaves behind.
//!
//! Deliberately not built by default (`required-features = ["fixtures"]` in `Cargo.toml`): it is test
//! scaffolding, not part of `uf2fs.dll`, and `cargo build` for the DLL should not produce it.
//!
//! ```sh
//! cargo build --features fixtures --bin mkfixture -j1
//! ./target/debug/mkfixture dirty copy-of-clean.img
//! ```

use f2fs_core::mutate::Writer;
use f2fs_core::BlockDevice;
use f2fs_host::FileDevice;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or("usage: mkfixture dirty <image>")?;
    let path = args.next().ok_or("usage: mkfixture dirty <image>")?;
    match command.as_str() {
        "dirty" => {
            let dev = FileDevice::open(&path, true)?;
            let mut writer = Writer::open(&dev)?;
            writer.checkpoint(false)?;
            // `IoError` is the core's own type and does not implement `std::error::Error`.
            dev.flush().map_err(|e| format!("flush failed: {e}"))?;
            println!("{path}: committed a checkpoint without CP_UMOUNT_FLAG (a dirty volume)");
            Ok(())
        }
        other => Err(format!("unknown command {other}; only `dirty` exists").into()),
    }
}
