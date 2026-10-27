#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# f2fs-boot.sh -- the end-to-end boot harness.
#
# What it proves when it passes
# -----------------------------
# A real (unmodified, reference-built) FreeLoader, booted by the BIOS from a FAT partition
# on a partitioned disk, reads a file from a *different* partition and transfers control to
# it, and the fact that control arrived is announced by the payload itself on COM1.  In
# Phase 2 the second partition is f2fs, and the same chain proves the F2FS reader in
# contrib/freeldr-f2fs/.
#
# The harness owns everything that must not drift between journeys:
#   * the disk shape (MBR + two partitions, fixed geometry),
#   * the BIOS boot sectors (assembled from LiberNT sources by toolchain.sh),
#   * the QEMU invocation and the stop condition,
#   * the marker assertions and the artifact report.
# A journey owns only what makes it a different risk:
#   * what freeldr.ini says,
#   * what the payload partition contains,
#   * its own timeout and its own expected/forbidden markers.
#
# Usage
# -----
#   scripts/e2e/f2fs-boot.sh list
#   scripts/e2e/f2fs-boot.sh prepare [--libernt-src DIR] [--freeldr-image IMG] [--boot-files DIR]
#   scripts/e2e/f2fs-boot.sh run JOURNEY [--keep] [--dry-run] [--timeout SECS] [--verbose]
#   scripts/e2e/f2fs-boot.sh all [--keep]
#
# Exit codes: 0 pass, 1 fail, 2 usage/configuration, 77 journey declared pending (never a
# silent skip: the reason is printed and recorded in the run's result.env).
#
# Determinism, stated precisely
# -----------------------------
# The stop condition is a *log content* condition, polled; there is no "sleep then hope".
# The poll interval is 50 ms and the deadline is a hard timeout that kills QEMU.  The image
# build is byte-reproducible from the same inputs (fixed timestamps, fixed volume serial,
# canonical cluster order in diskimg.py), so a red run can be re-built and compared.

set -uo pipefail

E2E_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$E2E_DIR/../.." && pwd)"
E2E_CACHE="${E2E_CACHE:-$REPO_ROOT/target/e2e}"
RUNS_DIR="$E2E_CACHE/runs"
DISKIMG="$E2E_DIR/diskimg.py"
JOURNEYS_DIR="$E2E_DIR/journeys"

# Fixed disk geometry.  512-byte sectors; partition 1 is 16 MiB and starts at LBA 2048 so it
# is aligned like a real ESP; partition 2 follows immediately and its size is per-journey.
PART1_START_SECTORS=2048
# The boot partition is FAT16 with FreeLoader's fat.S as the VBR.  This is not a free
# choice: FreeLoader's own fat.c classifies a volume by CLUSTER COUNT (<4085 FAT12, <65525
# FAT16, else FAT32), not by the BPB's FAT32 fields.  A 32 MiB FAT32 volume has ~16300
# clusters, so FreeLoader reads it with FAT16 field offsets and cannot follow a file past its
# first cluster -- which is exactly why the reference LiberNT ESP (4095 clusters, FAT32 BPB)
# boots FreeLoader but then fails to load rosload.exe.  16 MiB at one sector per cluster is
# ~32 000 clusters: FAT16 to both the VBR and to fat.c, so there is no class mismatch.
PART1_SECTORS=32768
PART2_START_SECTORS=$(( PART1_START_SECTORS + PART1_SECTORS ))
DEFAULT_PART2_SECTORS=32768
DEFAULT_TIMEOUT=90
DEFAULT_MEM_MIB=512

# Always-fatal loader messages.  These exist so a broken boot fails in a second with a
# readable reason instead of burning the whole timeout.  A journey that *expects* loader
# output (the negative journeys) clears them with JOURNEY_IGNORE_GLOBAL_FORBID=1.
GLOBAL_FORBID=(
    'Unable to open'
    'Invalid boot sector magic'
    'Unable to load boot sector file'
    'Unable to load partition'
    'Failed to load second stage loader'
    'Error opening freeldr.ini'
    'Error opening boot.ini'
    'Unknown boot entry type'
)

log()  { printf '[e2e] %s\n' "$*"; }
vlog() { [[ "${VERBOSE:-0}" == "1" ]] && printf '[e2e]   %s\n' "$*"; return 0; }
die()  { printf '[e2e] error: %s\n' "$*" >&2; exit 2; }

# ---------------------------------------------------------------------------
# Shared fixture helper
# ---------------------------------------------------------------------------

# Build the 512-byte real-mode probe payload and print its path.  Journeys share this instead
# of each building it, because the second copy of "where the .bin lives" is exactly how journey
# 02 drifted onto a stale path and broke the suite while still passing on its own.
e2e_probe_payload() {
    local src="$E2E_DIR/payloads/probe-sector.S"
    local out="$E2E_CACHE/payloads/probe-sector.bin"
    mkdir -p "$E2E_CACHE/payloads"
    if [[ ! -f "$out" || "$src" -nt "$out" ]]; then
        command -v nasm >/dev/null || { printf '[e2e] error: nasm is required for the probe payload\n' >&2; return 1; }
        nasm -f bin -o "$out" "$src" || { printf '[e2e] error: nasm failed on %s\n' "$src" >&2; return 1; }
    fi
    local size
    size=$(stat -c %s "$out")
    [[ "$size" == "512" ]] || { printf '[e2e] error: %s is %s bytes, expected 512\n' "$out" "$size" >&2; return 1; }
    printf '%s\n' "$out"
}

