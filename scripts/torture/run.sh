#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# The torture round, end to end, on a real ReactOS kernel:
#
#   build the driver from HEAD -> build the three media -> boot -> copy the dataset onto the volume
#   under test -> clean shutdown -> reboot -> copy it off onto the second volume -> clean shutdown
#   -> extract both partitions with dd -> verify both, twice, through our own reader -> fsck.f2fs.
#
# The shape is the one LiberNT's entry bar asks for ("copy a lot of data to the volume, reboot,
# checksum against known-good checksums; if that matches, copy the data from the F2FS volume to
# external storage and checksum that").  What makes it a torture round rather than a smoke test:
# the source is read-only media, the second volume is written through the same driver, and the
# host reads both back with `f2fsnt`, so the NT driver is out of the verification path.
#
# Everything measured is recorded under the run directory; the README.md there is the report.
#
# Re-runnable: every run gets its own run-<UTC> directory, a fresh copy of the ReactOS system disk
# (dd, never cp -- see docs/vm-runbook.md trap 11), and its own media.
#
# Usage:
#   run.sh [--big] [--many N] [--max-size BYTES] [--phase-timeout SECONDS] [--no-build]
#          [--keep-vm] [--run-dir DIR]
#
# Environment:
#   TORTURE_WORK     root for artefacts           (default /var/tmp/torture-work)
#   TORTURE_REACTOS  installed ReactOS disk image (default /var/tmp/vm-work2/reactos.img)
#   TORTURE_MTOOLS   directory holding mcopy/mdir (default <work>/tools/mtools/usr/bin)
#   F2FSNT_CLI       host reader binary           (default <repo>/target/release/f2fsnt)
set -euo pipefail
export LC_ALL=C

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TORTURE=$ROOT/scripts/torture
WORK=${TORTURE_WORK:-/var/tmp/torture-work}
BASE_SYS=${TORTURE_REACTOS:-/var/tmp/vm-work2/reactos.img}
MTOOLS_DIR=${TORTURE_MTOOLS:-$WORK/tools/mtools/usr/bin}
CLI=${F2FSNT_CLI:-$ROOT/target/release/f2fsnt}

BIG=0
MANY=300
MAX_SIZE=0
PHASE_TIMEOUT=${TORTURE_PHASE_TIMEOUT:-3600}
DO_BUILD=1
KEEP_VM=0
# The volume's write mode, as the driver reads it from
# `HKLM\System\CurrentControlSet\Services\f2fs\Parameters\WriteBack`.  Empty leaves it alone, which is
# also how an unconfigured machine looks; 0 and 1 set it explicitly.
WRITE_MODE=
RUN_OVERRIDE=""

while (($#)); do
    case $1 in
        --big) BIG=1; shift ;;
        --many) MANY=$2; shift 2 ;;
        --max-size) MAX_SIZE=$2; shift 2 ;;
        --phase-timeout) PHASE_TIMEOUT=$2; shift 2 ;;
        --no-build) DO_BUILD=0; shift ;;
        --keep-vm) KEEP_VM=1; shift ;;
        --write-mode) WRITE_MODE=$2; shift 2 ;;
        --run-dir) RUN_OVERRIDE=$2; shift 2 ;;
        -h|--help) sed -n '3,40p' "$0"; exit 0 ;;
        *) echo "run: unknown argument $1" >&2; exit 2 ;;
    esac
done

# ------------------------------------------------------------------ plumbing

say() { printf '%s\n' "$*"; }
die() { printf 'run: %s\n' "$*" >&2; exit 1; }

if [[ -n $RUN_OVERRIDE ]]; then
    RUN=$RUN_OVERRIDE
else
    RUN=$WORK/run-$(date -u +%Y%m%dT%H%M%SZ)
fi
mkdir -p "$RUN"
ln -sfn "$RUN" "$WORK/latest" 2>/dev/null || true
RUNID=$(date -u +%Y%m%dT%H%M%SZ)-$(od -An -N3 -tx1 /dev/urandom | tr -d ' \n')
FACTS=$RUN/facts.tsv
: > "$FACTS"

record() { printf '%s\t%s\n' "$1" "$2" >> "$FACTS"; }
log() { printf '[%s] %s\n' "$(date -u +%H:%M:%SZ)" "$*" | tee -a "$RUN/run.log"; }

fact() { # fact <key> <value>
    record "$1" "$2"
}

now() { date +%s; }

monitor() { # monitor <socket> <command...>
    python3 - "$@" <<'PY'
import socket, sys, time
path, cmds = sys.argv[1], sys.argv[2:]
s = socket.socket(socket.AF_UNIX)
s.settimeout(1.0)
s.connect(path)
for c in cmds:
    s.sendall((c + "\n").encode())
    time.sleep(0.1)
time.sleep(0.4)
out = b""
try:
    while True:
        b = s.recv(65536)
        if not b:
            break
        out += b
except socket.timeout:
    pass
s.close()
sys.stdout.write(out.decode("utf-8", "replace"))
PY
}

ensure_mtools() {
    MCOPY=$MTOOLS_DIR/mcopy
    MDIR=$MTOOLS_DIR/mdir
    MDEL=$MTOOLS_DIR/mdel
    if [[ -x $MCOPY && -x $MDIR && -x $MDEL ]]; then
        return
    fi
    if command -v mcopy >/dev/null && command -v mdir >/dev/null && command -v mdel >/dev/null; then
        MCOPY=$(command -v mcopy); MDIR=$(command -v mdir); MDEL=$(command -v mdel)
        fact mtools system
        return
    fi
    log "mtools not installed; fetching the package and unpacking it locally (no root needed)"
    mkdir -p "$WORK/tools"
    ( cd "$WORK/tools" && apt-get download mtools >/dev/null 2>&1 ) || die "cannot obtain mtools"
    dpkg-deb -x "$WORK"/tools/mtools_*.deb "$WORK/tools/mtools"
    MCOPY=$MTOOLS_DIR/mcopy
    MDIR=$MTOOLS_DIR/mdir
    MDEL=$MTOOLS_DIR/mdel
    [[ -x $MCOPY ]] || die "mtools unpack did not produce mcopy"
    fact mtools unpacked
}

