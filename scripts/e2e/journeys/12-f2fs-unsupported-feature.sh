#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 12 (Phase 2, HIGH, negative): a volume with a feature bit the loader cannot honour is **refused
# by name**, and the machine does not hang.
#
# This is the contract's "it never breaks silently" clause (docs/freeldr-f2fs.md): the person reading the
# message is in recovery deciding which file to replace, so "unsupported feature bits 0x00000400 (loader
# 1.3), use a newer boot loader" is recoverable and a hang is not.
#
# The fixture is a volume that *would* boot -- populated, valid, otherwise identical to journey 09 -- with
# one unsupported bit set in the superblock's feature word.  So the refusal cannot be a side effect of
# something else being wrong.
#
# Asserted:
#   * a refusal naming the feature (`f2fs: unsupported feature`) -- the loader says why;
#   * the payload NEVER runs (JOURNEY_FORBID) -- refusing means refusing, not "boot anyway and hope";
#   * no hang: the harness's timeout is the assertion for that, and a timeout is a failure, not a pass.

JOURNEY_PAYLOAD_KERNEL_BYTES=786432
JOURNEY_TITLE="A volume with an unsupported feature bit is refused by name, and does not hang"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=60
JOURNEY_PAYLOAD_PART="f2fs"
JOURNEY_PART2_SECTORS=131072
E2E_MARKER_ALIVE=${E2E_MARKER_ALIVE:-'E2E:F2FS:PAYLOAD:ALIVE'}
E2E_MARKER_CHECKSUM=${E2E_MARKER_CHECKSUM:-'E2E:F2FS:PAYLOAD:CHECKSUM:OK'}
JOURNEY_DONE='f2fs: unsupported feature'
JOURNEY_EXPECT=('f2fs: unsupported feature')
JOURNEY_FORBID=("$E2E_MARKER_ALIVE" "$E2E_MARKER_CHECKSUM")
JOURNEY_EXPECT_SOFT=('F2FS: probe device 0')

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
    if ! strings -a "$freeldr" | grep -q 'F2FS:'; then
        printf '%s has no serial diagnostics (a release build compiles them all out); this journey asserts on them, so run it with a debug loader' "$freeldr"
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
TitleText=E2E unsupported feature
MinimalUI=Yes

[Operating Systems]
E2E="A volume the loader must refuse"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume"
    cp "$payload" "$work/volume/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2EFEAT || return 1

    # Set F2FS_FEATURE_VERITY (0x400) in the superblock's feature word.  Nothing else changes: the volume
    # is still a valid, populated f2fs volume, so the only reason to refuse it is the bit.
    python3 - "$work/payload.img" <<'PATCH'
import struct, sys
path = sys.argv[1]
with open(path, "r+b") as f:
    f.seek(1024); sb = bytearray(f.read(4096))
    if struct.unpack_from("<I", sb, 0)[0] != 0xF2F52010:
        sys.exit("no f2fs superblock magic at 1024")
    # 0x884, confirmed against the Rust oracle: `f2fsnt info` reports features 0x400 when this offset
    # is patched, and reports none when 0x6C (uuid) is patched instead.  0x6C was my first guess and it
    # silently corrupted the uuid, so the journey was testing nothing.
    feature = struct.unpack_from("<I", sb, 0x884)[0]
    struct.pack_into("<I", sb, 0x884, feature | 0x00000400)   # F2FS_FEATURE_VERITY
    f.seek(1024); f.write(sb)
    # SB checksums are only present when F2FS_FEATURE_SB_CHKSUM is set; report if that changes.
    if feature & 0x00000800:
        sys.exit("volume has SB_CHKSUM; setting a feature bit would need the checksum recomputed")
print("feature word 0x%08x -> 0x%08x (VERITY set)" % (feature, feature | 0x400))
PATCH
    return $?
}
