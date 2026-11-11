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
# **ARM64 is an LLVM target in rustup** (`aarch64-pc-windows-gnullvm`); the others are GNU ones.  The
# spelling lives here rather than at every call site.
if [ "$arch" = aarch64 ]; then
    target="aarch64-pc-windows-gnullvm"
    # The LLVM toolchain is a tarball, not a distro package: its `nm`, `llvm-dlltool` and the
    # `aarch64-w64-mingw32-clang` driver live beside each other, so the whole directory goes on PATH and
    # the image checks that shell out to `nm` find it.
    LLVM_MINGW=${LLVM_MINGW:-/media/BNG/relbuild/toolchain/llvm-mingw-20261020-ucrt-ubuntu-22.04-x86_64}
    export PATH="$LLVM_MINGW/bin:$PATH"
else
    target="$arch-pc-windows-gnu"
fi

# The ntoskrnl import library is generated per architecture: an import library names its thunks for
# one machine, and a 32-bit image cannot be linked against the 64-bit one.
importdir=".cargo/importlibs-$arch"
mkdir -p "$importdir"
# The names differ per architecture: x86-64 exports are undecorated, i386 stdcall ones carry `@N`.
if [ "$arch" = i686 ]; then
    def=crates/f2fs-nt/ntoskrnl-i386.def; machine=i386
elif [ "$arch" = aarch64 ]; then
    # ARM64 exports are undecorated like x86-64's, so the same list applies; only the machine differs.
    def=crates/f2fs-nt/ntoskrnl-x64.def; machine=arm64
else
    def=crates/f2fs-nt/ntoskrnl-x64.def; machine=i386:x86-64
fi
python3 scripts/make-ntoskrnl-def.py "$([ "$arch" = i686 ] && echo i386 || echo x86_64)" "$def"
# `-k` (--kill-at) is load-bearing: it strips the stdcall `@N` from the name the import table
    # carries, while the symbol the linker resolves stays decorated.  Without it the image imports
    # `ExAllocatePoolWithTag@12`, which nothing exports -- ntoskrnl exports the undecorated name --
    # and the loader refuses the driver with `MiResolveImageReferences failed`, which on ReactOS reads
    # "Missing driver 'ntoskrnl.exe', missing API 'ExAllocatePoolWithTag@12'".
    # ARM64 has no `aarch64-w64-mingw32-dlltool` in the LLVM distribution: `llvm-dlltool` is the tool.
    if [ "$arch" = aarch64 ]; then
        dlltool="/media/BNG/relbuild/toolchain/llvm-mingw-20261020-ucrt-ubuntu-22.04-x86_64/bin/llvm-dlltool"
    else
        dlltool="$arch-w64-mingw32-dlltool"
    fi
    "$dlltool" -m "$machine" -k -d "$def" -l "$importdir/libntoskrnl.a"

# The import library path comes from `.cargo/config.toml`, per target; putting it on `RUSTFLAGS`
# here would apply it to every crate including `core`, which is not a link and does not want it.
# `cargo rustc`, not `cargo build`: the optimisation level is a rustc flag and belongs after `--`.
# It applies to this crate only, which is what is wanted -- the workspace's dependencies keep the
# profile's own level.
# **Known defect, not fixed here: the image contains SSE.**  `i686-pc-windows-gnu` enables SSE2 by default
# and the image came out with 6,977 SSE instructions, 538 of them inside `superblock::read_raw_into` and
# `sit::load` -- code that runs on every request.  A kernel that sets CR0.TS traps each one to KiTrap07
# (measured: four of eighteen EIP samples, and ~450 ms of CPU per 4 KiB page read with the disk idle).
# `-C target-feature=-sse2` is refused ("target feature sse2 must be enabled to ensure that the ABI of the
# current target can be implemented correctly"), and this toolchain has no i586 Windows target, so the fix
# is a custom target spec with a soft float ABI -- deliberately not attempted in the middle of a crash
# investigation.  See dist/medium/RELEASE-CHECKLIST-nt10.txt.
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