qemu_pid=""

stop_vm() {
    local phase=$1
    [[ -n $qemu_pid ]] || return 0
    log "powerdown ($phase)"
    monitor "$RUN/mon-$phase.sock" "system_powerdown" >/dev/null 2>&1 || true
    local deadline
    deadline=$(( $(now) + 180 ))
    while kill -0 "$qemu_pid" 2>/dev/null && (( $(now) < deadline )); do
        sleep 2
    done
    if kill -0 "$qemu_pid" 2>/dev/null; then
        log "qemu did not exit 180 s after system_powerdown; taking a screenshot and killing it"
        monitor "$RUN/mon-$phase.sock" "screendump $RUN/stuck-$phase.ppm" >/dev/null 2>&1 || true
        kill -9 "$qemu_pid" 2>/dev/null || true
        record "powerdown_$phase" "timeout"
    else
        record "powerdown_$phase" "clean"
    fi
    wait "$qemu_pid" 2>/dev/null || true
    qemu_pid=""
}

# One boot: start QEMU, wait for the guest's own completion line on disk, shut down cleanly.
# The completion line is "TORTURE-DONE token=<RUNID>-<phase>"; neither the injected binary nor the
# startup script contains that whole string, so a hit in the raw image means the guest wrote it.
# (Measured the hard way: "TORTURE-DONE phase=in" alone matched the TORTURE.EXE binary at t=0.)
boot_phase() {
    local phase=$1 token=$2 timeout=$3
    local serial=$RUN/serial-$phase.log
    rm -f "$RUN/mon-$phase.sock" "$serial"
    # **No VNC port.**  The harness only ever needs screenshots, and it takes those through the QEMU
    # monitor socket (`screendump`); the fixed `-vnc 127.0.0.1:23` meant that a stale emulator from an
    # interrupted round made the *next* round fail to start at all -- QEMU exited with "Address already in
    # use", the serial log stayed empty, and the report read as if the guest had failed.  Measured on
    # 2026-10-29: one leftover process cost a whole round and produced no evidence.
    log "booting for phase $phase (monitor $RUN/mon-$phase.sock)"
    qemu-system-i386 "${ACCEL[@]}" -M pc -m 1024 -smp 1 \
        -drive file="$RUN/sys.img",format=raw,if=ide,index=0,media=disk \
        -drive file="$RUN/media/d.img",format=raw,if=ide,index=1,media=disk \
        -drive file="$RUN/media/e.img",format=raw,if=ide,index=2,media=disk \
        -drive file="$RUN/media/src.iso",format=raw,if=ide,index=3,media=cdrom \
        -boot c -serial "file:$serial" -display none \
        -monitor "unix:$RUN/mon-$phase.sock,server=on,wait=off" -no-reboot \
        > "$RUN/qemu-$phase.out" 2>&1 &
    qemu_pid=$!
    echo "$qemu_pid" > "$RUN/qemu-$phase.pid"
    local started deadline next_report
    started=$(now)
    deadline=$((started + timeout))
    next_report=$((started + 120))
    local found=0 stalled=0
    while :; do
        if ! kill -0 "$qemu_pid" 2>/dev/null; then
            log "qemu exited before the completion line appeared (phase $phase)"
            break
        fi
        if grep -a -q -m1 -F "TORTURE-DONE phase=$phase token=$token" "$RUN/sys.img" 2>/dev/null; then
            found=1
            break
        fi
        if (( $(now) >= deadline )); then
            break
        fi
        if (( $(now) >= next_report )); then
            log "phase $phase still running after $(( $(now) - started )) s"
            next_report=$(( $(now) + 120 ))
        fi
        # An assertion is a finding, not a reason to stop: recover the console with `i` once, so
        # the round can finish and report it.
        if (( stalled == 0 )) && (( $(now) - started > 300 )); then
            if grep -a -q -m1 'Assertion failed' "$serial" 2>/dev/null; then
                log "an assertion is on the serial log; sending 'i' to recover the console"
                monitor "$RUN/mon-$phase.sock" "screendump $RUN/assert-$phase.ppm" "sendkey i" >/dev/null 2>&1 || true
                record "assertion_$phase" "yes"
            fi
            stalled=1
        fi
        sleep 10
    done
    local waited=$(( $(now) - started ))
    record "boot_seconds_$phase" "$waited"
    if (( found == 0 )); then
        log "phase $phase did NOT complete; taking a screenshot before shutdown"
        monitor "$RUN/mon-$phase.sock" "screendump $RUN/stuck-$phase.ppm" >/dev/null 2>&1 || true
        if [[ -f $RUN/stuck-$phase.ppm ]] && command -v convert >/dev/null; then
            convert "$RUN/stuck-$phase.ppm" "$RUN/stuck-$phase.png" 2>/dev/null || true
        fi
        record "completed_$phase" "no"
    else
        log "phase $phase completed after ${waited} s"
        record "completed_$phase" "yes"
    fi
    stop_vm "$phase"
    # What the boot said about the driver and the shutdown.
    if grep -q 'f2fs.sys: registered as a filesystem' "$serial"; then
        record "driver_loaded_$phase" "yes"
    else
        record "driver_loaded_$phase" "no"
    fi
    if grep -q 'f2fs.sys: clean shutdown' "$serial"; then
        record "clean_shutdown_$phase" "yes"
    else
        record "clean_shutdown_$phase" "no"
    fi
    record "assertions_$phase" "$(grep -c 'Assertion failed' "$serial" 2>/dev/null || true)"
    record "serial_lines_$phase" "$(wc -l < "$serial")"
}

