#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# install-run.sh -- the whole installer, then the whole boot, in one run.
#
# What it proves when it passes
# -----------------------------
# `f2fsnt install` on a blank disk does everything an installation does -- partition table,
# format, boot files into the EFI system partition, payload into the f2fs volume -- and the
# volume it produced **boots**: a debug FreeLoader reads the payload off that exact volume and
# transfers control to it, and the payload announces itself on COM1 and checksums itself.
#
# Why the boot is assembled rather than booted from the installed disk directly: the installer
# writes a **GPT** disk (an ESP plus a Linux-filesystem partition), and the FreeLoader build on
# this host boots through a **BIOS** MBR/VBR.  The harness's diskimg.py supplies that wrapper;
# the f2fs partition in it is byte-for-byte the one our installer wrote, extracted from the
# installed disk.  What is *not* claimed: that the GPT layout alone is BIOS-bootable.  It is not,
# and the VBR merge is a documented, separate step (crates/f2fs-install/src/boot.rs).
#
# Usage: scripts/e2e/install-run.sh [--boot-files DIR] [--keep]
#   --boot-files  a FreeLoader build with the f2fs driver (FREELDR.SYS + ROSLOAD.EXE)
#   --keep        keep the work directory and print its path
#
# Exit codes: 0 pass, 1 fail, 2 usage, 77 prerequisites missing (reason printed).

set -u -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
E2E=$ROOT/scripts/e2e
CACHE=${E2E_CACHE_DIR:-$ROOT/target/e2e}
TOOL=${F2FSNT:-$ROOT/target/debug/f2fsnt}
BOOT_FILES=${BOOT_FILES_ARG:-/var/tmp/libernt-src/output-GCC-i386-debug/boot/freeldr/freeldr}
KEEP=0
TIMEOUT=${INSTALL_RUN_TIMEOUT:-120}
# 512 MiB, as the e2e harness uses: the loader relocates itself and the second stage above the payload,
# and at 256 MiB the payload's own self-checksum failed -- measured, then fixed by matching the harness.
MEM_MIB=${INSTALL_RUN_MEM_MIB:-512}

while (( $# )); do
    case $1 in
        --boot-files) BOOT_FILES=$2; shift 2 ;;
        --keep) KEEP=1; shift ;;
        -h|--help) sed -n '2,30p' "${BASH_SOURCE[0]}"; exit 0 ;;
        *) printf 'usage: %s [--boot-files DIR] [--keep]\n' "$0" >&2; exit 2 ;;
    esac
done

say() { printf '[install-run] %s\n' "$*" >&2; }
die() { printf '[install-run] FAIL: %s\n' "$*" >&2; exit 1; }

[[ -x $TOOL ]] || die "$TOOL is not built (cargo build -p f2fs-cli)"
[[ -d $BOOT_FILES ]] || { say "no boot files at $BOOT_FILES"; exit 77; }
# Case-insensitive, because the loader build names its products freeldr.sys and rosload.exe.
find_file() {
    # **Exact basename, case-insensitively** -- not by extension: the loader build directory holds
    # freeldr_pe.exe beside rosload.exe, and the first version of this copied the former as the second
    # stage, so stage 2 never ran and the serial log simply stopped after "Loading second stage loader".
    local want=${1,,} d entry
    for d in "$BOOT_FILES" "$BOOT_FILES"/*; do
        [[ -d $d ]] || continue
        for entry in "$d"/*; do
            [[ -f $entry ]] || continue
            if [[ ${entry##*/} == "$want" ]]; then
                printf '%s\n' "$entry"; return 0
            fi
        done
    done
    return 1
}
FREELDR_SYS=$(find_file FREELDR.SYS) || { say "$BOOT_FILES has no FREELDR.SYS"; exit 77; }
ROSLOAD_EXE=$(find_file ROSLOAD.EXE) || { say "$BOOT_FILES has no ROSLOAD.EXE"; exit 77; }
# The f2fs driver lives in freeldr.sys; a build without it cannot boot this disk.
grep -qa 'F2FS:' "$FREELDR_SYS" ||
    { say "$FREELDR_SYS carries no f2fs driver"; exit 77; }
command -v qemu-system-x86_64 >/dev/null || die "qemu-system-x86_64 not found"
# **KVM is required, and that is a measurement rather than an assumption.**  Under TCG the same disk boots
# the payload and the payload's self-checksum fails (`sum=0x54ae5d8e want=0x49e68000`); with -enable-kvm it
# passes.  The bytes read from the volume are identical in both cases (the boot reader's host build compares
# them byte-for-byte against `f2fsnt cat`), so the difference is the loader's relocation racing under emulation.
[[ -r /dev/kvm ]] || { say "/dev/kvm is not available: under TCG the payload's self-checksum fails, so this run would report a loader race as an install defect"; exit 77; }
for f in fat.bin dosmbr.bin; do
    [[ -f $CACHE/toolchain/$f ]] || die "boot sector $f missing; run: scripts/e2e/f2fs-boot.sh prepare"
