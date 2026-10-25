#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 09 (Phase 2, HIGH): FreeLoader reads a whole file off an f2fs volume and enters it.
#
# This is the project's central claim, and it is the smaller sibling of journey 10: same volume,
# same boot path, same assertions, but a payload under the loader's current 1 MiB relocation
# limit (see journey 10's header for the measurement).  Splitting them is deliberate -- with one
# journey a size limit in the loader would look like an f2fs reader bug, and neither would ever
# be green.
#
# What it asserts, and why each part is needed:
#
#   * `F2FS: '\PAYLOAD.BIN' ino N, size N` (soft) -- the *reader* says it resolved the name and
#     its inode on the f2fs volume, i.e. the mount and the dentry path worked.
#   * `E2E:F2FS:PAYLOAD:ALIVE` (hard) -- control arrived in a payload whose bytes exist only on
#     that volume.  Loader progress output cannot produce this.
#   * `E2E:F2FS:PAYLOAD:CHECKSUM:OK` (hard) -- the payload folded every dword of the image with
#     its own address and compared against a value baked in at build time, so a reader that
#     returns the right bytes for the first clusters and garbage later cannot pass.
#
# The payload is generated (payloads/linux-probe.py); pass --payload-image to use a payload from
# another workstream instead, in which case its own markers are what this journey greps for.

# 768 KiB: a whole-file read that is a multiple of the loader's 128 KiB chunk, and safely under
# the 1 MiB where the loader's own relocation starts overwriting rosload.exe.
JOURNEY_PAYLOAD_KERNEL_BYTES=786432
JOURNEY_TITLE="FreeLoader reads a whole file from f2fs and enters it"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=90
JOURNEY_PAYLOAD_PART="f2fs"
JOURNEY_PART2_SECTORS=131072            # 64 MiB, the size the f2fs volume is built at
# A payload from another workstream will use its own marker strings; override them here rather
# than editing this file.  The generated probe prints exactly these.
E2E_MARKER_ALIVE=${E2E_MARKER_ALIVE:-'E2E:F2FS:PAYLOAD:ALIVE'}
E2E_MARKER_CHECKSUM=${E2E_MARKER_CHECKSUM:-'E2E:F2FS:PAYLOAD:CHECKSUM:OK'}
E2E_MARKER_CHECKSUM_FAIL=${E2E_MARKER_CHECKSUM_FAIL:-'E2E:F2FS:PAYLOAD:CHECKSUM:FAIL'}
JOURNEY_DONE=$E2E_MARKER_CHECKSUM
JOURNEY_EXPECT=(
    "$E2E_MARKER_ALIVE"
    "$E2E_MARKER_CHECKSUM"
)
JOURNEY_FORBID=("$E2E_MARKER_CHECKSUM_FAIL")
# Reader-side evidence.  These are TRACE lines of a debug build, so they are recorded only.
JOURNEY_EXPECT_SOFT=(
    "F2FS: '\\\\PAYLOAD\\.BIN' ino"
    'F2FS: read 131072 bytes'
)

# The f2fs driver lives in freeldr.sys (rosload.exe imports the fs functions from it), so that
# is the file to look at when deciding whether a supplied build can read f2fs at all.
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
    if ! strings -a "$freeldr" | grep -q 'F2FS:'; then
        printf '%s carries no f2fs driver (no "F2FS:" trace strings); rebuild with lib/fs/f2fs.c in FREELDR_BOOTLIB_SOURCE' "$freeldr"
        return 1
    fi
    : "$rosload"
    command -v mkfs.f2fs >/dev/null || { printf 'mkfs.f2fs not found'; return 1; }
    command -v sload.f2fs >/dev/null || { printf 'sload.f2fs not found'; return 1; }
    return 0
}

journey_build() {
    local work=$1
    local payload

    if [[ -n "${E2E_PAYLOAD_IMAGE:-}" ]]; then
        [[ -f "$E2E_PAYLOAD_IMAGE" ]] || {
            printf '[e2e]   error: --payload-image %s is not a file\n' "$E2E_PAYLOAD_IMAGE" >&2
            return 1
        }
        payload=$E2E_PAYLOAD_IMAGE
    else
        payload=$(e2e_linux_probe_payload "$JOURNEY_PAYLOAD_KERNEL_BYTES") || return 1
    fi

    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E f2fs payload
MinimalUI=Yes

[Operating Systems]
E2E="E2E payload on f2fs"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI

    # BootType=Linux is used because it is the only boot type here that reads a whole file
    # (BootSectorFile reads exactly 512 bytes); freeldr.ini's Kernel= names the file on
    # partition 2, and the loader reads it in 128 KiB chunks into 0x100000.
    rm -rf "$work/volume" && mkdir -p "$work/volume"
    cp "$payload" "$work/volume/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2EF2FS || return 1
    cp "$payload" "$work/PAYLOAD.source"
    return 0
}
