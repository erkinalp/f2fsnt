#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 17 (Phase 2, MEDIUM): the loader boots a payload that is stored **inline in the inode**.
#
# Journey 15 covers subdirectories and per-component folding but cannot cover inline data: its probe is
# 768 KiB and f2fs's inline area holds about 3.5 KiB.  The only bootable artifact small enough is a
# 512-byte volume-boot-record image, which `BootType=BootSector` reads exactly (it reads 512 bytes and
# nothing more), and whose `BootSectorFile` is resolved on `BootPath` -- which journey 01 already proves
# against a FAT partition.
#
# So this journey is the smallest possible one and it tests a path nothing else on the boot side does:
# the reader reading a file's content out of the inode's `i_addr` area rather than from a data block.
# An installer that streamed every file into blocks would make this unreachable, which is why
# `populate` now creates small files with their content.

JOURNEY_TITLE="A 512-byte payload stored inline in the inode boots (inline-data read)"
JOURNEY_RISK="MEDIUM"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=90
JOURNEY_PAYLOAD_PART="f2fs"
JOURNEY_PART2_SECTORS=131072
# Assigned, not defaulted: the f2fs journeys export E2E_MARKER_ALIVE with the *f2fs* payload's marker, so
# `${E2E_MARKER_ALIVE:-...}` inherits it and this journey greps for a string its payload never prints.  It
# passed alone and failed in `all` -- the same isolation bug that journey 02 exists to catch.
E2E_MARKER_ALIVE='E2E:PAYLOAD:ALIVE'
JOURNEY_DONE=$E2E_MARKER_ALIVE
JOURNEY_EXPECT=("$E2E_MARKER_ALIVE")
JOURNEY_FORBID=()
JOURNEY_EXPECT_SOFT=('F2FS: mounted device 0')

journey_prereq() {
    local bootfiles=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    if [[ -z "${BOOT_FILES_ARG:-}" ]]; then
        printf 'needs --boot-files with a FreeLoader build that has the f2fs driver (the default reference build has none)'
        return 1
    fi
    local freeldr rosload
    if ! freeldr=$(e2e_find_file "$bootfiles" FREELDR.SYS) ||
       ! rosload=$(e2e_find_file "$bootfiles" ROSLOAD.EXE); then
        printf '%s needs both FREELDR.SYS and ROSLOAD.EXE from one build (rosload imports freeldr.sys)' "$bootfiles"
        return 1
    fi
    if ! e2e_freeldr_has_f2fs "$freeldr"; then
        printf '%s carries no f2fs driver (no F2FS: trace strings and no mount line)' "$freeldr"
        return 1
    fi
}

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
TitleText=E2E inline payload
MinimalUI=Yes

[Operating Systems]
E2E="512-byte payload, inline in the inode"

[E2E]
BootType=BootSector
BootPath=multi(0)disk(0)rdisk(0)partition(2)
BootSectorFile=\SECT.BIN
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume"
    # 512 bytes: inside f2fs's inline area, so the installer stores it in the inode.
    cp "$payload_bin" "$work/volume/SECT.BIN" || return 1
    local size
    size=$(stat -c %s "$work/volume/SECT.BIN")
    if (( size != 512 )); then
        printf '[e2e] error: the sector payload is %s bytes, expected 512\n' "$size" >&2
        return 1
    fi
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2EINL || return 1
    return 0
}