inject() { # inject <host-file> <guest-path>
    "$MCOPY" -o -i "$SYS_SPEC" "$1" "$2"
}

write_startup() { # write_startup <token-in> <token-out>
    local token_in=$1 token_out=$2
    # One script for both boots, written once.  The discriminator is a file the *guest* writes on
    # its own system volume at the end of phase 1, never a probe of the F2FS volume: `if exist
    # D:\many\small-0000.txt` at boot asked the driver to open a path whose parent did not exist,
    # and the guest then failed an assertion in ReactOS's pool code after two
    # "Freeing pool - invalid tag specified: VPB != Fatv" messages.  The C: test is a plain FAT
    # lookup that cmd does all the time.
    # **Set the write mode before the service starts, and read it back.**  The driver reads the parameter at
    # mount, so it has to be in place first; and the value is read back because a `reg add` that failed is
    # otherwise indistinguishable from a parameter nobody set -- both leave the driver write-through.
    write_mode_cmd=""
    if [[ -n $WRITE_MODE ]]; then
        write_mode_cmd="reg add \"HKLM\\System\\CurrentControlSet\\Services\\f2fs\\Parameters\" /v WriteBack /t REG_DWORD /d $WRITE_MODE /f >> C:\\REGSET.LOG 2>&1
echo REG ADD EXIT %ERRORLEVEL% >> C:\\REGSET.LOG
reg query \"HKLM\\System\\CurrentControlSet\\Services\\f2fs\\Parameters\" /v WriteBack >> C:\\REGSET.LOG 2>&1"
    fi
    cat > "$RUN/torture.cmd" <<EOF
@echo off
${write_mode_cmd}
sc start f2fs > C:\\STARTUP.LOG 2>&1
echo SC EXIT %ERRORLEVEL% >> C:\\STARTUP.LOG
if exist C:\\PHASE2.FLG goto phaseout
C:\\TORTURE.EXE in auto auto 65536 65536 token=$token_in >> C:\\STARTUP-IN.LOG 2>&1
echo TOOL EXIT %ERRORLEVEL% >> C:\\STARTUP-IN.LOG
goto end
:phaseout
C:\\TORTURE.EXE out auto auto 4096 4096 token=$token_out >> C:\\STARTUP-OUT.LOG 2>&1
echo TOOL EXIT %ERRORLEVEL% >> C:\\STARTUP-OUT.LOG
:end
EOF
    # A batch file MUST be CRLF (docs/vm-runbook.md trap 3): an LF-only .cmd makes cmd print "Bad
    # command or filename" for every line, including lines that work when typed.
    python3 - "$RUN/torture.cmd" <<'CRLF'
import sys
path = sys.argv[1]
data = open(path, "rb").read().replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")
open(path, "wb").write(data)
CRLF
    inject "$RUN/torture.cmd" "::/DOCUME~1/Administrator/Start Menu/Programs/Startup/TORTURE.CMD"
    # **Verify the startup item landed.**  The driver and the probe are checked right after their
    # copy; the startup script was not, and a copy that silently went nowhere leaves a run that
    # boots, copies nothing and waits out the phase timeout -- which reads as an FSD failure.
    "$MDIR" -i "$SYS_SPEC" "::/DOCUME~1/Administrator/Start Menu/Programs/Startup/TORTURE.CMD" \
        > "$RUN/startup-injected.txt" 2>&1 \
        || die "the startup script did not land on the system disk; see $RUN/startup-injected.txt"
}

extract_partition() { # extract_partition <disk> <out>
    dd if="$1" of="$2" bs=512 skip="$PART_START" count="$PART_SECTORS" status=none
    local size
    size=$(stat -c %s "$2")
    [[ $size == "$PART_BYTES" ]] || die "extracted $2 is $size bytes, expected $PART_BYTES"
    # The extraction must be the disk's own bytes; a mismatch here is the host, not the guest.
    if cmp -s -n "$PART_BYTES" "$2" <(dd if="$1" bs=512 skip="$PART_START" count="$PART_SECTORS" status=none); then
        record "extract_identical_$(basename "$2")" "yes"
    else
        record "extract_identical_$(basename "$2")" "no"
    fi
}

verify_image() { # verify_image <image> <tag>
    local image=$1 tag=$2
    for run in 1 2; do
        if python3 "$TORTURE/verify.py" --manifest "$RUN/dataset/manifest.sha256" \
                --image "$image" --f2fsnt "$CLI" > "$RUN/verify-$tag-$run.txt" 2>&1; then
            record "verify_$tag-$run" "pass"
        else
            record "verify_$tag-$run" "fail"
        fi
    done
}

check_image() { # f2fsnt check, twice
    local image=$1 tag=$2
    for run in 1 2; do
        if "$CLI" check "$image" > "$RUN/check-$tag-$run.txt" 2>&1; then
            record "check_$tag-$run" "pass"
        else
            record "check_$tag-$run" "fail"
        fi
    done
}

