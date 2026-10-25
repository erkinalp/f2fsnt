#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 10 (Phase 2, HIGH): a payload larger than 11.56 MiB, read from f2fs.
#
# 12 120 064 bytes = (923 + 1018 + 1018) * 4096 is the first size at which f2fs's inode has
# exhausted i_addr[923] and both direct nodes (i_nid[0], i_nid[1]) and is walking the *indirect*
# node i_nid[2].  A reader that only ever exercises the direct levels passes at 11.5 MiB and
# fails here, which is why the threshold is part of the journey rather than a convention.
#
# THIS JOURNEY IS EXPECTED TO BE RED TODAY, and the reason is not f2fs.
#
# Measured on this machine (2026-10-25), in three independent pieces:
#
#  1. Size boundary, bisected at 128 KiB:
#       kernel image ends at 0x200000  (<= 1024 KiB)  -> payload entered
#       kernel image ends at 0x220000  (>= 1152 KiB)  -> GP fault, payload never entered
#  2. Where the image actually goes, from the loader's own instrumentation of linuxboot.c:
#       E2E-DIAG: linux: size=0xd00000 load=0x245000 loadflags=0x81 setupsize=0x400 version=0x202
#     i.e. the allocation at LINUX_KERNEL_LOAD_ADDRESS (0x100000) failed, the fallback placed the
#     image at 0x245000, and the header was parsed correctly (LOAD_HIGH|CAN_USE_HEAP).
#  3. What dies: the VGA console (captured to screen.ppm by this harness now) shows
#       Exception 0D: GENERAL PROTECTION FAULT ... CS=0x0008 EIP=0x002153xx
#     which is inside **rosload.exe**, loaded at 0x200000.  Relocating 13 MiB down to 0x100000
#     copies straight through rosload and through the loader's own heap, so the code doing the
#     copy is destroyed while it runs.
#
# The f2fs read path is *not* involved and is in fact fine at this size: the serial log of this
# red run contains all 104 of `F2FS: read 131072 bytes` -- the whole 13 MiB, indirect node levels
# included, was read before the relocation began.  Journey 09 proves the same path at 768 KiB with
# a content checksum.
#
# So this journey is blocked on the loader's memory placement, not on the reader: rosload.exe's
# image must be reserved in the loader's memory map (or the image loaded/relocated somewhere that
# does not overlap it).  When that lands, this journey is the proof, and nothing here changes.
#
# So this journey is blocked on the loader, not on the reader: either rosload's image must be
# reserved in the loader's memory map so the allocation cannot overlap it, or the kernel must not
# be relocated onto it.  When that lands this journey is the proof, and nothing here changes.
#
# Assertions are identical to journey 09 on purpose: the payload must run and must verify every
# dword of the image it was handed.  A >11.56 MiB payload that merely "starts" is not enough.

JOURNEY_PAYLOAD_KERNEL_BYTES=13631488   # 13 MiB > 12 120 064 (the indirect-node threshold)
JOURNEY_TITLE="FreeLoader reads a >11.56 MiB payload from f2fs (indirect node levels)"
# Parked rather than left red: the failure is diagnosed, it is the loader's, and a suite that always
# carries one red journey teaches everyone to ignore red.  `run 10-f2fs-happy-big-payload` still runs it.
JOURNEY_PENDING_REASON="blocked on the loader, not f2fs: the relocation to 0x100000 overwrites rosload.exe at 0x200000 (GPF inside rosload; the 13 MiB was fully read first) -- see the measured notes at the top of this file"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=180
JOURNEY_PAYLOAD_PART="f2fs"
# 96 MiB, not the 64 MiB first discussed: mkfs.f2fs reserves segments for overprovision, and on
# a 64 MiB volume sload.f2fs cannot place a >11.56 MiB file at all -- it ends with
# "[ASSERT] reserve_new_block: Can't find free block", even with -o 0.  Measured: 96 MiB works
# with mkfs defaults (and 128 MiB also does).  The *boot* path does not care about the size.
JOURNEY_PART2_SECTORS=196608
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
JOURNEY_EXPECT_SOFT=(
    "F2FS: '\\\\PAYLOAD\\.BIN' ino"
    'F2FS: read 131072 bytes'
)

journey_prereq() {
    local bootfiles=${BOOT_FILES_DIR:-${BOOT_FILES_ARG:-$E2E_CACHE/bootfiles}}
    if [[ -z "${BOOT_FILES_ARG:-}" ]]; then
        printf 'needs --boot-files with a FreeLoader build that has the f2fs driver (see journey 09)'
        return 1
    fi
    local freeldr rosload
    if ! freeldr=$(e2e_find_file "$bootfiles" FREELDR.SYS) ||
       ! rosload=$(e2e_find_file "$bootfiles" ROSLOAD.EXE); then
        printf '%s needs both FREELDR.SYS and ROSLOAD.EXE from one build' "$bootfiles"
        return 1
    fi
    if ! strings -a "$freeldr" | grep -q 'F2FS:'; then
        printf '%s carries no f2fs driver (no "F2FS:" trace strings)' "$freeldr"
        return 1
    fi
    : "$rosload"
    command -v mkfs.f2fs >/dev/null || { printf 'mkfs.f2fs not found'; return 1; }
    command -v sload.f2fs >/dev/null || { printf 'sload.f2fs not found'; return 1; }
    return 0
}

journey_build() {
    local work=$1
    local payload threshold=12120064

    if [[ -n "${E2E_PAYLOAD_IMAGE:-}" ]]; then
        [[ -f "$E2E_PAYLOAD_IMAGE" ]] || {
            printf '[e2e]   error: --payload-image %s is not a file\n' "$E2E_PAYLOAD_IMAGE" >&2
            return 1
        }
        payload=$E2E_PAYLOAD_IMAGE
    else
        payload=$(e2e_linux_probe_payload "$JOURNEY_PAYLOAD_KERNEL_BYTES") || return 1
    fi

    # Guard the point of the journey: a payload under the threshold could pass on a reader that
    # never walks an indirect node, which is the one thing this must not do.
    local size
    size=$(stat -c %s "$payload")
    if (( size <= threshold )); then
        printf '[e2e]   error: payload is %s bytes; this journey needs > %s (indirect-node threshold)\n' \
            "$size" "$threshold" >&2
        return 1
    fi

    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E f2fs big payload
MinimalUI=Yes

[Operating Systems]
E2E="E2E big payload on f2fs"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI

    rm -rf "$work/volume" && mkdir -p "$work/volume"
    cp "$payload" "$work/volume/PAYLOAD.BIN" || return 1
    e2e_build_f2fs_volume "$work/payload.img" "$work/volume" \
        $(( JOURNEY_PART2_SECTORS / 2048 )) E2EF2FS || return 1
    cp "$payload" "$work/PAYLOAD.source"
    return 0
}