done

WORK=$(mktemp -d /var/tmp/install-run.XXXXXX)
say "work: $WORK"

# ---------------------------------------------------------------- 1. the payload
KERNEL_BYTES=${INSTALL_RUN_PAYLOAD_BYTES:-786432}
say "payload: $KERNEL_BYTES-byte probe"
python3 "$E2E/payloads/linux-probe.py" --out "$WORK/probe.bin" \
    --kernel-bytes "$KERNEL_BYTES" >"$WORK/probe.log" 2>&1 ||
    die "could not build the probe payload (see $WORK/probe.log)"

mkdir -p "$WORK/volume" "$WORK/bootfiles"
cp "$WORK/probe.bin" "$WORK/volume/PAYLOAD.BIN"
cp "$FREELDR_SYS" "$WORK/bootfiles/freeldr.sys" # the installer reads source names case-sensitively
cp "$ROSLOAD_EXE" "$WORK/bootfiles/rosload.exe"

# The config the loader reads off the EFI system partition: it names the *file on the f2fs
# volume*, which is the only boot type that reads a whole file rather than 512 bytes.
cat >"$WORK/bootfiles/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=install-run test
MinimalUI=Yes

[Operating Systems]
E2E="payload installed by f2fsnt"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI
cp "$WORK/bootfiles/freeldr.ini" "$WORK/freeldr.ini"

# ---------------------------------------------------------------- 2. the installation
DISK=$WORK/installed.img
say "installation: truncating a 112 MiB disk and running f2fsnt install"
truncate -s 112M "$DISK" || die "truncate failed"
export PATH="/var/tmp/mtools/usr/bin:$PATH"
if ! "$TOOL" install "$DISK" --payload="$WORK/volume" --boot-files="$WORK/bootfiles" \
        >"$WORK/install.log" 2>&1; then
    sed 's/^/[install] /' "$WORK/install.log" >&2
    die "f2fsnt install failed"
fi
sed 's/^/[install] /' "$WORK/install.log" >&2
[[ -s $DISK ]] || die "the disk is empty after install"

# ---------------------------------------------------------------- 3. what the installer put there
say "verifying the installed disk: GPT, boot files, and the payload's bytes"
python3 - "$DISK" "$WORK" <<'PY' || die "the installed disk did not verify"
import struct, sys, subprocess
disk, work = sys.argv[1], sys.argv[2]
with open(disk, "rb") as f:
    f.seek(512)
    hdr = f.read(512)
    if hdr[0:8] != b"EFI PART":
        sys.exit("no GPT header at LBA 1")
    entries_lba = struct.unpack_from("<Q", hdr, 72)[0]
    count = struct.unpack_from("<I", hdr, 80)[0]
    f.seek(entries_lba * 512)
    entries = f.read(128 * count)
    parts = []
    for i in range(count):
        e = entries[i * 128:(i + 1) * 128]
        if e[0:16] == b"\x00" * 16:
            continue
        first = struct.unpack_from("<Q", e, 32)[0]
        last = struct.unpack_from("<Q", e, 40)[0]
        parts.append((first, last - first + 1))
if len(parts) != 2:
    sys.exit(f"expected 2 partitions, found {len(parts)}")
print(f"  partitions: " + ", ".join(f"LBA {a}+{n}" for a, n in parts))
# The ESP must hold the three boot files.
esp_start, esp_blocks = parts[0]
with open(disk, "rb") as f:
    f.seek(esp_start * 512)
    esp = f.read(esp_blocks * 512)
open(f"{work}/esp.img", "wb").write(esp)
out = subprocess.run(["mdir", "-i", f"{work}/esp.img", "-b", "::"],
                     capture_output=True, text=True)
listing = (out.stdout + out.stderr).upper()
for name in ("FREELDR.SYS", "ROSLOAD.EXE", "FREELDR.INI"):
    if name not in listing:
        sys.exit(f"the ESP holds no {name}:\n{listing}")
print("  ESP: FREELDR.SYS, ROSLOAD.EXE, FREELDR.INI present")
# The f2fs partition is the second one; its bytes must contain the payload's.
fs_start, fs_blocks = parts[1]
with open(disk, "rb") as f:
    f.seek(fs_start * 512)
    vol = f.read(fs_blocks * 512)