fsck_image() { # fsck_image <image> <tag> -- on a copy, because fsck rewrites what it fixes
    local image=$1
    local tag=$2
    local copy
    copy=$RUN/fsck-$tag.img
    dd if="$image" of="$copy" bs=16M status=none
    local before after
    before=$(sha256sum "$copy" | cut -d' ' -f1)
    fsck.f2fs -f "$copy" > "$RUN/fsck-$tag.txt" 2>&1 || true
    after=$(sha256sum "$copy" | cut -d' ' -f1)
    record "fsck_input_changed_$tag" "$([[ $before == $after ]] && echo no || echo yes)"
    python3 - "$RUN/fsck-$tag.txt" "$tag" "$RUN/facts.tsv" <<'PY'
import re, sys
path, tag, facts = sys.argv[1], sys.argv[2], sys.argv[3]
text = open(path, encoding="utf-8", errors="replace").read()
m = re.search(r"checkpoint state = (\d+)", text)
state = m.group(1) if m else "?"
fsck_lines = [l for l in text.splitlines() if "[FSCK]" in l]
# Informational lines carry no verdict; the checks are the ones carrying [Ok..] or [Fail].
checks = [l for l in fsck_lines if "[Ok..]" in l or "[Fail]" in l]
not_ok = [l for l in checks if "[Fail]" in l]
asserts = text.count("[ASSERT]")
wrong = text.count("has wrong ext")
with open(facts, "a", encoding="utf-8") as handle:
    handle.write("fsck_state_%s\t%s\n" % (tag, state))
    handle.write("fsck_lines_%s\t%d\n" % (tag, len(fsck_lines)))
    handle.write("fsck_checks_%s\t%d\n" % (tag, len(checks)))
    handle.write("fsck_not_ok_%s\t%d\n" % (tag, len(not_ok)))
    handle.write("fsck_asserts_%s\t%d\n" % (tag, asserts))
    handle.write("fsck_wrong_ext_%s\t%d\n" % (tag, wrong))
if not_ok:
    print("fsck %s: not-ok lines: %r" % (tag, not_ok[:4]))
PY
}

# ------------------------------------------------------------------ 0: preconditions

log "run directory $RUN"
for tool in qemu-system-i386 i686-w64-mingw32-gcc mkfs.f2fs fsck.f2fs xorriso dd sha256sum cmp python3; do
    command -v "$tool" >/dev/null || die "missing tool: $tool"
done
[[ -f $BASE_SYS ]] || die "no installed ReactOS image at $BASE_SYS (set TORTURE_REACTOS)"
ensure_mtools

fact run_id "$RUNID"
fact work "$RUN"
fact host "$(uname -srm)"
fact qemu "$(qemu-system-i386 --version | head -1)"
fact qemu_kvm "$([[ -w /dev/kvm ]] && echo yes || echo no)"
fact mkfs_f2fs "$(mkfs.f2fs -V 2>&1 | head -1)"
fact fsck_f2fs "$(fsck.f2fs -V 2>&1 | head -1)"
fact xorriso "$(xorriso --version 2>&1 | head -1)"
fact reactos_image "$BASE_SYS"
fact reactos_sha256 "$(sha256sum "$BASE_SYS" | cut -d' ' -f1)"
fact reactos_size "$(stat -c %s "$BASE_SYS")"

if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
    # Same fallback the e2e harness already uses: TCG is slow but it boots, and a round that refuses to start
    # because a sandbox hides /dev/kvm measures nothing at all.  `TORTURE_ACCEL=kvm|tcg` pins it.
    if [[ "${TORTURE_ACCEL:-auto}" == "kvm" ]]; then
        die "TORTURE_ACCEL=kvm but /dev/kvm is not readable and writable by this user"
    fi
    log "warning: /dev/kvm is not readable and writable by this user; falling back to TCG (slow, but it measures)"
    ACCEL=(-accel tcg)
    fact accel tcg
else
    ACCEL=(-accel kvm)
    fact accel kvm
fi
if [[ "${TORTURE_ACCEL:-auto}" == "tcg" ]]; then
    ACCEL=(-accel tcg)
    fact accel tcg
fi

# ------------------------------------------------------------------ 1: driver from HEAD

DRIVER=$ROOT/target/i686-pc-windows-gnu/release/f2fs.sys
if ((DO_BUILD)); then
    log "building the driver from HEAD"
    ( cd "$ROOT" && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686 ) > "$RUN/build-driver.log" 2>&1 \
        || { tail -40 "$RUN/build-driver.log" >&2; die "the driver build failed"; }
    grep -q 'DRIVER IMAGE OK' "$RUN/build-driver.log" || die "the driver build did not print DRIVER IMAGE OK"
else
    [[ -f $DRIVER ]] || die "--no-build but no driver at $DRIVER"
fi
[[ -f $DRIVER ]] || die "no driver image at $DRIVER"
git -C "$ROOT" rev-parse HEAD > "$RUN/commit.txt" 2>/dev/null || echo unknown > "$RUN/commit.txt"
git -C "$ROOT" status --porcelain > "$RUN/git-status.txt" 2>/dev/null || true
fact commit "$(cat "$RUN/commit.txt")"
fact driver_size "$(stat -c %s "$DRIVER")"
fact driver_sha256 "$(sha256sum "$DRIVER" | cut -d' ' -f1)"
fact git_dirty "$(wc -l < "$RUN/git-status.txt") files"

# ------------------------------------------------------------------ 2: the host reader

log "building the host reader (f2fsnt)"
( cd "$ROOT" && cargo build --release -p f2fs-cli ) > "$RUN/build-cli.log" 2>&1 \
    || { tail -30 "$RUN/build-cli.log" >&2; die "the f2fsnt build failed"; }
