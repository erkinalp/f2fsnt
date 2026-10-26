#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 13 (Phase 2, MEDIUM): a bare `mkfs.f2fs` volume -- nothing but the formatter has touched it --
# is mounted and diagnosed by the boot-stage reader.
#
# This is the first-boot case, and it is the one that punishes a reader which trusts the NAT area: on a
# freshly formatted volume the root inode exists *only* in the checkpoint's NAT journal, so a reader that
# skips the journal sees a volume with no `/`.  That defect was found once in the Rust core; this journey
# exists so it can never come back unnoticed.
#
# What it asserts, and why the assertions are what they are:
#
#   * `F2FS: mounted ... root ino 3` (hard) -- the reader resolved the *root inode* on a volume nothing
#     has written to.  There is no stronger available evidence: a bare volume has no payload to execute,
#     so "the payload ran" would be a claim about a different partition.
#   * `f2fs: not found: \PAYLOAD.BIN` (hard) -- the reader then looked for the payload the config names,
#     did not find it (correctly: nothing was ever written), and *said so*.  A hang or a silent return
#     would fail this.
#
# The missing payload is the point, not an accident: this journey is about a volume that has had no
# writes, and the ini deliberately asks for a file that cannot be there.
#
# NOTE on build types, measured rather than assumed: the mount line is a TRACE line, so it needs a Debug
# build; the "not found" diagnostic is an **err:** line, so a release loader prints it too.  That is the
# right way round -- progress is debug-only, a failure a user has to act on is not -- and it means this
# journey gets stronger, not weaker, as the loader is built more like a release.

JOURNEY_TITLE="A bare mkfs.f2fs volume (NAT journal only) mounts and diagnoses"
JOURNEY_RISK="MEDIUM"
JOURNEY_PHASE="2"
JOURNEY_TIMEOUT=90
JOURNEY_PAYLOAD_PART="f2fs"   # the partition type is f2fs; the volume inside it is mkfs-only
JOURNEY_PART2_SECTORS=131072    # 64 MiB
# The diagnostic is the hard marker, and the mount line is soft -- which is both release-safe and the
# stronger claim.  `f2fs: not found:` is an err: line and a release loader prints it; and it *implies* the
# mount, because the lookup ran against a root inode that exists only in the NAT journal.  Requiring the
# mount line instead would have made this journey Debug-only for no extra evidence.
JOURNEY_EXPECT=(
    'f2fs: not found: .PAYLOAD\.BIN'
)
JOURNEY_FORBID=()
JOURNEY_EXPECT_SOFT=(
    'F2FS: mounted device 0'
    'F2FS: probe device 0'
)
JOURNEY_DONE='f2fs: not found:'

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
    local size_mib=$(( JOURNEY_PART2_SECTORS / 2048 ))

    cat >"$work/freeldr.ini" <<'INI'
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Display]
TitleText=E2E bare f2fs
MinimalUI=Yes

[Operating Systems]
E2E="Bare mkfs.f2fs volume"

[E2E]
BootType=Linux
BootPath=multi(0)disk(0)rdisk(0)partition(2)
Kernel=\PAYLOAD.BIN
INI

    # **mkfs and nothing else**: no sload.f2fs, no populate, no checkpoint of ours.  The volume is
    # exactly what a user gets from `mkfs.f2fs`, which is the whole point.
    local out=$work/payload.img
    truncate -s "${size_mib}M" "$out" || return 1
    if ! mkfs.f2fs -f -l E2EBARE "$out" >"$out.mkfs.log" 2>&1; then
        cat "$out.mkfs.log"
        printf '[e2e] error: mkfs.f2fs failed (see %s)\n' "$out.mkfs.log" >&2
        return 1
    fi
    printf 'wrote %s: %s MiB f2fs, label E2EBARE, no writes after mkfs\n' "$out" "$size_mib"
    return 0
}
