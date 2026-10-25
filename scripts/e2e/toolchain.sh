#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Toolchain preparation for the E2E boot harness.
#
# The harness needs three things that are not "ours" to invent:
#
#   1. a BIOS FAT boot sector (VBR) that finds and loads FREELDR.SYS,
#   2. a BIOS MBR that finds the active partition and chainloads its VBR,
#   3. a FreeLoader build (FREELDR.SYS, optionally ROSLOAD.EXE for the two-stage build).
#
# (1) and (2) are assembled here from the LiberNT sources (boot/freeldr/bootsect/fat.S and
# dosmbr.S) with the host gcc, because the ROS `native-obj2bin` helper is not available and
# is not needed: a .S assembled at address 0 and flattened with objcopy is exactly what that
# tool produces for these two files.  (3) is *extracted* from a reference image by default,
# and can be overridden with --boot-files so the same harness runs the FreeLoader build that
# carries contrib/freeldr-f2fs once that build exists.
#
# Everything lands in $E2E_CACHE (default <repo>/target/e2e), which is gitignored, and is
# rebuilt only when its inputs are newer.

set -euo pipefail

E2E_REPO_ROOT="${E2E_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}"
E2E_CACHE="${E2E_CACHE:-$E2E_REPO_ROOT/target/e2e}"
E2E_TOOLCHAIN="$E2E_CACHE/toolchain"
E2E_BOOTFILES="$E2E_CACHE/bootfiles"
DISKIMG="$E2E_REPO_ROOT/scripts/e2e/diskimg.py"

ts_log()  { printf '[e2e] %s\n' "$*"; }
ts_die()  { printf '[e2e] error: %s\n' "$*" >&2; return 1; }

# ---------------------------------------------------------------------------
# 1+2: boot sectors from the LiberNT source tree
# ---------------------------------------------------------------------------

ts_find_libernt_src() {
    # An explicitly supplied source path is a constraint, not a preference: silently falling
    # back to another tree would mean the harness quietly tested something else.
    if [[ -n "${LIBERNT_SRC:-}" ]]; then
        if [[ -f "$LIBERNT_SRC/boot/freeldr/bootsect/fat.S" && -d "$LIBERNT_SRC/sdk/include/asm" ]]; then
            printf '%s\n' "$LIBERNT_SRC"
            return 0
        fi
        ts_die "LIBERNT_SRC=$LIBERNT_SRC has no boot/freeldr/bootsect/fat.S or no sdk/include/asm"
        return 1
    fi
    local candidates=()
    candidates+=("/var/tmp/libernt-src")
    local c
    for c in "${candidates[@]}"; do
        if [[ -f "$c/boot/freeldr/bootsect/fat.S" && -d "$c/sdk/include/asm" ]]; then
            printf '%s\n' "$c"
            return 0
        fi
    done
    ts_die "no LiberNT source tree with boot/ and sdk/include/asm (tried: ${candidates[*]}); set LIBERNT_SRC"
}

ts_asm_bootsec() {
    # $1 = .S file, $2 = output .bin, $3 = source root, $4 = load (base) address
    #
    # The base address is NOT cosmetic: these sources mix position-independent code with
    # absolute 16-bit references (`ljmp16 1FE0, cont`, `mov si, offset msg`), which the ROS
    # build resolves by linking at the boot address.  Linking at 0 silently produces
    # `jmp 1FE0:0022` instead of `jmp 1FE0:7C22` and the machine hangs with no message.
    local src=$1 out=$2 root=$3 base=${4:-7c00} obj
    obj="${out%.bin}.o"
    gcc -m32 -x assembler-with-cpp -D__ASM__ \
        -I"$root/sdk/include/asm" -I"$root/sdk/include" -I"$root/boot/freeldr" \
        -c "$src" -o "$obj"
    ld -m elf_i386 -Ttext "0x$base" --entry="0x$base" -o "${out%.bin}.elf" "$obj"
    objcopy -O binary "${out%.bin}.elf" "$out"
    local size
    size=$(stat -c %s "$out")
    # A classic boot sector is 512 bytes; FreeLoader's fat32.S is 1024 (boot sector plus the
    # helper it loads at 0000:7E00).  Both are whole sectors ending in 0xAA55.
    if (( size != 512 && size != 1024 )); then
        ts_die "$out is $size bytes, expected 512 or 1024"
    fi
    python3 - "$out" <<'PY'
import sys
d = open(sys.argv[1], 'rb').read()
if d[510:512] != b'\x55\xaa':
    sys.exit("no 0xAA55 signature in %s" % sys.argv[1])
PY
}