[[ -x $CLI ]] || die "no f2fsnt at $CLI"
fact cli_sha256 "$(sha256sum "$CLI" | cut -d' ' -f1)"
fact cli_version "$("$CLI" version 2>&1 | head -1)"

# ------------------------------------------------------------------ 3: media

log "building the media (ISO + two F2FS disks)"
build_args=(--out "$RUN/media" --dataset "$RUN/dataset" --many "$MANY")
((BIG)) && build_args+=(--big)
((MAX_SIZE)) && build_args+=(--max-size "$MAX_SIZE")
bash "$TORTURE/build-media.sh" "${build_args[@]}" > "$RUN/build-media.log" 2>&1 \
    || { tail -30 "$RUN/build-media.log" >&2; die "build-media failed"; }
fact iso_size "$(stat -c %s "$RUN/media/src.iso")"
fact iso_sha256 "$(sha256sum "$RUN/media/src.iso" | cut -d' ' -f1)"
fact d_pristine_sha256 "$(sha256sum "$RUN/media/d.img" | cut -d' ' -f1)"
fact e_pristine_sha256 "$(sha256sum "$RUN/media/e.img" | cut -d' ' -f1)"
fact dataset_files "$(grep -c '^[0-9a-f]\{64\}  ' "$RUN/dataset/manifest.sha256")"
fact dataset_bytes "$(awk '{s+=$2} END {print s}' "$RUN/dataset/manifest.sha256")"
fact dataset_big "$BIG"
fact dataset_many "$MANY"
fact dataset_max_size "$MAX_SIZE"

# The pristine volume is the control: mkfs.f2fs alone reads as state 185 (stale nat_bits), and the
# driver is what turns it into 105.  Extract it before the guest touches it.
PART_START=$(python3 -c "import struct,sys;d=open('$RUN/media/d.img','rb').read(512);print(struct.unpack_from('<I',d,446+8)[0])")
PART_SECTORS=$(python3 -c "import struct,sys;d=open('$RUN/media/d.img','rb').read(512);print(struct.unpack_from('<I',d,446+8+4)[0])")
PART_BYTES=$((PART_SECTORS * 512))
fact partition_lba "$PART_START"
fact partition_sectors "$PART_SECTORS"
extract_partition "$RUN/media/d.img" "$RUN/d-pristine.img"
fsck_image "$RUN/d-pristine.img" "pristine"
extract_partition "$RUN/media/e.img" "$RUN/e-pristine.img"

# ------------------------------------------------------------------ 4: the guest probe

log "compiling the guest probe"
i686-w64-mingw32-gcc -O2 -static -D__USE_MINGW_ANSI_STDIO=1 -Wall -Wextra \
    -o "$RUN/TORTURE.EXE" "$TORTURE/guest/torture.c" > "$RUN/build-guest.log" 2>&1 \
    || { cat "$RUN/build-guest.log" >&2; die "the guest probe did not compile"; }
fact guest_sha256 "$(sha256sum "$RUN/TORTURE.EXE" | cut -d' ' -f1)"
fact guest_size "$(stat -c %s "$RUN/TORTURE.EXE")"

# ------------------------------------------------------------------ image sanity

# **The base image is checked before it is used.**  A damaged FAT on the system disk makes
# `smss.exe`'s standard-information query reach `fastfat!FatPopUpFileCorrupt`, which raises
# `STATUS_FILE_CORRUPT_ERROR`; ReactOS's error logger asserts on that status (`iomgr/error.c:716`)
# and the guest dies before the FSD copy starts, which reads as an FSD failure.  Measured on
# 2026-11-04: the harness's own base image failed `fsck.vfat` with a truncated PAGEFILE.SYS chain
# and a SYSTEM hive chain longer than its size.
log "checking the base system image"
SYS_OFF_PRE=$(python3 -c "import struct;d=open('$BASE_SYS','rb').read(512);print(struct.unpack_from('<I',d,446+8)[0]*512)")
SYS_SECT_PRE=$(python3 -c "import struct;d=open('$BASE_SYS','rb').read(512);print(struct.unpack_from('<I',d,446+12)[0])")
dd if="$BASE_SYS" of="$RUN/base-fat.img" bs=512 skip=$((SYS_OFF_PRE / 512)) count="$SYS_SECT_PRE" status=none
fsck.vfat -n "$RUN/base-fat.img" > "$RUN/base-fsck.txt" 2>&1 || true
if grep -qE 'Contains a free cluster|Truncating file|cluster chain length' "$RUN/base-fsck.txt"; then
    first=$(grep -m1 -E 'Contains a free cluster|Truncating file|cluster chain length' "$RUN/base-fsck.txt")
    rm -f "$RUN/base-fat.img"
    die "the base system image's FAT is corrupt ($first); rebuild $BASE_SYS before a round (the full fsck is in $RUN/base-fsck.txt)"
fi
rm -f "$RUN/base-fat.img"
fact base_image_fat clean

# ------------------------------------------------------------------ 5: the system disk

log "copying the ReactOS system disk (dd, not cp)"
dd if="$BASE_SYS" of="$RUN/sys.img" bs=16M status=none
SYS_OFF=$(python3 -c "import struct;d=open('$RUN/sys.img','rb').read(512);print(struct.unpack_from('<I',d,446+8)[0]*512)")
SYS_SPEC=$RUN/sys.img@@$SYS_OFF
fact sys_partition_offset "$SYS_OFF"
inject "$DRIVER" ::/REACTOS/SYSTEM32/DRIVERS/F2FS.SYS
inject "$RUN/TORTURE.EXE" ::/TORTURE.EXE
"$MDEL" -i "$SYS_SPEC" ::/PH1.LOG ::/PH2.LOG ::/PRB.LOG ::/STARTUP.LOG ::/STARTUP-IN.LOG ::/STARTUP-OUT.LOG ::/PHASE2.FLG 2>/dev/null || true
"$MDIR" -i "$SYS_SPEC" ::/REACTOS/SYSTEM32/DRIVERS/F2FS.SYS ::/TORTURE.EXE \
    > "$RUN/injected.txt" 2>&1 || die "the driver or the probe did not land on the system disk"
