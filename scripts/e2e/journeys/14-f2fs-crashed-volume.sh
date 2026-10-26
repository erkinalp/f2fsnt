#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 14 (Phase 2, HIGH): a volume left **dirty** by a crash still boots.
#
# The OS driver marks a volume dirty on mount and clean on shutdown (that is what gives the flag meaning),
# so a power cut leaves `CP_UMOUNT_FLAG` clear and the counters possibly stale.  The boot-stage reader
# deliberately consults none of that: it reads the superblock, the checkpoint, the NAT journal, NAT,
# dentries and data, and never asks whether the volume is "clean".  This journey is what makes that
# deliberate choice a tested property rather than a comment.
#
# Fixture: a normal populated volume whose *both* checkpoint packs have `CP_UMOUNT_FLAG` cleared and their
# checksums recomputed.  Both packs, because the reader takes the higher `checkpoint_ver` and either could
# be the newer one.
#
# If this journey ever fails while 09 passes, the reader has started trusting a counter -- which is exactly
# what the contract in docs/freeldr-f2fs.md forbids.

JOURNEY_PAYLOAD_KERNEL_BYTES=786432
JOURNEY_TITLE="A crashed (dirty) volume still boots, because the loader needs no counters"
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
JOURNEY_EXPECT_SOFT=('F2FS: mounted device 0' 'F2FS: read 131072 bytes')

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
TitleText=E2E crashed f2fs
MinimalUI=Yes

[Operating Systems]
E2E="Payload on a crashed volume"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume"
    cp "$payload" "$work/volume/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume_via_installer "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2ECRASH || return 1

    # Clear CP_UMOUNT_FLAG in both packs and recompute each pack's checksum, so the volume reads as one a
    # crash left behind: consistent data, a dirty flag.  The checksum must be fixed or the pack is simply
    # invalid and the reader would fall back to the other one, testing nothing.
    python3 - "$work/payload.img" <<'PATCH'
import struct, sys
def crc(seed, data):
    c = seed
    for b in data:
        c ^= b
        for _ in range(8):
            c = (c >> 1) ^ (0xEDB88320 if c & 1 else 0)
    return c & 0xFFFFFFFF
path = sys.argv[1]
with open(path, "rb") as f:
    f.seek(1024); sb = f.read(4096)
cp = struct.unpack_from("<I", sb, 0x4C)[0]
bps = 1 << struct.unpack_from("<I", sb, 0x14)[0]
patched = 0
for pack in (cp, cp + bps):
    with open(path, "r+b") as f:
        f.seek(pack * 4096); blk = bytearray(f.read(4096))
        if blk[0:8] == b"\0" * 8:
            continue                      # an all-zero pack is a candidate, not a checkpoint
        flags = struct.unpack_from("<I", blk, 0x84)[0]
        struct.pack_into("<I", blk, 0x84, flags & ~1)          # CP_UMOUNT_FLAG = 0x1
        off = struct.unpack_from("<I", blk, 0xA4)[0]
        if not 4 <= off <= 4092:
            sys.exit("bad checksum_offset %d in pack at LBA %d" % (off, pack))
        struct.pack_into("<I", blk, off, crc(0xF2F52010, blk[:off]))
        f.seek(pack * 4096); f.write(blk)
        patched += 1
if patched != 2:
    sys.exit("expected to patch two checkpoint packs, patched %d" % patched)
print("patched %d checkpoint packs: CP_UMOUNT_FLAG cleared, checksums recomputed" % patched)
PATCH
    return $?
}
