#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 02 (Phase 1, MEDIUM): the harness can go red, and only for the right reason.
#
# A harness only ever seen green is not evidence.  This journey breaks exactly one thing -- the
# payload file named by freeldr.ini does not exist on partition 2 -- and passes only if all
# three hold:
#
#   1. the loader demonstrably *reached* the payload partition (so the red run is about the
#      payload, not about a broken boot: a broken boot would fail this journey),
#   2. the payload's marker never appeared, and
#   3. the harness itself failed the run.
#
# FreeLoader reports a missing file with a VGA message box and no TRACE, so there is no serial
# signature to grep for: the run simply stops.  That is why this journey asserts on the absence
# of the marker plus the reached-stage markers, with a short deadline -- and why journey 01
# must stay green for it to mean anything.

JOURNEY_TITLE="Harness detects a payload that never runs"
JOURNEY_RISK="MEDIUM"
JOURNEY_PHASE="1"
JOURNEY_TIMEOUT=8
JOURNEY_PAYLOAD_PART="fat"
JOURNEY_PART2_SECTORS=32768
JOURNEY_EXPECT_HARNESS_FAILURE=1
# Reached-stage evidence: the boot manager declared partition(2) as the payload volume, and the
# mount probe dumped *that* volume's boot sector (its OEM name is the payload label).
JOURNEY_EXPECT=(
    'BootPath=multi\(0\)disk\(0\)rdisk\(0\)partition\(2\)'
    'OemName: E2EPAYLO'
)
JOURNEY_MUST_NOT_APPEAR=('E2E:PAYLOAD:ALIVE')
JOURNEY_IGNORE_GLOBAL_FORBID=1

journey_build() {
    local work=$1
    local payload_bin
    payload_bin=$(e2e_probe_payload) || return 1

    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E boot harness (negative)
MinimalUI=Yes

[Operating Systems]
E2E="E2E missing payload probe"

[E2E]
BootType=BootSector
BootPath=multi(0)disk(0)rdisk(0)partition(2)
BootSectorFile=\NOPE.BIN
INI

    # A valid, mountable payload volume that simply does not contain the named file: the
    # failure under test is the lookup, not the volume.
    python3 "$DISKIMG" fat-mk \
        --out "$work/payload.img" \
        --size-mib 16 \
        --hidden "${E2E_PART2_START_SECTORS:?}" \
        --label E2EPAYLOAD \
        --add "$payload_bin:/OTHER.BIN" >"$work/payload.img.log" 2>&1 || {
            cat "$work/payload.img.log"
            printf '[e2e]   error: could not build the payload partition\n' >&2
            return 1
        }
    cat "$work/payload.img.log"
    # Guard the guard: if /NOPE.BIN existed, this journey would be asserting a working boot.
    if python3 "$DISKIMG" fat-stat "$work/payload.img" /NOPE.BIN >/dev/null 2>&1; then
        printf '[e2e]   error: /NOPE.BIN unexpectedly exists on the payload volume\n' >&2
        return 1
    fi
    return 0
}

# This journey's assertions are serial markers (the harness must go red because the payload never ran), and a
# release loader compiles every serial diagnostic out -- so it needs a debug build, and says so rather than
# failing for the wrong reason.
journey_prereq() {
    local bootfiles=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    local freeldr
    freeldr=$(e2e_find_file "$bootfiles" FREELDR.SYS) || return 1
    if ! strings -a "$freeldr" | grep -q 'F2FS:'; then
        printf '%s has no serial diagnostics (a release build compiles them all out); this journey asserts on them, so run it with a debug loader' "$freeldr"
        return 1
    fi
}
