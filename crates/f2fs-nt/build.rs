//! Builds the SEH shim the `METHOD_NEITHER` FSCTL path needs.
//!
//! `ProbeForWrite`/`ProbeForRead` raise on an inaccessible address, and a raise with no handler is
//! a bugcheck.  The driver has no SEH frame in Rust (and `forbid(unsafe_code)` keeps it that way),
//! so the frame is built in C -- `seh-shim.c` -- and linked in as one object.  The object's
//! `ProbeForRead`/`ProbeForWrite` calls resolve against the import library, which is why `ffi.rs`
//! still declares those two (the definitions are the kernel's).
//!
//! The shim is compiled only for the two GNU Windows targets this project links with mingw; on any
//! other target the Rust side defines fallbacks that answer "unsupported".
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=seh-shim.c");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let target = env::var("TARGET").unwrap_or_default();
    let cc = match target.as_str() {
        "i686-pc-windows-gnu" => "i686-w64-mingw32-gcc",
        "x86_64-pc-windows-gnu" => "x86_64-w64-mingw32-gcc",
        // The ARM64 target has no mingw GCC on this host; the Rust fallbacks cover it.
        _ => return,
    };
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("seh-shim.o");
    let status = Command::new(cc)
        .args([
            "-c",
            "-O0",
            // The frame is built by moving esp; frame-pointer locals keep the C code correct while
            // the probe runs on the manually pushed frame.
            "-fno-omit-frame-pointer",
            "-ffreestanding",
            "-fno-builtin",
            "-o",
        ])
        .arg(&out)
        .arg("seh-shim.c")
        .status()
        .unwrap_or_else(|e| panic!("cannot run {cc}: {e}"));
    assert!(status.success(), "{cc} failed on seh-shim.c");
    // **An archive, not a bare object on the link line.**  `cargo:rustc-link-arg` appends, which put
    // the object *after* `-lntoskrnl`, so its `ProbeForRead`/`ProbeForWrite` references were seen
    // after the import library that defines them and the link failed.  A native link-lib is placed
    // before the rustflags' `-lntoskrnl`, which is the order this needs.
    let ar = out.with_file_name("libsehshim.a");
    let status = Command::new(if target.starts_with("i686") {
        "i686-w64-mingw32-ar"
    } else {
        "x86_64-w64-mingw32-ar"
    })
    .args(["crs"])
    .arg(&ar)
    .arg(&out)
    .status()
    .unwrap_or_else(|e| panic!("cannot run ar: {e}"));
    assert!(status.success(), "ar failed on seh-shim.o");
    println!("cargo:rustc-link-search=native={}", out.parent().expect("OUT_DIR").display());
    println!("cargo:rustc-link-lib=static=sehshim");
}