ts_build_boot_assets() {
    local root=$1 out=${2:-$E2E_TOOLCHAIN}
    mkdir -p "$out"
    if [[ -f "$out/fat.bin" && -f "$out/fat32.bin" && -f "$out/dosmbr.bin" &&
          "$out/fat.bin" -nt "$root/boot/freeldr/bootsect/fat.S" &&
          "$out/fat32.bin" -nt "$root/boot/freeldr/bootsect/fat32.S" &&
          "$out/dosmbr.bin" -nt "$root/boot/freeldr/bootsect/dosmbr.S" ]]; then
        ts_log "boot sectors: cached ($out/fat.bin, $out/fat32.bin, $out/dosmbr.bin)"
        return 0
    fi
    ts_log "boot sectors: assembling fat.S, fat32.S and dosmbr.S from $root"
    ts_asm_bootsec "$root/boot/freeldr/bootsect/fat.S" "$out/fat.bin" "$root" 7c00
    ts_asm_bootsec "$root/boot/freeldr/bootsect/fat32.S" "$out/fat32.bin" "$root" 7c00
    ts_asm_bootsec "$root/boot/freeldr/bootsect/dosmbr.S" "$out/dosmbr.bin" "$root" 7c00
    # The FAT VBR finds the file by this literal, so its absence means we assembled the
    # wrong source (e.g. fat32.S) -- fail here rather than at "Error opening freeldr.ini".
    grep -aq 'FREELDR SYS' "$out/fat.bin" ||
        ts_die "$out/fat.bin does not contain the 'FREELDR SYS' search name"
    grep -aq 'FREELDR SYS' "$out/fat32.bin" ||
        ts_die "$out/fat32.bin does not contain the 'FREELDR SYS' search name"
    # dosmbr relocates itself to 1FE0:7C00 and far-jumps there; the encoded target must be
    # 7C22, not 0022.  This exact byte pair is what a wrong link base silently breaks.
    local jmpbytes
    jmpbytes=$(xxd -s 29 -l 4 -p "$out/dosmbr.bin")
    [[ "${jmpbytes:0:6}" == "ea227c" ]] ||
        ts_die "$out/dosmbr.bin: far jump is $jmpbytes, expected ea227c... (linked at the wrong base?)"
    { printf 'fat.bin sha256    %s\n' "$(sha256sum "$out/fat.bin" | cut -d' ' -f1)"
      printf 'fat32.bin sha256  %s\n' "$(sha256sum "$out/fat32.bin" | cut -d' ' -f1)"
      printf 'dosmbr.bin sha256 %s\n' "$(sha256sum "$out/dosmbr.bin" | cut -d' ' -f1)"
    } > "$out/BOOTSECT.sha256"
    ts_log "boot sectors: wrote $out/fat.bin, $out/fat32.bin, $out/dosmbr.bin"
}

# ---------------------------------------------------------------------------
# 3: FreeLoader files
# ---------------------------------------------------------------------------

