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
export RUST_MIN_STACK=67108864   # rustc segfaults compiling this workspace below this; 16 MiB was still too little under build-std

# The architecture is an argument because the driver is built for two: x86-64, whose offsets this
# project measured first, and i386, which is what ReactOS's official releases run.
arch=${1:-x86_64}
# The optimisation level is a parameter because it changes what the image contains: on i386 the
# optimized build loses `IoCompleteRequest` (see docs/nt-integration.md), so the unoptimized one is
# what a VM run needs, and it should be asked for rather than arrived at by accident.
opt=${OPT_LEVEL:-3}
target="$arch-pc-windows-gnu"

# The ntoskrnl import library is generated per architecture: an import library names its thunks for
# one machine, and a 32-bit image cannot be linked against the 64-bit one.
importdir=".cargo/importlibs-$arch"
mkdir -p "$importdir"
# The names differ per architecture: x86-64 exports are undecorated, i386 stdcall ones carry `@N`.
if [ "$arch" = i686 ]; then
    def=crates/f2fs-nt/ntoskrnl-i386.def; machine=i386
else
    def=crates/f2fs-nt/ntoskrnl-x64.def; machine=i386:x86-64
fi
python3 scripts/make-ntoskrnl-def.py "$([ "$arch" = i686 ] && echo i386 || echo x86_64)" "$def"
# `-k` (--kill-at) is load-bearing: it strips the stdcall `@N` from the name the import table
    # carries, while the symbol the linker resolves stays decorated.  Without it the image imports
    # `ExAllocatePoolWithTag@12`, which nothing exports -- ntoskrnl exports the undecorated name --
    # and the loader refuses the driver with `MiResolveImageReferences failed`, which on ReactOS reads
    # "Missing driver 'ntoskrnl.exe', missing API 'ExAllocatePoolWithTag@12'".
    "$arch-w64-mingw32-dlltool" -m "$machine" -k -d "$def" -l "$importdir/libntoskrnl.a"

# The import library path comes from `.cargo/config.toml`, per target; putting it on `RUSTFLAGS`
# here would apply it to every crate including `core`, which is not a link and does not want it.
# `cargo rustc`, not `cargo build`: the optimisation level is a rustc flag and belongs after `--`.
# It applies to this crate only, which is what is wanted -- the workspace's dependencies keep the
# profile's own level.
cargo +nightly rustc -j "${JOBS:-2}" --release -p f2fs-nt --target "$target" \
    -Z build-std=core,alloc -Z build-std-features=compiler-builtins-mem \
    -- -C "opt-level=$opt"

built="target/$target/release/f2fs_nt.dll"
out="target/$target/release/f2fs.sys"
install -D -m 0644 "$built" "$out"
echo "built $(stat -c%s "$out") bytes -> $out"

python3 scripts/check-driver-image.py "$out" \
    symbol:DbgPrint symbol:ExAllocatePoolWithTag symbol:ExFreePoolWithTag \
    symbol:IoCompleteRequest symbol:IoCreateDevice symbol:IoRegisterFileSystem \
    defines:DriverEntry defines:__rust_alloc_error_handler
