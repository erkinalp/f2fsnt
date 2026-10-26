#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 15 (Phase 2, LOW): a payload in a **subdirectory**, named in the wrong case, still boots.
#
# Two properties at once, both about the path rather than the bytes:
#   * the dentry walk descends into a real directory (a root-level lookup is a single hash probe; a
#     nested one has to resolve each component and then start again inside the child);
#   * the fold is applied **per component**, not once to the whole path -- `\boot\payload.bin` must find
#     `\BOOT\PAYLOAD.BIN` by folding `boot` and `payload.bin` separately.  A reader that folds only the
#     last component, or only the first, passes a flat test and fails this one.
#
# What this journey does NOT cover, said plainly rather than implied: **inline data**.  The probe payload
# is 768 KiB, far past the ~3.5 KiB that fits in an inode, so nothing here exercises an inline-data read.
# That path is covered by the boot reader's own fixture tests (63 checks, including an inline-directory
# image built for the purpose), not by a boot -- and the reason is honest: making a *bootable* payload
# small enough to be inline is not possible without a different payload format.

JOURNEY_PAYLOAD_KERNEL_BYTES=786432
JOURNEY_TITLE="A payload under \\BOOT, named \\boot\\payload.bin, boots (per-component fold)"
JOURNEY_RISK="LOW"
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
# One message, not two, and that is measured rather than assumed: the reader reports the component whose
# lookup *fails* exact-match and is then folded -- here the file -- while the parent directory's fold is
# silent.  Asserting two would have failed on a correct reader.  The parent half is covered by the boot
# itself: the volume holds \BOOT, the config asks for \boot, and nothing else could resolve it.
JOURNEY_EXPECT_SOFT=('f2fs: case-folded "payload.bin"')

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

    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E nested mixed-case
MinimalUI=Yes

[Operating Systems]
E2E="Nested path, wrong case"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\boot\payload.bin
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume/BOOT"
    cp "$payload" "$work/volume/BOOT/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2ENEST || return 1
    return 0
}
