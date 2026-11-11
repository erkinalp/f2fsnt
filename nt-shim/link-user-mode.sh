#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
#
# The user-mode linker: mingw's gcc, less the *driver's* link flags.
#
# ## Why this file has to exist
#
# Cargo discovers configuration from the current directory **and every ancestor**, so a
# build started in `nt-shim/` also reads `../.cargo/config.toml` -- the main workspace's
# file -- and inherits its `[target.i686-pc-windows-gnu] rustflags`, which belong to
# `f2fs-nt`, the kernel driver: `-nostdlib`, `-Wl,--entry,DriverEntry@8`,
# `-Wl,--subsystem,native`, `-Wl,--disable-dynamicbase`, `-lntoskrnl`,
# `-L.cargo/importlibs-i686`, `-Wl,--as-needed`.
#
# This workspace cannot switch them off from its own `.cargo/config.toml`: Cargo
# *joins* the `rustflags` of every matching `target.<triple>` entry rather than letting
# the nearer file replace the further one (measured -- a `rustflags` list added here
# appeared on the rustc command line *next to* the driver's, it did not displace them),
# and target rustflags outrank `build.rustflags` and are mutually exclusive with the
# `RUSTFLAGS` environment variable rather than added to it.  So the flags reach the
# linker, and the only remaining place to take them out is the linker invocation
# itself -- this script.
#
# `-nostdlib` is the one that actually breaks a DLL.  GCC's startfile list for a
# `-shared` link begins with `dllcrt2.o`, and `dllcrt2.o` is the only object in the
# toolchain that defines `_atexit` (measured with `nm` over every `*.o` and `*.a` under
# /usr/i686-w64-mingw32/lib: the CRT import library `libmsvcrt.a` does **not** define it,
# it only has `__crt_atexit`, `__imp___crt_atexit` and an undefined `_atexit` reference
# of its own).  `-nostdlib` implies `-nostartfiles`, so `dllcrt2.o` never reaches the
# link, and `libstd`'s thread-local destructor guard -- which calls `_atexit` -- fails
# to resolve.  The diagnostic reads `undefined reference to 'atexit'` because ld's PE
# target prints i386 symbols without their leading underscore, which is what sent the
# first investigation after `-l` order and `--as-needed`: neither is involved.  Rustc
# already passes `-nodefaultlibs` itself and names every CRT library explicitly, so the
# libraries were all present and correctly ordered; only the startfile was missing.
#
# This is a workaround for a config-scope defect in the parent workspace, not a
# property of this crate.  The real fix is to stop applying kernel link flags
# tree-wide -- emitting them from `crates/f2fs-nt/build.rs` as `cargo::rustc-link-arg`
# would scope them to the package that needs them -- but that file is outside this
# crate's scope.  If `../.cargo/config.toml` ever grows a link flag for this target,
# add it to the filter below or the DLL will inherit it.
#
# Usage: cargo does this for you via `.cargo/config.toml`; nothing calls it by hand.
set -euo pipefail

# **The compiler follows the target, not the wrapper's name.**  rustc does not put a word-size flag on
# the Windows GNU link lines this workspace builds (measured: an `i686-pc-windows-gnu` line carries the
# target triple in the rlib paths but no `-m32`), so the triple is what is matched first and the
# word-size flags are only a fallback.  Absence of a flag is **not** an ARM64 signal; defaulting to
# i686 is the correct default for this workspace.
gcc=i686-w64-mingw32-gcc
for _arg in "$@"; do
    case "$_arg" in
        *aarch64*)
            # ARM64: take the compiler from PATH.  `LLVM_MINGW` (a llvm-mingw tarball) is prepended
            # when it is set, so a build can name its toolchain without any path being committed.
            if [[ -n ${LLVM_MINGW:-} ]]; then PATH="$LLVM_MINGW/bin:$PATH"; fi
            gcc=aarch64-w64-mingw32-clang
            ;;
        -m64|*-m64*|*x86_64-pc-windows-gnu*) gcc=x86_64-w64-mingw32-gcc ;;
        -m32|*i686-pc-windows-gnu*) gcc=i686-w64-mingw32-gcc ;;
    esac
done
case "$gcc" in
    aarch64-w64-mingw32-clang)
        command -v "$gcc" >/dev/null || {
            echo "usit-link: ARM64 needs llvm-mingw's $gcc on PATH (or LLVM_MINGW set to the tarball)" >&2
            exit 1
        }
        ;;
esac

# Every linker-visible flag the parent workspace's i686 rustflags list contributes.
# Matched as a case pattern, so `--entry,DriverEntry@8` and a bare `--entry,DriverEntry`
# are both caught.
is_driver_flag() {
    case "$1" in
        -nostdlib | \
        -Wl,--entry,DriverEntry | \
        -Wl,--entry,DriverEntry@*) return 0 ;;
        -Wl,--subsystem,native | \
        -Wl,--disable-dynamicbase | \
        -Wl,--as-needed | \
        -L.cargo/importlibs-i686 | \
        -L.cargo/importlibs-x86_64 | \
        -L.cargo/importlibs-aarch64 | \
        -lntoskrnl) return 0 ;;
        *) return 1 ;;
    esac
}

kept=()
dropped=()
for arg in "$@"; do
    if is_driver_flag "$arg"; then
        dropped+=("$arg")
    else
        kept+=("$arg")
    fi
done

if ((${#dropped[@]})); then
    printf 'usit-link: dropped the driver link flags inherited from ../.cargo/config.toml:%s\n' \
        " ${dropped[*]}" >&2
fi
if [[ ${USIT_LINK_VERBOSE:-0} == 1 ]]; then
    printf 'usit-link: exec %s with %d args\n' "$gcc" "${#kept[@]}" >&2
fi

# The DLL defines WaitOnAddress / WakeByAddressSingle / WakeByAddressAll itself (src/synch.rs), because
# the ReactOS 0.4.16 image does not provide them and importing them makes the DLL unloadable there.
# Rust's prebuilt std carries import thunks for the same three symbols, so the definitions collide; this
# lets ours (first on the link line) win and drops the thunks, which is what removes the import.
# The shims: import libraries generated from the shim DLLs' export lists, named so that the PE records
# `k32f2fs.dll` / `ws2f2fs.dll` / `f2fsshim.dll` instead of the names the image lacks.  Listing them before the
# rest resolves the symbols against these first, which is what makes the rename part of the build instead of a
# post-link byte patch (that patch is what emptied two import descriptors once Rust emitted both `KERNEL32.dll`
# and `kernel32.dll`).  SHIM_IMPORT_LIBS
shim_libs=()
if [[ -d ${F2FS_SHIM_IMPORT_DIR:-} ]]; then
    shim_libs=(-L"$F2FS_SHIM_IMPORT_DIR"
               -lk32f2fs -lws2f2fs -lf2fsshim
               -lapi-ms-win-core-synch-l1-2-0)
fi

# The group goes *after* the objects: a library must follow the references it satisfies, and grouping lets the
# shim libraries be rescanned so every reference resolves there instead of falling through to the system
# imports (which is what named `kernel32.dll` in the PE and made the image reject the DLL).
# One group over everything: within a group the linker rescans left to right, so a symbol is satisfied by the
# first library that defines it -- ours -- no matter whether the reference came from an object after them or
# from rustc's own `-l` list.  A group that holds only the shims is not enough: the system import libraries on
# rustc's line are searched first for the symbols they also define.
exec "$gcc" -Wl,--start-group "${shim_libs[@]}" "${kept[@]}" -Wl,--end-group \
    -Wl,--allow-multiple-definition