record "injected_driver_size" "$(grep -i 'f2fs' "$RUN/injected.txt" | awk '{print $3}')"

# ------------------------------------------------------------------ 6: phase 1, copy in

TOKEN_IN="$RUNID-in"
TOKEN_OUT="$RUNID-out"
write_startup "$TOKEN_IN" "$TOKEN_OUT"
boot_phase in "$TOKEN_IN" "$PHASE_TIMEOUT"
extract_partition "$RUN/media/d.img" "$RUN/d-after-phase1.img"
extract_partition "$RUN/media/e.img" "$RUN/e-after-phase1.img"
fact d_after1_sha256 "$(sha256sum "$RUN/d-after-phase1.img" | cut -d' ' -f1)"
fact e_after1_sha256 "$(sha256sum "$RUN/e-after-phase1.img" | cut -d' ' -f1)"
fact d_disk_after1_sha256 "$(sha256sum "$RUN/media/d.img" | cut -d' ' -f1)"
fact e_disk_after1_sha256 "$(sha256sum "$RUN/media/e.img" | cut -d' ' -f1)"

# The first required verdict: the copy-in volume, read back by our own reader.
verify_image "$RUN/d-after-phase1.img" "d-after1"
# And the control: the external volume must still be empty, or phase 2 is not measuring the copy.
fact e_after1_files "$("$CLI" ls -R "$RUN/e-after-phase1.img" 2>/dev/null | grep -c '^-' || true)"

# ------------------------------------------------------------------ 7: reboot, phase 2, copy out

log "reboot: phase 2"
boot_phase out "$TOKEN_OUT" "$PHASE_TIMEOUT"
extract_partition "$RUN/media/d.img" "$RUN/d-after-phase2.img"
extract_partition "$RUN/media/e.img" "$RUN/e-after-phase2.img"
fact d_after2_sha256 "$(sha256sum "$RUN/d-after-phase2.img" | cut -d' ' -f1)"
fact e_after2_sha256 "$(sha256sum "$RUN/e-after-phase2.img" | cut -d' ' -f1)"
fact d_disk_after2_sha256 "$(sha256sum "$RUN/media/d.img" | cut -d' ' -f1)"
fact e_disk_after2_sha256 "$(sha256sum "$RUN/media/e.img" | cut -d' ' -f1)"

# The second required verdict: the copy-off volume.  D: again as well: the reboot must not have
# changed what phase 1 wrote.
verify_image "$RUN/e-after-phase2.img" "e-after2"
verify_image "$RUN/d-after-phase2.img" "d-after2"
check_image "$RUN/d-after-phase2.img" "d-after2"
check_image "$RUN/e-after-phase2.img" "e-after2"
check_image "$RUN/d-after-phase1.img" "d-after1"

fsck_image "$RUN/d-after-phase2.img" "d-after2"
fsck_image "$RUN/e-after-phase2.img" "e-after2"

"$CLI" ls -R "$RUN/d-after-phase2.img" > "$RUN/ls-d-after2.txt" 2>&1 || true
"$CLI" ls -R "$RUN/e-after-phase2.img" > "$RUN/ls-e-after2.txt" 2>&1 || true
"$CLI" info "$RUN/d-after-phase2.img" > "$RUN/info-d-after2.txt" 2>&1 || true
"$CLI" info "$RUN/e-after-phase2.img" > "$RUN/info-e-after2.txt" 2>&1 || true

# ------------------------------------------------------------------ 8: the guest's own logs

for phase in in out; do
    if [[ $phase == in ]]; then logname=PH1; else logname=PH2; fi
    "$MCOPY" -n -i "$SYS_SPEC" "::/$logname.LOG" "$RUN/guest-$logname.log" 2>/dev/null || true
    "$MCOPY" -n -i "$SYS_SPEC" "::/startup-$phase.log" "$RUN/guest-startup-$phase.log" 2>/dev/null || true
done

for phase in in out; do
    if [[ $phase == in ]]; then glog=$RUN/guest-PH1.log; else glog=$RUN/guest-PH2.log; fi
    # The guest's own log file and cmd's redirected stdout carry the same lines; on this guest the
    # program's CreateFileW for its log file did not appear on disk at all, so fall back to the
    # redirect, which is the same transcript (and is what the driver trace agrees with).
    [[ -f $glog ]] || glog=$RUN/guest-startup-$phase.log
    if [[ -f $glog ]]; then
        fact "guest_summary_$phase" "$(grep -a -m1 '^SUMMARY ' "$glog" || echo missing)"
        fact "guest_done_$phase" "$(grep -a -m1 '^TORTURE-DONE ' "$glog" || echo missing)"
        fact "guest_files_ok_$phase" "$(grep -a -c '^FILE ok ' "$glog" || true)"
        fact "guest_files_fail_$phase" "$(grep -a -c '^FILE FAIL ' "$glog" || true)"
        fact "guest_seteof_warn_$phase" "$(grep -a -c '^FILE WARN ' "$glog" || true)"
        fact "guest_dir_fail_$phase" "$(grep -a -c '^DIR FAIL ' "$glog" || true)"
        n=0
        while IFS= read -r resolved; do
            n=$((n + 1))
            record "resolved_$n" "$resolved"
        done < <(grep -a '^RESOLVE ' "$glog" || true)
    else
        fact "guest_summary_$phase" "no-guest-log"
    fi
