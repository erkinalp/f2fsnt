#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Run a journey that currently carries a JOURNEY_PENDING_REASON, without editing anything
# under scripts/ (owned by another workstream).
#
# The harness short-circuits `run` when a journey declares JOURNEY_PENDING_REASON; that marker
# lives in scripts/e2e/journeys/<name>.sh and is not ours to remove.  This wrapper loads the
# harness exactly as shipped (everything except its CLI dispatch line) and clears the pending
# marker right after the journey file is sourced, so `cmd_run` proceeds to build and boot.
#
# Usage:
#   contrib/freeldr-f2fs/loader-fix/run-10-unparked.sh \
#       --boot-files /var/tmp/libernt-src/output-GCC-i386-debug/boot/freeldr/freeldr \
#       [--keep] [--verbose] [--dry-run] [--timeout N] [--accel kvm|tcg]
#       JOURNEY
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../../.." && pwd)
harness="$repo/scripts/e2e/f2fs-boot.sh"
[[ -f "$harness" ]] || { printf 'error: %s not found\n' "$harness" >&2; exit 2; }

# Load the harness definitions (identical file, minus its final `main "$@"` dispatch).  The
# eval'd text still has to resolve its own directory, and under eval ${BASH_SOURCE[0]} points at
# *this* script, so the harness path is substituted for it verbatim.
eval "$(sed '$d' "$harness" | sed "s|\${BASH_SOURCE\[0\]}|$harness|g")"

# Keep the pending marker out of cmd_run's way: the journey still declares it, we just do not
# let it park the run.  Everything else (fixture build, disk assembly, QEMU, assertions) is the
# shipped harness, untouched.
eval "load_journey_shipped() { $(declare -f load_journey | tail -n +2) ; }"
load_journey() {
    load_journey_shipped "$@"
    JOURNEY_PENDING_REASON=""
}

# Minimal CLI: same options the harness accepts for `run`.
rest=()
while (( $# )); do
    case "$1" in
        --keep) KEEP=1 ;;
        --dry-run) DRY_RUN=1 ;;
        --verbose|-v) VERBOSE=1 ;;
        --timeout) shift; OVERRIDE_TIMEOUT=${1:-} ;;
        --boot-files) shift; BOOT_FILES_ARG=${1:-} ;;
        --libernt-src) shift; LIBERNT_SRC_ARG=${1:-} ;;
        --freeldr-image) shift; FREELDR_IMAGE_ARG=${1:-} ;;
        --payload-image) shift; PAYLOAD_IMAGE_ARG=${1:-} ;;
        --image-offset) shift; IMAGE_OFFSET_ARG=${1:-} ;;
        --accel) shift; E2E_ACCEL=${1:-} ;;
        *) rest+=("$1") ;;
    esac
    shift
done
[[ ${#rest[@]} -ge 1 ]] || { printf 'usage: %s [options] JOURNEY\n' "$0" >&2; exit 2; }

cmd_run "${rest[0]}"
