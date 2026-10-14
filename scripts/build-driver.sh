#!/usr/bin/env bash
# Build `f2fs.sys`: the driver, as a PE image the kernel loader would accept.
#
# Two things here are not obvious and both were learned the hard way:
#
#   * **`-Z build-std` with `-C panic=abort`.**  The prebuilt `core` and `alloc` for this target are
#     compiled with `panic=unwind`, so they carry unwind tables and reference the Windows unwinder in
#     KERNEL32.  A kernel-mode image may not import a user-mode DLL, and it cannot unwind anyway, so
#     the runtime is rebuilt here with the same `panic=abort` the driver uses.  `compiler-builtins-mem`
#     supplies `memcpy` and friends, which are otherwise expected from a C runtime a driver has not
#     got.  This needs nightly, which is why the toolchain is explicit.
#   * **the check afterwards.**  `cargo check` cannot tell a loadable image from an unloadable one;
#     `scripts/check-driver-image.py` asserts the subsystem, the entry point, and that the only import
#     is `ntoskrnl.exe`.  Building without checking is how this driver spent many rounds compiling and
#     never being an image.
set -euo pipefail

cd "$(dirname "$0")/.." || exit 1
export CARGO_INCREMENTAL=0
export RUST_MIN_STACK=16777216   # rustc segfaults on this crate without a larger stack

cargo +nightly build -j "${JOBS:-2}" --release -p f2fs-nt --target x86_64-pc-windows-gnu \
    -Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem

built=target/x86_64-pc-windows-gnu/release/f2fs_nt.dll
install -D -m 0644 "$built" target/x86_64-pc-windows-gnu/release/f2fs.sys
echo "built $(stat -c%s target/x86_64-pc-windows-gnu/release/f2fs.sys) bytes -> f2fs.sys"

python3 scripts/check-driver-image.py target/x86_64-pc-windows-gnu/release/f2fs.sys \
    symbol:DbgPrint symbol:ExAllocatePoolWithTag symbol:ExFreePoolWithTag \
    symbol:IoCompleteRequest symbol:IoCreateDevice symbol:IoRegisterFileSystem \
    defines:DriverEntry defines:__rust_alloc_error_handler
