// SPDX-License-Identifier: GPL-2.0-only
//! `f2fsnt` — inspect F2FS volumes.
//!
//! Subcommands are added as the corresponding core functionality lands.

#![deny(missing_docs)]

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("version") | Some("--version") | Some("-V") => {
            println!("f2fsnt {}", env!("CARGO_PKG_VERSION"));
        }
        Some(other) => {
            eprintln!("f2fsnt: unknown subcommand {other:?}");
            std::process::exit(2);
        }
        None => {
            eprintln!("usage: f2fsnt <command> [args]");
            std::process::exit(2);
        }
    }
}