done

# **The guest's own verdict is part of the run's verdict.**  A phase that copies every file but fails
# the ordinary-program exercise writes `result=fail` in its completion line; before this check the run
# reported such a round as done and the failure lived only in a serial log.  A measurement whose own
# subject says it failed is a failed measurement.
guest_verdict=pass
for phase in in out; do
    line=$(awk -F'\t' -v k="guest_done_$phase" '$1==k{sub(/^[^\t]*\t/, ""); print; exit}' "$FACTS")
    case $line in
        # The probe writes `result=ok`; `pass` is accepted too so an older probe binary still counts.
        *result=ok*|*result=pass*) ;;
        *)
            guest_verdict=fail
            record "guest_verdict_$phase" "${line:-missing}"
            ;;
    esac
done
fact guest_verdict "$guest_verdict"

# ------------------------------------------------------------------ 9: the report

log "writing the report"
python3 - "$RUN" <<'PY'
import os, sys

run = sys.argv[1]
facts = {}
order = []
for line in open(os.path.join(run, "facts.tsv"), encoding="utf-8", errors="replace"):
    line = line.rstrip("\n")
    if not line or "\t" not in line:
        continue
    key, value = line.split("\t", 1)
    if key in facts:
        facts[key] += "\n" + value
    else:
        facts[key] = value
        order.append(key)

def get(key, default="?"):
    return facts.get(key, default)


def verdicts(tag):
    a = get("verify_%s-1" % tag)
    b = get("verify_%s-2" % tag)
    return "%s / %s" % (a, b)


def fsck_ok(tag):
    try:
        state = get("fsck_state_%s" % tag)
        not_ok = int(get("fsck_not_ok_%s" % tag, "999"))
        asserts = int(get("fsck_asserts_%s" % tag, "999"))
        wrong = int(get("fsck_wrong_ext_%s" % tag, "999"))
    except ValueError:
        return "unparsed"
    if state == "105" and not_ok == 0 and asserts == 0 and wrong == 0:
        return "state 105, every [FSCK] line [Ok..], no [ASSERT], no 'has wrong ext'"
    return ("state %s, not-ok lines %d, [ASSERT] %d, 'has wrong ext' %d"
            % (state, not_ok, asserts, wrong))

lines = []
add = lines.append
add("# Torture round: copy in, reboot, copy out, verify both ends")
add("")
add("Run `%s` on %s.  Driver built at commit `%s` from the working tree%s."
    % (get("run_id"), get("host"), get("commit"),
       "" if get("git_dirty", "0").startswith("0") else " (dirty: %s)" % get("git_dirty")))
add("")
add("| | |")
add("| --- | --- |")
add("| driver image | `F2FS.SYS`, %s bytes, sha256 `%s` |" % (get("driver_size"), get("driver_sha256")))
add("| guest probe | `TORTURE.EXE`, %s bytes, sha256 `%s` |" % (get("guest_size"), get("guest_sha256")))
add("| host reader | `f2fsnt` sha256 `%s` (%s) |" % (get("cli_sha256"), get("cli_version")))
add("| ReactOS image | `%s`, sha256 `%s` |" % (get("reactos_image"), get("reactos_sha256")))
add("| dataset | %s files, %s bytes (--big=%s, --many=%s) |"
    % (get("dataset_files"), get("dataset_bytes"), get("dataset_big"), get("dataset_many")))
add("| source ISO | %s bytes, sha256 `%s` |" % (get("iso_size"), get("iso_sha256")))
add("| volumes | partition LBA %s, %s sectors (%s bytes); pristine d `%s`, e `%s` |"
    % (get("partition_lba"), get("partition_sectors"),
       int(get("partition_sectors", "0")) * 512, get("d_pristine_sha256"), get("e_pristine_sha256")))
add("")
add("## The two halves")
add("")
add("| | copy in (64 KiB requests) | copy out (4 KiB requests) |")
add("| --- | --- | --- |")
add("| guest summary | %s | %s |" % (get("guest_summary_in"), get("guest_summary_out")))
add("| files ok / failed | %s / %s | %s / %s |"
    % (get("guest_files_ok_in"), get("guest_files_fail_in"),
       get("guest_files_ok_out"), get("guest_files_fail_out")))
add("| directory failures | %s | %s |" % (get("guest_dir_fail_in"), get("guest_dir_fail_out")))
add("| boot wall clock | %s s | %s s |" % (get("boot_seconds_in"), get("boot_seconds_out")))
add("| driver loaded | %s | %s |" % (get("driver_loaded_in"), get("driver_loaded_out")))
add("| clean shutdown | %s | %s |" % (get("clean_shutdown_in"), get("clean_shutdown_out")))
add("| assertions in serial | %s | %s |" % (get("assertions_in"), get("assertions_out")))
add("")
add("**The guest's own verdict (ordinary-program exercise): %s.**  A `fail` here means the copy itself"
    % get("guest_verdict"))
add("   succeeded and the probe found a filesystem behaviour that is not right; the per-stage rows are")
add("   in `guest-startup-in.log` and `guest-startup-out.log`.")
add("")
add("## Verdicts")
add("")
add("| volume | verify.py --image, twice | f2fsnt check, twice | fsck.f2fs -f |")
add("| --- | --- | --- | --- |")
add("| D: after phase 1 (copy in) | %s | %s | — (see D after phase 2) |" % (
    verdicts("d-after1"), "%s / %s" % (get("check_d-after1-1"), get("check_d-after1-2"))))
