#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 11 (Phase 2, HIGH): a config written by a **human** names a path in the wrong case, and the
# volume still boots.
#
# freeldr.ini is meant to be edited by people, like boot.ini and grub.cfg, so both the file and every path
# inside it are typed by hand.  The person doing it is usually on the NT side, where our driver folds case
# for them -- so `\payload.bin` looks correct while the volume holds `PAYLOAD.BIN`, and a reader that only
# matches exactly turns a one-line edit into a machine that will not boot.
#
# Fixture: the payload is stored as `PAYLOAD.BIN`; the ini asks for `\payload.bin`.  The only way this
# boots is if the reader folds -- and it must fold per component, not the whole path at once.
#
# Asserted:
#   * `E2E:F2FS:PAYLOAD:ALIVE` and `...:CHECKSUM:OK` (hard) -- the bytes that ran are the payload's, so
#     the fold found the *right* file and not merely *a* file;
#   * `f2fs: case-folded` (soft) -- the reader says it folded, which distinguishes "it worked" from "the
#     name happened to match".
#
# The companion property, that an exact match beats a folded one when both exist, needs two files with
# colliding names and is journey 16 rather than a second boot here.

JOURNEY_PAYLOAD_KERNEL_BYTES=786432
JOURNEY_TITLE="A config naming \\payload.bin boots a volume holding PAYLOAD.BIN"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=90
JOURNEY_PAYLOAD_PART="f2fs"
JOURNEY_PART2_SECTORS=131072
E2E_MARKER_ALIVE=${E2E_MARKER_ALIVE:-'E2E:F2FS:PAYLOAD:ALIVE'}
E2E_MARKER_CHECKSUM=${E2E_MARKER_CHECKSUM:-'E2E:F2FS:PAYLOAD:CHECKSUM:OK'}
E2E_MARKER_CHECKSUM_FAIL=${E2E_MARKER_CHECKSUM_FAIL:-'E2E:F2FS:PAYLOAD:CHECKSUM:FAIL'}
JOURNEY_DONE=$E2E_MARKER_CHECKSUM
JOURNEY_EXPECT=("$E2E_MARKER_ALIVE" "$E2E_MARKER_CHECKSUM")
JOURNEY_FORBID=("$E2E_MARKER_CHECKSUM_FAIL")
JOURNEY_EXPECT_SOFT=('f2fs: case-folded' 'F2FS: mounted device 0')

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
    local payload
    payload=$(e2e_linux_probe_payload "$JOURNEY_PAYLOAD_KERNEL_BYTES") || return 1

    # The human-typed config: `\payload.bin` here, `PAYLOAD.BIN` on the volume.  Note the ini itself is
    # FREELDR.INI on the FAT partition -- it is named in lower case here because FreeLoader's own FAT
    # driver resolves it, which is a different code path and not what this journey tests.
    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E mixed-case config
MinimalUI=Yes

[Operating Systems]
E2E="Human-typed path, wrong case"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\payload.bin
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume"
    # Stored upper case: this is what the installer would have written.
    cp "$payload" "$work/volume/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2ECASE || return 1
    return 0
}