# ---------------------------------------------------------------------------
# Shared fixture helpers
# ---------------------------------------------------------------------------

# Locate a file in a directory case-insensitively and print its path.
# The LiberNT build trees produce freeldr.sys / rosload.exe in lower case while the FAT names
# this harness installs are upper case; a caller should not have to rename anything.
e2e_find_file() {
    local dir=$1 lc_want f base
    lc_want=$(printf '%s' "$2" | tr 'A-Z' 'a-z')
    for f in "$dir"/*; do
        [[ -f "$f" ]] || continue
        base=$(basename "$f")
        if [[ "$(printf '%s' "$base" | tr 'A-Z' 'a-z')" == "$lc_want" ]]; then
            printf '%s\n' "$f"
            return 0
        fi
    done
    return 1
}

# Build the bzImage-protocol probe payload with a checksummed kernel image of $1 bytes and
# print its path.  See payloads/linux-probe.py for what it asserts and why.
e2e_linux_probe_payload() {
    local kernel_bytes=$1
    local out="$E2E_CACHE/payloads/linux-probe-$kernel_bytes.bin"
    mkdir -p "$E2E_CACHE/payloads"
    if [[ ! -f "$out" ||
          "$E2E_DIR/payloads/linux-probe.py" -nt "$out" ||
          "$E2E_DIR/payloads/linux-probe-setup.S" -nt "$out" ]]; then
        if ! python3 "$E2E_DIR/payloads/linux-probe.py" --out "$out" \
                --kernel-bytes "$kernel_bytes" >/dev/null; then
            printf '[e2e] error: could not build the linux probe payload\n' >&2
            return 1
        fi
    fi
    printf '%s\n' "$out"
}

# Build an f2fs volume image at $1 from directory $2 (size MiB $3, label $4), populated with
# sload.f2fs, and refuse to hand back something that is not an f2fs volume.
# The same volume, made the way a user gets one: by `f2fsnt install`, the installer whose writer is the NT
# driver's engine.  The harness wants a bare volume image for partition 2, so this installs into a small
# throwaway disk and cuts the f2fs partition back out -- which also means every journey using it exercises
# the installer's partition table, formatter and payload copy on the way.
# Whether a supplied FreeLoader build has the f2fs driver.
#
# This used to grep for `F2FS:`, which is a TRACE string and therefore absent from a release build -- so a
# perfectly good release loader was reported as having no driver.  The driver now prints one line at mount
# with `printf`, which maps to TuiPrintf and survives release, so either form counts.
e2e_freeldr_has_f2fs() {
    local freeldr=$1
    strings -a "$freeldr" | grep -qE 'F2FS:|f2fs: mounted'
}

# Whether a *supplied* FreeLoader build is older than the driver sources it is supposed to be testing.
#
# `e2e_freeldr_has_f2fs` above answers "does this build have the driver?", which is not the same question
# and cannot be made into it: a build from an earlier day contains `F2FS:` too, so it passes, and the
# journeys then judge code that is no longer in the tree.  Measured on 2026-10-27: journeys 10 and 12 went
# red against a 2026-10-25 loader, because the relocation fix and the feature-word check both landed on
# 10-27 — a run that looked exactly like a regression in the reader, and was not.
#
# The comparison is the loader's mtime against the **commit** that last touched contrib/freeldr-f2fs,
# because a commit time survives a fresh clone and a file mtime does not (a checkout resets every mtime to
# now, which would make every loader look stale and teach the next person to ignore this warning).
E2E_STALE_BOOTFILES=""
e2e_bootfiles_provenance_warn() {
    local freeldr=$1 root src_epoch bin_epoch
    [[ -n ${freeldr:-} && -f $freeldr ]] || return 0
    root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
    src_epoch=$(git -C "$root" log -1 --format=%ct -- contrib/freeldr-f2fs 2>/dev/null) || return 0
    [[ -n ${src_epoch:-} ]] || return 0
    bin_epoch=$(stat -c %Y "$freeldr" 2>/dev/null) || return 0
    (( bin_epoch >= src_epoch )) && return 0
    E2E_STALE_BOOTFILES="$freeldr"
    printf '[e2e] warning: %s\n' "the FreeLoader build is older than the driver sources" >&2
    printf '[e2e] warning:   loader built %s, contrib/freeldr-f2fs last changed %s\n' \
        "$(date -d "@$bin_epoch" '+%Y-%m-%d %H:%M')" \
        "$(date -d "@$src_epoch" '+%Y-%m-%d %H:%M')" >&2
    printf '[e2e] warning: %s\n' \
        "so a red journey here may be old code, not a regression.  Rebuild: see" >&2
    printf '[e2e] warning: %s\n' \
        "contrib/freeldr-f2fs/glue/README.md, section \"Build\", then pass --boot-files to that output." >&2
    return 0
}


e2e_build_f2fs_volume_via_installer() {
    local out=$1 src=$2 size_mib=$3 label=$4
    local root tool work disk
    root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
    tool=$root/target/debug/f2fsnt
    work=$(dirname "$out")
    disk=$work/install-disk.img
    : "$label"   # `f2fsnt install` sets its own labels; kept in the signature for call-site symmetry
    if [[ ! -x $tool ]]; then
        printf '[e2e] error: %s is not built (cargo build -p f2fs-cli)\n' "$tool" >&2
        return 1
    fi
    truncate -s "$(( size_mib + 48 ))M" "$disk" || return 1
    if ! "$tool" install "$disk" --payload="$src" >"$out.install.log" 2>&1; then
        cat "$out.install.log"
        printf '[e2e] error: f2fsnt install failed (see %s)\n' "$out.install.log" >&2
        return 1
    fi
    python3 - "$disk" "$out" "$size_mib" <<'EXTRACT'
import struct, sys
disk, out, want_mib = sys.argv[1], sys.argv[2], int(sys.argv[3])
with open(disk, "rb") as f:
    f.seek(512); hdr = f.read(512)
    if hdr[0:8] != b"EFI PART":
        sys.exit("no GPT header at LBA 1")
    entries_lba = struct.unpack_from("<Q", hdr, 72)[0]
    f.seek(entries_lba * 512); entries = f.read(256)
    first = struct.unpack_from("<Q", entries, 128 + 32)[0]
    last = struct.unpack_from("<Q", entries, 128 + 40)[0]
    f.seek(first * 512)
    # The harness wants a volume of the size the journey asks for; the installer's partition may be larger
    # (it decides its own boot-partition and tail sizes).  Everything beyond the superblock's block_count
    # is outside the volume, so taking the first want_mib is exact rather than lossy.
    remaining = min((last - first + 1) * 512, want_mib << 20)
    with open(out, "wb") as o:
        while remaining > 0:
            chunk = f.read(min(1 << 20, remaining))
            if not chunk:
                sys.exit("short read while extracting the volume")
            o.write(chunk)
            remaining -= len(chunk)
print("extracted the f2fs partition: %d bytes from LBA %d" % (min((last - first + 1) * 512, want_mib << 20), first))
EXTRACT
    printf 'wrote %s: %s MiB f2fs via f2fsnt install, populated from %s\n' "$out" "$size_mib" "$src"
}

e2e_build_f2fs_volume() {
    local out=$1 src=$2 size_mib=$3 label=$4
    mkdir -p "$(dirname "$out")"
    truncate -s "${size_mib}M" "$out" || return 1
    if ! mkfs.f2fs -f -l "$label" "$out" >"$out.mkfs.log" 2>&1; then
        cat "$out.mkfs.log"
        printf '[e2e] error: mkfs.f2fs failed (see %s)\n' "$out.mkfs.log" >&2
        return 1
    fi
    if ! sload.f2fs -f "$src" "$out" >>"$out.mkfs.log" 2>&1; then
        cat "$out.mkfs.log"
        printf '[e2e] error: sload.f2fs failed (see %s)\n' "$out.mkfs.log" >&2
        return 1
    fi
    python3 - "$out" <<'F2FSCHECK'
import struct, sys
path = sys.argv[1]
d = open(path, "rb").read(1028)
if struct.unpack_from("<I", d, 1024)[0] != 0xF2F52010:
    sys.exit("%s: no f2fs superblock magic at offset 1024" % path)
F2FSCHECK
    printf 'wrote %s: %s MiB f2fs, label %s, populated from %s\n' \
        "$out" "$size_mib" "$label" "$src"
}

# ---------------------------------------------------------------------------
# Journey loading
# ---------------------------------------------------------------------------

journey_file() {
    local name=$1 f
    for f in "$JOURNEYS_DIR/$name.sh" "$JOURNEYS_DIR"/*"$name"*.sh; do
        [[ -f "$f" ]] && { printf '%s\n' "$f"; return 0; }
    done
    return 1
}

journey_list_names() {
    local f
    for f in "$JOURNEYS_DIR"/*.sh; do
        [[ -e "$f" ]] || continue
        basename "$f" .sh
    done
}

load_journey() {
    local name=$1 f
    f=$(journey_file "$name") || die "no journey named '$name' (try: $0 list)"
    JOURNEY_FILE=$f
    JOURNEY_NAME=$(basename "$f" .sh)
    JOURNEY_TITLE=""
    JOURNEY_RISK="MEDIUM"
    JOURNEY_PHASE="2"
    JOURNEY_TIMEOUT=$DEFAULT_TIMEOUT
    JOURNEY_PART2_SECTORS=$DEFAULT_PART2_SECTORS
    JOURNEY_PAYLOAD_PART="fat"
    JOURNEY_MEM_MIB=$DEFAULT_MEM_MIB
    JOURNEY_EXPECT=()
    JOURNEY_EXPECT_SOFT=()
    JOURNEY_EXPECT_SCREEN=()
    JOURNEY_FORBID_SCREEN=()
    JOURNEY_EXPECT_FAILURE=""
    JOURNEY_EXPECT_HARNESS_FAILURE=0
    JOURNEY_MUST_NOT_APPEAR=()
    JOURNEY_FORBID=()
    JOURNEY_DONE=""
    JOURNEY_PENDING_REASON=""
    JOURNEY_IGNORE_GLOBAL_FORBID=0
    # shellcheck disable=SC1090
    source "$f" || die "journey $f failed to load"
}

# ---------------------------------------------------------------------------
# Steps
# ---------------------------------------------------------------------------

step_build_fixture() {
    local work=$1
    mkdir -p "$work"
    if ! declare -F journey_build >/dev/null; then
        die "journey $JOURNEY_NAME defines no journey_build()"
    fi
    log "step 1/4 build fixture (${JOURNEY_NAME})"
    # Journey fixtures build Fat partitions themselves and must pass the same hidden-sector
    # value the harness will use, or FreeLoader's absolute LBA reads miss the volume.
    export E2E_PART1_START_SECTORS=$PART1_START_SECTORS
    export E2E_PART2_START_SECTORS=$PART2_START_SECTORS
    export E2E_DISKIMG=$DISKIMG
    # A journey may take an externally built payload (e.g. a bzImage from another workstream).
    export E2E_PAYLOAD_IMAGE="${PAYLOAD_IMAGE_ARG:-}"
    if ! ( journey_build "$work" ); then
        printf '\n[e2e] FAIL: journey %s could not build its fixture\n' "$JOURNEY_NAME" >&2
        return 1
    fi
    [[ -f "$work/freeldr.ini" ]] || { printf '\n[e2e] FAIL: journey wrote no freeldr.ini\n' >&2; return 1; }
    [[ -f "$work/payload.img" ]] || { printf '\n[e2e] FAIL: journey wrote no payload.img\n' >&2; return 1; }
    cp -f "$work/freeldr.ini" "$work/freeldr.ini.used"
    vlog "freeldr.ini:"; [[ "${VERBOSE:-0}" == "1" ]] && sed 's/^/[e2e]   | /' "$work/freeldr.ini"
    return 0
}

step_make_boot_partition() {
    local work=$1
    local bootfiles=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    local -a adds=()
    local freeldr rosload
    freeldr=$(e2e_find_file "$bootfiles" FREELDR.SYS) || die "no FREELDR.SYS in $bootfiles"
    adds+=(--add "$freeldr:/FREELDR.SYS")
    if rosload=$(e2e_find_file "$bootfiles" ROSLOAD.EXE); then
        adds+=(--add "$rosload:/ROSLOAD.EXE")
    fi
    adds+=(--add "$work/freeldr.ini:/FREELDR.INI")
    log "step 2/4 boot FAT16 partition ($(( PART1_SECTORS / 2048 )) MiB, VBR from fat.S)"
    python3 "$DISKIMG" fat-mk \
        --out "$work/boot.fat" \
        --size-mib $(( PART1_SECTORS / 2048 )) \
        --fat 16 \
        --hidden "$PART1_START_SECTORS" \
        --label E2EBOOT \
        --vbr "$E2E_CACHE/toolchain/fat.bin" \
        "${adds[@]}" >"$work/boot.fat.log" 2>&1
    local rc=$?
    cat "$work/boot.fat.log"
    (( rc == 0 )) || { printf '\n[e2e] FAIL: could not build the boot FAT partition (see %s)\n' "$work/boot.fat.log" >&2; return 1; }
    # Self-check: the loader files must be readable back out of the image we just made.
    python3 "$DISKIMG" fat-stat "$work/boot.fat" /FREELDR.SYS >/dev/null || {
        printf '\n[e2e] FAIL: boot.fat does not contain /FREELDR.SYS\n' >&2; return 1; }
    python3 "$DISKIMG" fat-stat "$work/boot.fat" /FREELDR.INI >/dev/null || {
        printf '\n[e2e] FAIL: boot.fat does not contain /FREELDR.INI\n' >&2; return 1; }
    return 0
}

step_assemble_disk() {
    local work=$1
    local p2sectors=$JOURNEY_PART2_SECTORS
    local p2type payload_bytes
    case "$JOURNEY_PAYLOAD_PART" in
        fat)  p2type=0x06 ;;
        f2fs) p2type=0x83 ;;
        *)    die "JOURNEY_PAYLOAD_PART must be fat or f2fs, got '$JOURNEY_PAYLOAD_PART'" ;;
    esac
    payload_bytes=$(stat -c %s "$work/payload.img")
    if (( payload_bytes > p2sectors * 512 )); then
        die "payload partition image is $payload_bytes bytes but the partition holds $(( p2sectors * 512 )); raise JOURNEY_PART2_SECTORS"
    fi
    local total_sectors=$(( PART2_START_SECTORS + p2sectors + 2048 ))
    local total_mib=$(( (total_sectors + 2047) / 2048 ))
    log "step 3/4 assemble disk (p1 FAT16 $(( PART1_SECTORS / 2048 )) MiB @${PART1_START_SECTORS}, p2 ${JOURNEY_PAYLOAD_PART} $(( p2sectors / 2048 )) MiB @${PART2_START_SECTORS}, mbr from dosmbr.S)"
    python3 "$DISKIMG" mbr-mk \
        --out "$work/disk.img" \
        --size-mib "$total_mib" \
        --mbr-code "$E2E_CACHE/toolchain/dosmbr.bin" \
        --part "${PART1_START_SECTORS},${PART1_SECTORS},0x06,active" \
        --part "${PART2_START_SECTORS},${p2sectors},${p2type}" >"$work/mbr.log" 2>&1 || {
            cat "$work/mbr.log"; printf '\n[e2e] FAIL: could not write the MBR\n' >&2; return 1; }
    python3 "$DISKIMG" part-put --disk "$work/disk.img" --part 1 --image "$work/boot.fat" >/dev/null || {
        printf '\n[e2e] FAIL: could not write partition 1\n' >&2; return 1; }
    python3 "$DISKIMG" part-put --disk "$work/disk.img" --part 2 --image "$work/payload.img" >/dev/null || {
        printf '\n[e2e] FAIL: could not write partition 2\n' >&2; return 1; }
    python3 "$DISKIMG" parts "$work/disk.img" | sed 's/^/[e2e]   /'
    return 0
}

accel_args() {
    if [[ "${E2E_ACCEL:-auto}" == "tcg" ]]; then
        printf '%s\n' "-accel" "tcg"
        return 0
    fi
    if [[ -r /dev/kvm && -w /dev/kvm ]]; then
        printf '%s\n' "-accel" "kvm"
    else
        printf '%s\n' "-accel" "tcg"
    fi
}

# Poll the serial log until every expected marker is present (pass), a forbidden marker
# appears (fail fast), QEMU exits by itself (fail), or the deadline passes (fail).
step_boot_and_assert() {
    local work=$1
    local log_file="$work/serial.log"
    local qemu_out="$work/qemu.out"
    local timeout_s=${OVERRIDE_TIMEOUT:-$JOURNEY_TIMEOUT}
    local -a accel
    mapfile -t accel < <(accel_args)
    : >"$log_file"; : >"$qemu_out"

    local -a cmd=(qemu-system-x86_64 -M pc -m "$JOURNEY_MEM_MIB" -smp 1
        "${accel[@]}"
        -drive "file=$work/disk.img,format=raw,if=ide,index=0,media=disk"
        -boot c -display none -serial "file:$log_file"
        -monitor "unix:$work/monitor.sock,server=on,wait=off" -no-reboot
        -rtc base=utc)
    log "step 4/4 boot QEMU (accel ${accel[1]}, hard timeout ${timeout_s}s, stop on marker)"
    vlog "command: ${cmd[*]}"
    printf '%s\n' "${cmd[@]}" >"$work/qemu.cmd"

    # QEMU runs under `timeout`, so the hard limit is enforced by an independent process even
    # if this loop is disturbed.  The loop's own deadline is a second, earlier bound.
    local deadline
    deadline=$(( $(date +%s) + timeout_s ))
    timeout --foreground -k 5 "$timeout_s" "${cmd[@]}" >"$qemu_out" 2>&1 &
    local runner_pid=$!

    local -a all_expect=("${JOURNEY_EXPECT[@]}")
    local expect_failure="${JOURNEY_EXPECT_FAILURE:-}"
    local done_re="${JOURNEY_DONE:-}"
    if [[ -z "$done_re" ]] && (( ${#JOURNEY_EXPECT[@]} > 0 )); then
        done_re="${JOURNEY_EXPECT[${#JOURNEY_EXPECT[@]}-1]}"
    fi
    if [[ -n "$expect_failure" ]]; then
        # A journey that expects the harness to go red is "done" when the failure it predicts
        # is reported.  Waiting for the payload marker instead would just time out.
        done_re=$expect_failure
    elif (( JOURNEY_EXPECT_HARNESS_FAILURE )); then
        # Nothing to wait for: the run is *supposed* to end without the payload marker, so
        # only the deadline (or an early forbidden/exit) can end it.  A short timeout keeps
        # this cheap; the journey asserts why it stopped, below.
        done_re=""
    fi
    local -a forbid=()
    if (( JOURNEY_IGNORE_GLOBAL_FORBID == 0 )); then
        forbid+=("${GLOBAL_FORBID[@]}")
    fi
    forbid+=("${JOURNEY_FORBID[@]}")

    # Liveness is asked of /proc, not of `kill -0`: this shell has been observed to report
    # ENOENT for a live background child, and a wrong liveness answer either hangs the run or
    # reports a phantom early exit.  /proc/<pid> is the ground truth.
    alive() { [[ -n "${1:-}" && -d "/proc/$1" ]]; }

    # Stop the guest.  SIGTERM first so QEMU flushes and exits cleanly -- the serial file is
    # our evidence -- then SIGKILL.  If the wrapper's pid is unusable, fall back to matching
    # the one string that only this run's QEMU carries: its own image path.
    stop_guest() {
        local pid=$1 work_image=$2 i
        if alive "$pid"; then
            kill -TERM "$pid" 2>/dev/null || true
            for i in $(seq 1 40); do alive "$pid" || break; sleep 0.05; done
            if alive "$pid"; then
                pkill -TERM -f -- "file=$work_image," 2>/dev/null || true
                for i in $(seq 1 40); do alive "$pid" || break; sleep 0.05; done
            fi
            if alive "$pid"; then kill -KILL "$pid" 2>/dev/null || true; fi
        fi
        pkill -KILL -f -- "file=$work_image," 2>/dev/null || true
        wait "$pid" 2>/dev/null
        STOP_RC=$?
    }

    local outcome="" hit="" pat
    while :; do
        # Completion is decided on log content, never on elapsed time.
        if [[ -n "$done_re" ]] && grep -qE -- "$done_re" "$log_file" 2>/dev/null; then
            outcome=marker; break
        fi
        for pat in "${forbid[@]}"; do
            if grep -qE -- "$pat" "$log_file" 2>/dev/null; then
                outcome=forbidden; hit=$pat; break
            fi
        done
        [[ "$outcome" == "forbidden" ]] && break
        if ! alive "$runner_pid"; then outcome=exited; break; fi
        if (( $(date +%s) >= deadline )); then outcome=timeout; break; fi
        sleep 0.05
    done

    # FreeLoader's bugcheck and ASSERT text is VGA-only, so a red run that "did nothing" is
    # often a red run that died loudly on a screen nobody photographed.  Best effort, and it
    # must happen before the guest is stopped.
    local screen_ppm="$work/screen.ppm"
    local have_screen=0
    if [[ -S "$work/monitor.sock" ]]; then
        python3 "$E2E_DIR/screendump.py" "$work/monitor.sock" "$screen_ppm" 8 >/dev/null 2>&1 && have_screen=1
        # The console *text*, which is exact rather than recognised.  A release loader's only output is the
        # screen, so this is what lets a journey assert on it the way it asserts on the serial log.
        if ! python3 "$E2E_DIR/screentext.py" "$work/monitor.sock" "$work/screen.txt" 8 >>"$work/screentext.log" 2>&1; then
            printf 'screentext: %s\n' "$(tail -1 "$work/screentext.log" 2>/dev/null)" >&2
        fi
    fi

    STOP_RC=0
    stop_guest "$runner_pid" "$work/disk.img"
    local qemu_rc=$STOP_RC

    # Everything below re-reads the finished log, so a verdict never depends on poll timing.

    # Soft expectations are evidence of *how far* the chain got; they never fail a run,
    # because a release FreeLoader build emits no TRACE output at all.
    local -a soft_missed=()
    local sp
    for sp in "${JOURNEY_EXPECT_SOFT[@]}"; do
        grep -qE -- "$sp" "$log_file" 2>/dev/null || soft_missed+=("$sp")
    done
    if (( ${#soft_missed[@]} )); then
        printf '[e2e]   note     : %d soft marker(s) absent (not fatal): ' "${#soft_missed[@]}" >&2
        printf '/%s/ ' "${soft_missed[@]}" >&2; printf '\n' >&2
    else
        (( ${#JOURNEY_EXPECT_SOFT[@]} )) && \
            printf '[e2e]   note     : all %d soft marker(s) present\n' "${#JOURNEY_EXPECT_SOFT[@]}" >&2
    fi

    local -a missing=()
    for pat in "${all_expect[@]}"; do
        grep -qE -- "$pat" "$log_file" 2>/dev/null || missing+=("$pat")
    done
    # Screen markers.  A release loader compiles every serial diagnostic out (debug.h is one #if DBG block),
    # so the console is the only channel left; `screentext.py` reads the VGA text buffer exactly, and these
    # patterns are matched against it.  Failures say which channel missed which pattern.
    local screen_file="$work/screen.txt"
    for pat in "${JOURNEY_EXPECT_SCREEN[@]}"; do
        grep -qE -- "$pat" "$screen_file" 2>/dev/null || missing+=("screen:/$pat/")
    done
    # A release build cannot print the journey's "done" regex, so the run ends by timeout even though the
    # guest reached exactly the state the journey is about -- the console says so.  When every screen marker
    # is present, a timeout is the expected outcome rather than a failure; nothing else changes.
    if [[ "$outcome" == "timeout" ]] && (( ${#JOURNEY_EXPECT_SCREEN[@]} > 0 )); then
        local screen_ok=1
        for pat in "${JOURNEY_EXPECT_SCREEN[@]}"; do
            grep -qE -- "$pat" "$screen_file" 2>/dev/null || screen_ok=0
        done
        if (( screen_ok )); then
            outcome=marker
            printf '[e2e]   note     : console shows the expected state (this build has no serial diagnostics)\n' >&2
        fi
    fi

    local verdict=fail reason=""
    local -a leaked=()
    for pat in "${JOURNEY_MUST_NOT_APPEAR[@]}"; do
        grep -qE -- "$pat" "$log_file" 2>/dev/null && leaked+=("$pat")
    done
    for pat in "${JOURNEY_FORBID_SCREEN[@]}"; do
        grep -qE -- "$pat" "$screen_file" 2>/dev/null && leaked+=("screen:/$pat/")
    done
    if (( JOURNEY_EXPECT_HARNESS_FAILURE )); then
        # This journey asserts the harness's *detection* without needing a serial signature:
        # the loader must demonstrably have reached the payload partition (so the failure is
        # about the payload, not a broken boot), the payload must not have run, and the
        # harness must have failed the run.  All three, or the meta-assertion is worthless.
        if (( ${#missing[@]} )) && [[ "$outcome" != "marker" ]]; then
            # missing[] here means "reached-stage markers absent" only if the boot never got
            # that far -- checked explicitly below instead.
            :
        fi
        local reached_ok=1
        for pat in "${all_expect[@]}"; do
            grep -qE -- "$pat" "$log_file" 2>/dev/null || reached_ok=0
        done
        if (( ${#leaked[@]} )); then
            reason="payload content ran even though the fixture forbids it: $(printf '/%s/ ' "${leaked[@]}")"
        elif (( ! reached_ok )); then
            reason="the loader never reached the payload stage, so this run does not test detection"
        elif [[ "$outcome" == "marker" ]]; then
            reason="the run completed instead of failing (outcome=$outcome)"
        else
            verdict=pass
        fi
    elif [[ -n "$expect_failure" ]]; then
        # This journey asserts the harness's *detection*: the predicted failure must appear,
        # and the payload marker(s) listed in JOURNEY_MUST_NOT_APPEAR must not.
        if ! grep -qE -- "$expect_failure" "$log_file" 2>/dev/null; then
            reason="expected failure signature /$expect_failure/ never appeared (outcome=$outcome)"
        elif (( ${#leaked[@]} )); then
            reason="failure signature appeared but content that must not run also ran: $(printf '/%s/ ' "${leaked[@]}")"
        else
            verdict=pass
        fi
    else
        case "$outcome" in
            marker)
                if (( ${#missing[@]} == 0 )); then
                    verdict=pass
                else
                    reason="completion marker appeared but ${#missing[@]} expected marker(s) are absent"
                fi ;;
            forbidden)
                reason="loader reported a fatal condition: /$hit/" ;;
            exited)
                reason="QEMU exited by itself (rc=$qemu_rc) before the completion marker; a triple fault or reboot shows up this way" ;;
            timeout)
                reason="hard timeout after ${timeout_s}s without the completion marker" ;;
        esac
    fi

    if [[ "$verdict" == "pass" ]]; then
        if [[ -n "$expect_failure" ]]; then
            printf '\n[e2e] PASS %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE"
            printf '[e2e]   the harness went red as predicted: /%s/\n' "$expect_failure"
        elif (( JOURNEY_EXPECT_HARNESS_FAILURE )); then
            printf '\n[e2e] PASS %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE"
            printf '[e2e]   the harness went red as required: reached the payload partition, %s, no payload\n' "$outcome"
        else
            printf '\n[e2e] PASS %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE"
        fi
        printf '[e2e]   serial log: %s\n' "$log_file"
        printf '[e2e]   qemu cmd : %s\n' "$work/qemu.cmd"
        return 0
    fi

    printf '\n[e2e] FAIL %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE" >&2
    printf '[e2e]   reason   : %s\n' "$reason" >&2
    printf '[e2e]   serial   : %s\n' "$log_file" >&2
    printf '[e2e]   image    : %s\n' "$work/disk.img" >&2
    printf '[e2e]   qemu cmd : %s\n' "$work/qemu.cmd" >&2
    if (( have_screen )); then
        printf '[e2e]   console  : %s   (VGA; bugcheck/ASSERT text is here, never on serial)\n' "$screen_ppm" >&2
    fi
    if (( JOURNEY_EXPECT_HARNESS_FAILURE )); then
        printf '[e2e]   this journey requires the harness to FAIL; it did not\n' >&2
        printf '[e2e]   reached-stage markers : ' >&2
        printf '/%s/ ' "${all_expect[@]}" >&2; printf '\n' >&2
        printf '[e2e]   must not appear : ' >&2
        printf '/%s/ ' "${JOURNEY_MUST_NOT_APPEAR[@]}" >&2; printf '\n' >&2
    elif [[ -n "$expect_failure" ]]; then
        printf '[e2e]   expected failure: /%s/\n' "$expect_failure" >&2
        printf '[e2e]   must not appear : ' >&2
        printf '/%s/ ' "${JOURNEY_MUST_NOT_APPEAR[@]}" >&2; printf '\n' >&2
    else
        printf '[e2e]   expected : ' >&2
        printf '/%s/ ' "${all_expect[@]}" >&2; printf '\n' >&2
        (( ${#missing[@]} )) && { printf '[e2e]   missing  : ' >&2; printf '/%s/ ' "${missing[@]}" >&2; printf '\n' >&2; }
    fi
    printf '[e2e]   serial log tail (last 80 lines):\n' >&2
    tail -n 80 "$log_file" 2>/dev/null | sed 's/^/[e2e]   | /' >&2
    printf '[e2e]   qemu stdout/stderr (last 20 lines):\n' >&2
    tail -n 20 "$qemu_out" 2>/dev/null | sed 's/^/[e2e]   | /' >&2
    return 1
}

# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------

cmd_list() {
    local f name title risk phase pend
    printf '%-36s %-6s %-5s %s\n' JOURNEY RISK PHASE TITLE 2>/dev/null
    for f in "$JOURNEYS_DIR"/*.sh; do
        [[ -e "$f" ]] || continue
        ( load_journey "$(basename "$f" .sh)" >/dev/null 2>&1
          pend=""
          [[ -n "$JOURNEY_PENDING_REASON" ]] && pend=" [PENDING: $JOURNEY_PENDING_REASON]"
          printf '%-36s %-6s %-5s %s%s\n' "$JOURNEY_NAME" "$JOURNEY_RISK" "$JOURNEY_PHASE" "$JOURNEY_TITLE" "$pend" 2>/dev/null )
    done
}

cmd_prepare() {
    # toolchain.sh reads these from the environment; --libernt-src lands in LIBERNT_SRC, which
    # is the name ts_find_libernt_src() probes first.
    LIBERNT_SRC="${LIBERNT_SRC_ARG:-${LIBERNT_SRC:-}}" \
    TS_FREELDR_IMAGE="${FREELDR_IMAGE_ARG:-/var/tmp/libernt/ReactOS.img}" \
    TS_BOOT_FILES="${BOOT_FILES_ARG:-}" \
    TS_IMAGE_OFFSET="${IMAGE_OFFSET_ARG:-}" \
        bash "$E2E_DIR/toolchain.sh" prepare || die "toolchain preparation failed"
}

cmd_run() {
    local name=$1
    load_journey "$name"

    if [[ -n "$JOURNEY_PENDING_REASON" ]]; then
        printf '\n[e2e] PENDING %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE"
        printf '[e2e]   reason: %s\n' "$JOURNEY_PENDING_REASON"
        printf '[e2e]   this is a tracked gap, not a skip: see docs/e2e-boot.md\n'
        return 77
    fi

    # Toolchain is required, not assumed: fail with the fix, not with a QEMU mystery.
    [[ -f "$E2E_CACHE/toolchain/fat.bin" && -f "$E2E_CACHE/toolchain/dosmbr.bin" ]] ||
        die "boot sectors missing; run: $0 prepare"
    local bootfiles=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    e2e_find_file "$bootfiles" FREELDR.SYS >/dev/null ||
        die "no FREELDR.SYS in $bootfiles; run: $0 prepare"
    command -v qemu-system-x86_64 >/dev/null || die "qemu-system-x86_64 not found"

    # A journey can refuse to run for a reason it computes (missing artifacts, a build without
    # the f2fs driver, ...).  It prints the reason; the harness reports it as a tracked gap.
    if declare -F journey_prereq >/dev/null; then
        local unmet=""
        if ! unmet=$(journey_prereq); then
            printf '\n[e2e] PENDING %s (%s)\n' "$JOURNEY_NAME" "$JOURNEY_TITLE"
            printf '[e2e]   reason: %s\n' "$unmet"
            printf '[e2e]   this is a tracked gap, not a skip: see docs/e2e-boot.md\n'
            return 77
        fi
    fi

    local work="$RUNS_DIR/$JOURNEY_NAME"
    rm -rf "$work"
    mkdir -p "$work"
    : >"$work/result.env"

    local rc=0
    step_build_fixture "$work" || rc=1
    (( rc == 0 )) && { step_make_boot_partition "$work" || rc=1; }
    (( rc == 0 )) && { step_assemble_disk "$work" || rc=1; }
    if (( rc == 0 )); then
        if [[ "${DRY_RUN:-0}" == "1" ]]; then
            log "dry-run: image built, not booted: $work/disk.img"
        else
            step_boot_and_assert "$work" || rc=1
        fi
    fi

    {
        printf 'journey=%s\n' "$JOURNEY_NAME"
        printf 'title=%s\n' "$JOURNEY_TITLE"
        printf 'risk=%s\n' "$JOURNEY_RISK"
        printf 'phase=%s\n' "$JOURNEY_PHASE"
        printf 'exit=%s\n' "$rc"
        printf 'serial_log=%s\n' "$work/serial.log"
        printf 'image=%s\n' "$work/disk.img"
        printf 'built_at=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    } >"$work/result.env"

    if (( rc == 0 )) && [[ "${KEEP:-0}" != "1" ]]; then
        # The serial log is the diagnostic and is cheap; the image is 16-32 MiB and is only
        # worth keeping when someone asks or when the run was red.
        rm -f "$work/disk.img" "$work/boot.fat"
        log "artifacts: $work/serial.log (image removed; pass --keep to retain it)"
    elif (( rc == 0 )); then
        log "artifacts: $work/serial.log and $work/disk.img (--keep)"
    fi
    return "$rc"
}

cmd_all() {
    local -a names
    mapfile -t names < <(journey_list_names)
    local -a failed=() pending=() passed=()
    local n rc
    for n in "${names[@]}"; do
        cmd_run "$n"
        rc=$?
        case "$rc" in
            0)  passed+=("$n") ;;
            77) pending+=("$n") ;;
            *)  failed+=("$n") ;;
        esac
    done
    printf '\n[e2e] ===== summary =====\n'
    printf '[e2e] passed : %s\n' "${passed[*]:-none}"
    printf '[e2e] pending: %s\n' "${pending[*]:-none}"
    printf '[e2e] failed : %s\n' "${failed[*]:-none}"
    # Never let a stale loader hide behind a green line: the warning goes in the summary too, because the
    # first version of this printed it once per journey and the count is what people actually read.
    if [[ -n ${E2E_STALE_BOOTFILES:-} ]]; then
        printf '[e2e] WARNING: judged a STALE FreeLoader build (%s); see the warning above\n' \
            "$(basename "$E2E_STALE_BOOTFILES")"
    fi
    (( ${#failed[@]} == 0 ))
}

# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------

main() {
    local cmd=${1:-}; shift || true
    [[ -n "$cmd" ]] || { sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 2; }

    local -a rest=()
    OVERRIDE_TIMEOUT=""
    while (( $# )); do
        case "$1" in
            --keep) KEEP=1 ;;
            --dry-run) DRY_RUN=1 ;;
            --verbose|-v) VERBOSE=1 ;;
            --timeout) shift; OVERRIDE_TIMEOUT=${1:-} ;;
            --libernt-src) shift; LIBERNT_SRC_ARG=${1:-} ;;
            --freeldr-image) shift; FREELDR_IMAGE_ARG=${1:-} ;;
            --boot-files) shift; BOOT_FILES_ARG=${1:-} ;;
            --payload-image) shift; PAYLOAD_IMAGE_ARG=${1:-} ;;
            --image-offset) shift; IMAGE_OFFSET_ARG=${1:-} ;;
            --accel) shift; E2E_ACCEL=${1:-} ;;
            -h|--help) sed -n '2,40p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
            *) rest+=("$1") ;;
        esac
        shift
    done

    # A stale loader is a property of the *run*, not of a journey, so the provenance check happens once
    # here -- after the arguments are parsed, because `--boot-files` is one of them, and checking before
    # parsing silently looked at the default cache instead of the build the caller named.
    local _cmd_bf _cmd_sys
    _cmd_bf=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    _cmd_sys=$(e2e_find_file "$_cmd_bf" FREELDR.SYS 2>/dev/null) || _cmd_sys=""
    e2e_bootfiles_provenance_warn "$_cmd_sys"

    case "$cmd" in
        list) cmd_list ;;
        prepare) cmd_prepare ;;
        run) [[ ${#rest[@]} -ge 1 ]] || die "run needs a journey name"; cmd_run "${rest[0]}" ;;
        all) cmd_all ;;
        *) die "unknown command '$cmd' (list|prepare|run JOURNEY|all)" ;;
    esac
}

main "$@"