open(f"{work}/volume.img", "wb").write(vol)
print(f"  f2fs volume: {len(vol)} bytes at LBA {fs_start}")
PY

$TOOL info "$WORK/volume.img" >"$WORK/volume-info.txt" 2>&1 ||
    die "the installed f2fs volume does not mount (see $WORK/volume-info.txt)"
say "installed volume: $($TOOL check "$WORK/volume.img" 2>&1 | head -1)"
$TOOL cat "$WORK/volume.img" /PAYLOAD.BIN >"$WORK/readback.bin" 2>"$WORK/cat.log" ||
    die "the payload cannot be read back out of the installed volume"
if ! cmp -s "$WORK/probe.bin" "$WORK/readback.bin"; then
    die "the payload read back from the installed volume differs from the source"
fi
say "payload read back from the installed volume: byte-identical"

# ---------------------------------------------------------------- 4. the run
say "assembling the BIOS wrapper around that exact f2fs partition"
python3 "$E2E/diskimg.py" fat-mk \
    --out "$WORK/boot.fat" --size-mib 16 --fat 16 --hidden 2048 --label E2EBOOT \
    --vbr "$CACHE/toolchain/fat.bin" \
    --add "$WORK/bootfiles/freeldr.sys:/FREELDR.SYS" \
    --add "$WORK/bootfiles/rosload.exe:/ROSLOAD.EXE" \
    --add "$WORK/freeldr.ini:/FREELDR.INI" >"$WORK/fat.log" 2>&1 ||
    { cat "$WORK/fat.log" >&2; die "could not build the boot FAT partition"; }

VOL_SECTORS=$(( $(stat -c %s "$WORK/volume.img") / 512 ))
TOTAL_SECTORS=$(( 2048 + 32768 + VOL_SECTORS + 2048 ))
TOTAL_MIB=$(( (TOTAL_SECTORS + 2047) / 2048 ))
python3 "$E2E/diskimg.py" mbr-mk \
    --out "$WORK/disk.img" --size-mib "$TOTAL_MIB" \
    --mbr-code "$CACHE/toolchain/dosmbr.bin" \
    --part "2048,32768,0x06,active" \
    --part "$(( 2048 + 32768 )),${VOL_SECTORS},0x83" >"$WORK/mbr.log" 2>&1 ||
    { cat "$WORK/mbr.log" >&2; die "could not write the MBR"; }
python3 "$E2E/diskimg.py" part-put --disk "$WORK/disk.img" --part 1 --image "$WORK/boot.fat" \
    >/dev/null || die "could not write partition 1"
python3 "$E2E/diskimg.py" part-put --disk "$WORK/disk.img" --part 2 --image "$WORK/volume.img" \
    >/dev/null || die "could not write partition 2"

say "booting it (${MEM_MIB} MiB, ${TIMEOUT}s timeout)"
SERIAL=$WORK/serial.log
timeout "$TIMEOUT" qemu-system-x86_64 -M pc -m "$MEM_MIB" -smp 1 -enable-kvm \
    -drive "file=$WORK/disk.img,format=raw,if=ide,index=0,media=disk" -boot c -display none \
    -serial "file:$SERIAL" -no-reboot -rtc base=utc >"$WORK/qemu.log" 2>&1
rc=$?
# A timeout is expected: the payload does not exit QEMU, so the assertions are what matter.
if (( rc != 0 && rc != 124 )); then
    tail -20 "$WORK/qemu.log" >&2
    die "qemu exited $rc (see $WORK/qemu.log)"
fi

PASS=0
for marker in 'E2E:F2FS:PAYLOAD:ALIVE' 'E2E:F2FS:PAYLOAD:CHECKSUM:OK'; do
    if grep -qa "$marker" "$SERIAL"; then
        say "marker: $marker"
        PASS=$((PASS + 1))
    else
        say "MISSING marker: $marker"
    fi
done
if grep -qa 'E2E:F2FS:PAYLOAD:CHECKSUM:FAIL' "$SERIAL"; then
    say "the payload reported a checksum failure"
    PASS=0
fi
if grep -qa "F2FS: '\\\\PAYLOAD\\.BIN' ino" "$SERIAL"; then
    say "reader: the loader resolved \\PAYLOAD.BIN on the installed volume"
fi

if (( KEEP )); then say "kept: $WORK"; else rm -rf "$WORK"; fi
(( PASS == 2 )) || die "the installed disk did not boot to the payload"
say "PASS: install -> volume -> boot -> payload, all from the installer's own output"
exit 0