ts_extract_boot_files() {
    # Find the first FAT partition of $1 that carries FREELDR.SYS and copy the loader files
    # out of it.  Works on a whole-disk image (MBR with a FAT partition) because that is the
    # shape of the reference image; a bare FAT volume also works via TS_IMAGE_OFFSET.
    local image=$1 out=$2
    mkdir -p "$out"
    local -a offsets=()
    if [[ -n "${TS_IMAGE_OFFSET:-}" ]]; then
        offsets=("$TS_IMAGE_OFFSET")
    else
        local line ptype start
        while read -r line; do
            # p1 active type=0xef start_lba=2048 ...
            ptype=$(sed -n 's/.*type=0x\([0-9a-f]*\).*/\1/p' <<<"$line")
            start=$(sed -n 's/.*start_lba=\([0-9]*\).*/\1/p' <<<"$line")
            case "$ptype" in
                01|04|06|0b|0c|0e|ef|11|14|16|1b|1c|1e) offsets+=("$(( start * 512 ))") ;;
            esac
        done < <(python3 "$DISKIMG" parts "$image" 2>/dev/null || true)
        # A bare FAT volume has no partition table; try offset 0 last.
        offsets+=("0")
    fi
    local off
    for off in "${offsets[@]}"; do
        if python3 "$DISKIMG" fat-stat "$image" /FREELDR.SYS --offset "$off" >/dev/null 2>&1; then
            TS_FOUND_OFFSET=$off
            local f
            for f in FREELDR.SYS ROSLOAD.EXE FREELDR.INI; do
                if python3 "$DISKIMG" fat-stat "$image" "/$f" --offset "$off" >/dev/null 2>&1; then
                    python3 "$DISKIMG" fat-get "$image" "/$f" "$out/$f" --offset "$off" >/dev/null
                    ts_log "boot files: $f <- $image @ +$off ($(stat -c %s "$out/$f") bytes)"
                fi
            done
            [[ -f "$out/FREELDR.SYS" ]] || ts_die "FREELDR.SYS missing after extraction"
            return 0
        fi
    done
    ts_die "no FAT partition of $image contains /FREELDR.SYS (tried offsets: ${offsets[*]})"
}

ts_verify_boot_files() {
    local dir=$1
    [[ -f "$dir/FREELDR.SYS" ]] || ts_die "$dir has no FREELDR.SYS"
    local size
    size=$(stat -c %s "$dir/FREELDR.SYS")
    (( size > 4096 )) || ts_die "$dir/FREELDR.SYS is $size bytes, suspiciously small"
    # The FAT VBR loads the first sector of FREELDR.SYS to 0000:F800 and jumps to F803, so
    # the helper must be there; a monolithic build has it, a truncated file does not.
    python3 - "$dir/FREELDR.SYS" <<'PY'
import sys
d = open(sys.argv[1], 'rb').read(512)
if d[510:512] != b'\x55\xaa':
    sys.exit("%s: first sector has no 0xAA55 signature; it is not a FreeLoader "
             "first-stage image" % sys.argv[1])
PY
    if [[ -f "$dir/ROSLOAD.EXE" ]]; then
        ts_log "boot files: two-stage build (ROSLOAD.EXE present)"
    else
        ts_log "boot files: monolithic build (no ROSLOAD.EXE)"
    fi
}

# ---------------------------------------------------------------------------
# Entry point: prepare everything a journey needs
# ---------------------------------------------------------------------------

ts_prepare() {
    local root image boot_files
    root=$(ts_find_libernt_src) || return 1
    image=${TS_FREELDR_IMAGE:-/var/tmp/libernt/ReactOS.img}
    ts_build_boot_assets "$root" "$E2E_TOOLCHAIN"
    if [[ -n "${TS_BOOT_FILES:-}" ]]; then
        ts_log "boot files: using $TS_BOOT_FILES (caller-supplied FreeLoader build)"
        ts_verify_boot_files "$TS_BOOT_FILES"
    else
        [[ -f "$image" ]] || ts_die "reference image $image is missing; pass --freeldr-image or --boot-files"
        ts_extract_boot_files "$image" "$E2E_BOOTFILES"
        ts_verify_boot_files "$E2E_BOOTFILES"
    fi
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
    # Allow `scripts/e2e/toolchain.sh prepare` for manual use.
    case "${1:-prepare}" in
        # The environment names are the ones f2fs-boot.sh sets; the *_FILE-style aliases are
        # for calling this script by hand.
        prepare) shift || true
                 TS_BOOT_FILES="${TS_BOOT_FILES:-${BOOT_FILES:-}}" \
                 TS_FREELDR_IMAGE="${TS_FREELDR_IMAGE:-${FREELDR_IMAGE:-/var/tmp/libernt/ReactOS.img}}" \
                 TS_IMAGE_OFFSET="${TS_IMAGE_OFFSET:-${IMAGE_OFFSET:-}}" ts_prepare ;;
        *) ts_die "unknown command ${1}; try: prepare" ;;
    esac
fi
