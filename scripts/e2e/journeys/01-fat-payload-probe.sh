#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 01 (Phase 1, HIGH): the harness itself.
#
# Claim under test: FreeLoader, booted by the BIOS from the FAT boot partition, opens a file
# on the *second* partition, reads it, and transfers control to it -- and the harness can
# tell the difference between that and "the loader merely started".
#
# Why the payload is a 512-byte boot sector rather than a kernel: FreeLoader's
# BootType=BootSector with BootSectorFile= is the only boot path that reads a *file* and
# jumps to it without also demanding an NT registry hive (BootType=Windows2003 loads the
# SYSTEM hive and bails out when it is missing -- see winldr.c WinLdrInitSystemHive).  Using
# it keeps this journey about the harness: the loader files are the unmodified reference
# FreeLoader, and only the payload is synthetic.  The payload announces itself on COM1, so
# a pass cannot be produced by loader progress messages alone.
#
# This is the fixture that gets re-pointed at f2fs in Phase 2: partition 2 becomes an f2fs
# volume holding the real payload, and the assertion stays "control arrived in the payload".

JOURNEY_TITLE="FreeLoader reads a file from partition 2 (FAT) and jumps to it"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="1"
JOURNEY_TIMEOUT=60
JOURNEY_PAYLOAD_PART="fat"
JOURNEY_PART2_SECTORS=32768            # 16 MiB payload partition
JOURNEY_DONE='E2E:PAYLOAD:ALIVE'
JOURNEY_EXPECT=(
    'E2E:PAYLOAD:ALIVE'
    'E2E:PAYLOAD:END'
)
# Recorded only: these are TRACE lines of the reference (debug) FreeLoader.  A release build
# emits none, so they must never decide a verdict.
JOURNEY_EXPECT_SOFT=(
    'Loading second stage loader'
    'FsRegisterDevice\(multi\(0\)disk\(0\)rdisk\(0\)partition\(2\)\)'
    'BootPath=multi\(0\)disk\(0\)rdisk\(0\)partition\(2\)'
    'OemName: E2EPAYLO'
)

journey_build() {
    local work=$1
    local payload_bin
    payload_bin=$(e2e_probe_payload) || return 1

    # freeldr.ini: the boot partition is where the loader lives; the *payload* is on
    # partition 2.  TimeOut=1 makes the menu deterministic (no keyboard input, no sleeping).
    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E boot harness
MinimalUI=Yes

[Operating Systems]
E2E="E2E payload probe on partition 2"

[E2E]
BootType=BootSector
BootPath=multi(0)disk(0)rdisk(0)partition(2)
BootSectorFile=\PAYLOAD.BIN
INI

    python3 "$DISKIMG" fat-mk \
        --out "$work/payload.img" \
        --size-mib 16 \
        --hidden "${E2E_PART2_START_SECTORS:?}" \
        --label E2EPAYLOAD \
        --add "$payload_bin:/PAYLOAD.BIN" >"$work/payload.img.log" 2>&1 || {
            cat "$work/payload.img.log"
            printf '[e2e]   error: could not build the payload FAT partition\n' >&2
            return 1
        }
    cat "$work/payload.img.log"
    python3 "$DISKIMG" fat-stat "$work/payload.img" /PAYLOAD.BIN >/dev/null || {
        printf '[e2e]   error: payload partition does not contain /PAYLOAD.BIN\n' >&2
        return 1
    }
    return 0
}