add("| E: after phase 2 (copy out) | %s | %s | %s |" % (
    verdicts("e-after2"), "%s / %s" % (get("check_e-after2-1"), get("check_e-after2-2")),
    fsck_ok("e-after2")))
add("| D: after phase 2 (after the reboot) | %s | %s | %s |" % (
    verdicts("d-after2"), "%s / %s" % (get("check_d-after2-1"), get("check_d-after2-2")),
    fsck_ok("d-after2")))
add("| pristine mkfs volume (control) | — | — | %s |" % fsck_ok("pristine"))
add("")
add("The pristine control is expected to read **185** with `Corrupted valid nat_bits`: `mkfs.f2fs`")
add("alone is not a clean control on this toolchain; the driver clearing `CP_NAT_BITS_FLAG` is what")
add("makes 105 reachable.  The run's criterion is 105 on the two volumes the guest wrote.")
add("")
add("`E:` after phase 1 held **%s** entries, which is the control that phase 2 is what fills it."
    % get("e_after1_files"))
add("")
add("## What changed, byte for byte")
add("")
add("| | before | after phase 1 | after phase 2 |")
add("| --- | --- | --- | --- |")
add("| `d.img` sha256 | `%s` | `%s` | `%s` |" % (get("d_pristine_sha256"), get("d_disk_after1_sha256"), get("d_disk_after2_sha256")))
add("| `e.img` sha256 | `%s` | `%s` | `%s` |" % (get("e_pristine_sha256"), get("e_disk_after1_sha256"), get("e_disk_after2_sha256")))
add("| extracted D: | `%s` | `%s` | `%s` |" % (get("d_pristine_sha256"), get("d_after1_sha256"), get("d_after2_sha256")))
add("| extracted E: | — | `%s` | `%s` |" % (get("e_after1_sha256"), get("e_after2_sha256")))
add("")
add("Every extraction was `cmp`-checked against its disk's partition range: D after phase 1 %s,"
    " E after phase 1 %s, D after phase 2 %s, E after phase 2 %s."
    % (get("extract_identical_d-after-phase1.img"), get("extract_identical_e-after-phase1.img"),
       get("extract_identical_d-after-phase2.img"), get("extract_identical_e-after-phase2.img")))
add("")
add("`fsck.f2fs` rewrote its input: pristine %s, D after phase 2 %s, E after phase 2 %s"
    " (a changed hash after fsck means it repaired something; an unchanged one does not mean it"
    " did not run)."
    % (get("fsck_input_changed_pristine"), get("fsck_input_changed_d-after2"),
       get("fsck_input_changed_e-after2")))
add("")
add("## Guest resolution")
add("")
for key in order:
    if key.startswith("resolved_"):
        add("* `%s`" % get(key))
add("")
add("## Artefacts")
add("")
for name in sorted(os.listdir(run)):
    path = os.path.join(run, name)
    if os.path.isdir(path):
        add("* `%s/`" % name)
    elif name != "README.md":
        add("* `%s` (%d bytes)" % (name, os.path.getsize(path)))
add("")
add("## Honest limits")
add("")
add("* One kernel only: ReactOS 0.4.16-i386 on QEMU/KVM.  Nothing here says a Windows kernel does")
add("  the same.")
add("* The read-only source is ISO9660/Joliet, which cannot carry this dataset's names (a 255-byte")
add("  name does not fit in a directory record at all).  The CD carries short data names plus")
add("  `index.txt`, the name authority written on the host from the manifest; the copy-in walk")
add("  translates each file through it.  The copy-out walk needs no translation.")
add("* The completion line is the guest's own (`TORTURE-DONE token=...`), found by scanning the raw")
add("  system disk; the guest wrote its log with `FlushFileBuffers` after every line, so the marker")
add("  appearing means the line was durable.")
add("* **The disk images are deleted once their digests are recorded** (they are in `hashes.txt` and")
add("  `facts.tsv`): one run is 4.8 GB of raw images, and a few interrupted rounds filled the host's")
add("  disk, which made the next round fail with `dd: No space left on device`.  The text evidence --")
add("  serial logs, guest logs, facts, verify/fsck output and every hash -- is kept.")
add("")
open(os.path.join(run, "README.md"), "w", encoding="utf-8").write("\n".join(lines) + "\n")
print("\n".join(lines[:40]))
PY

( cd "$RUN" && find . -maxdepth 1 -type f ! -name hashes.txt -printf '%P\0' | sort -z | xargs -0 sha256sum > hashes.txt )
# **Bound the run's footprint.**  4.8 GB per run is the raw system disk plus the two volumes extracted
# twice; keeping a handful of rounds filled the host (measured: `dd: IO error: No space left on device`
# on the next round).  The hashes above are the record; the bytes are reproducible from the inputs.
rm -f "$RUN"/sys.img "$RUN"/media/d.img "$RUN"/media/e.img "$RUN"/media/src.iso \
      "$RUN"/*-after-phase*.img "$RUN"/*-pristine.img "$RUN"/fsck-*.img
log "done: $RUN (README.md, hashes.txt; disk images removed after hashing)"
say
say "verdicts:"
grep -E '^(verify_|check_|fsck_state_|fsck_not_ok_|fsck_asserts_|fsck_wrong_ext_|completed_|driver_loaded_|clean_shutdown_|assertions_|guest_files_)' "$FACTS" | sed 's/^/  /'
[[ $guest_verdict == pass ]] || {
    say "run: the guest's own verdict is FAIL; the round is not a pass"
    exit 1
}
