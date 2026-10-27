#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Differential check: our verdict against `fsck.f2fs`'s, on the same corruption.
#
# The roadmap says this harness is a deliverable in its own right, and the reason is that a checker has no
# oracle of its own: ours can be wrong in the same direction as its own bugs.  `fsck.f2fs` is the reference
# implementation of the format, so the question is never "is the volume fine" but "do the two disagree".
#
# Rules that make the comparison mean something:
#
#   * each tool runs on its **own copy**.  `fsck.f2fs` fixes what it finds unless told not to, and our
#     `fsck` opens read-only, so a shared image would measure the first tool rather than the second.
#   * `fsck.f2fs -n` is check-only, and its `--dry-run` semantics are what make the exit code a verdict
#     rather than a claim about having repaired something.
#   * the verdict is `clean` or `dirty`, from the exit code alone.  Text differs between tools and versions;
#     the exit status is the contract.
#   * a clean image must be clean in **both** tools before any corruption is applied, or the run is measuring
#     the image rather than the checker.
#
# Usage: fsck-differential.sh [--keep] [--only <class>]
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
CLI=$ROOT/target/debug/f2fsnt
WORK=${TMPDIR:-/var/tmp}/fsck-differential
KEEP=0
ONLY=""
while (($#)); do
    case $1 in
        --keep) KEEP=1 ;;
        --only) ONLY=$2; shift ;;
        *) printf 'usage: %s [--keep] [--only class]\n' "$0" >&2; exit 2 ;;
    esac
    shift
done

[[ -x $CLI ]] || { printf 'fsck-differential: %s is missing; build with `cargo build -p f2fs-cli`\n' "$CLI" >&2; exit 2; }
for t in mkfs.f2fs fsck.f2fs; do
    command -v "$t" >/dev/null || { printf 'fsck-differential: %s is required (f2fs-tools)\n' "$t" >&2; exit 2; }
done
rm -rf "$WORK"; mkdir -p "$WORK"

# One 64 MiB image, made once and copied per case.
BASE=$WORK/base.img
truncate -s 64M "$BASE"
mkfs.f2fs -q -f "$BASE" >/dev/null 2>&1 || { printf 'fsck-differential: mkfs.f2fs failed\n' >&2; exit 2; }
# **A child, not just a root.**  Some corruptions are only meaningful in a tree: a dentry whose hash no longer
# matches is a file nothing can find, and a volume with no files has nothing to lose in that way.
mkdir -p "$WORK/seed" && printf 'a child, so a lost dentry has something to lose\n' > "$WORK/seed/child.txt"
sload.f2fs -f "$WORK/seed" "$BASE" >/dev/null 2>&1 || {
    printf 'fsck-differential: sload.f2fs failed (f2fs-tools)\n' >&2; exit 2; }

# The geometry comes from our own oracle, not from constants typed here.
areas=$("$CLI" info "$BASE" 2>/dev/null | sed -n 's/^areas *: *//p')
get_area() { printf '%s\n' "$areas" | tr ' ' '\n' | sed -n "s/^$1=//p"; }
CP=$(get_area cp); SIT=$(get_area sit); NAT=$(get_area nat); MAIN=$(get_area main)
[[ -n $CP && -n $SIT && -n $NAT && -n $MAIN ]] || {
    printf 'fsck-differential: could not read the layout from `f2fsnt info`: %s\n' "$areas" >&2; exit 2; }

corrupt() {
    # One implementation of "what a corruption is", and it is the CLI's: the offsets come from the core, so this
    # script never carries a copy of the on-disk layout.  That is the point -- every hand-written offset in this
    # project has eventually been wrong.
    "$CLI" corrupt --class="$1" "$2" >/dev/null || {
        printf 'fsck-differential: corrupting %s failed for class %s\n' "$2" "$1" >&2; return 1; }
}

classify_ours() {   # $1 = image
    if "$CLI" fsck "$1" >/dev/null 2>&1; then echo clean; else echo dirty; fi
}
classify_theirs() { # $1 = image; --dry-run is check-only, so the exit code is the verdict
    # `--dry-run`, not `-n`: `-n` is not an option this fsck.f2fs knows, and it answers an unknown option by
    # printing the usage text, which the redirect hides.  Measured, rather than assumed -- the precondition
    # below is what made the mistake visible.
    # **The exit code is not the verdict.**  Measured: `fsck.f2fs --dry-run` prints
    # `[FSCK] other corrupted bugs  [Fail]` and still exits 0, so a harness comparing exit codes would call
    # every corruption clean.  The verdict is in the output.
    local report
    report=$(fsck.f2fs --dry-run "$1" 2>&1)
    if printf '%s' "$report" | grep -q '\[Fail\]'; then echo dirty; else echo clean; fi
}

# The precondition: an untouched image is clean in both.  Without this a run proves nothing.
cp "$BASE" "$WORK/pre-a.img"; cp "$BASE" "$WORK/pre-b.img"
pre_ours=$(classify_ours "$WORK/pre-a.img"); pre_theirs=$(classify_theirs "$WORK/pre-b.img")
if [[ $pre_ours != clean || $pre_theirs != clean ]]; then
    printf 'fsck-differential: FAIL -- a freshly made volume is not clean (%s / %s)\n' "$pre_ours" "$pre_theirs"
    exit 1
fi
printf 'fsck-differential: a fresh image is clean in both tools\n\n'

# Where the two tools legitimately disagree, and why.  Anything in here is reported as `explained` rather than
# `DISAGREE`, so it stays visible in every run -- a divergence quietly removed from a test is a divergence that
# comes back as a surprise.
declare -A EXPLAINED=(
    # (No `sit-valid-map` entry: with a child in the image the corruption matters and both tools catch it.  The
    # divergence seen before the base image had a child was an artefact of a volume with nothing to lose, and
    # leaving the explanation behind would have excused a real disagreement if one appeared here later.)
    [truncate]="we validate that the device holds the main area its superblock describes; fsck.f2fs does not check the device size, so half an image still passes it"
)

CLASSES=(root-inode-block root-inode-links dentry-hash sit-valid-map checkpoint-body truncate)
[[ -n $ONLY ]] && CLASSES=("$ONLY")

printf '%-20s %-8s %-8s %s\n' class ours theirs verdict
disagree=0; total=0; explained=0; corrupt_failed=0
for cls in "${CLASSES[@]}"; do
    a=$WORK/$cls.a.img; b=$WORK/$cls.b.img
    cp "$BASE" "$a"
    if ! corrupt "$cls" "$a"; then
        # **A corruption that did not happen makes an image that is not corrupt**, and both tools will then
        # agree it is clean -- which reads as a passing case.  That is how this harness once "passed" a class
        # the CLI had stopped supporting, so a failed corruption is a failure of the run, not a result.
        printf '%-20s %-8s %-8s %s\n' "$cls" "-" "-" "CORRUPT-FAILED"
        corrupt_failed=$((corrupt_failed + 1)); total=$((total + 1)); continue
    fi
    cp "$a" "$b"
    ours=$(classify_ours "$a")
    theirs=$(classify_theirs "$b")
    total=$((total + 1))
    if [[ $ours == "$theirs" ]]; then
        verdict=agree
    elif [[ -n ${EXPLAINED[$cls]:-} ]]; then
        verdict=explained; explained=$((explained + 1))
    else
        verdict=DISAGREE; disagree=$((disagree + 1))
    fi
    printf '%-20s %-8s %-8s %s\n' "$cls" "$ours" "$theirs" "$verdict"
done

# **The repair path's safety property.**  A checker may say "I do not know"; a repairer that guesses destroys
# the evidence it was asked to preserve.  So every structural corruption above must be *refused* by `repair`,
# and a clean volume must come back clean rather than "repaired" into something else.  This is the half of the
# facility the differential comparison does not touch: fsck.f2fs fixes, and we deliberately do not.
printf '\n%-20s %-8s %s\n' repair-class result note
repair_bad=0
for cls in "${CLASSES[@]}"; do
    img=$WORK/repair-$cls.img
    cp "$BASE" "$img"
    corrupt "$cls" "$img" || { printf '%-20s %-8s %s\n' "$cls" "-" "CORRUPT-FAILED"; repair_bad=$((repair_bad+1)); continue; }
    if "$CLI" repair "$img" >/dev/null 2>&1; then
        printf '%-20s %-8s %s\n' "$cls" "repaired" "REPAIRED A STRUCTURAL FAULT"
        repair_bad=$((repair_bad+1))
    else
        printf '%-20s %-8s %s\n' "$cls" "refused" "correct: no guessing"
    fi
done
img=$WORK/repair-clean.img; cp "$BASE" "$img"
if "$CLI" repair "$img" >/dev/null 2>&1 && "$CLI" fsck "$img" >/dev/null 2>&1; then
    printf '%-20s %-8s %s\n' "clean" "no-op" "correct: still clean"
else
    printf '%-20s %-8s %s\n' "clean" "CHANGED" "repairing a clean volume broke or unsettled it"
    repair_bad=$((repair_bad+1))
fi
(( repair_bad == 0 )) || { printf '\nfsck-differential: FAIL -- the repair path guessed\n'; exit 1; }
printf 'repair: %s class(es) refused, clean volume untouched\n\n' "${#CLASSES[@]}"

printf '\n%s case(s): %s explained divergence(s), %s disagreement(s), %s failed corruption(s)\n' \
    "$total" "$explained" "$disagree" "$corrupt_failed"
for cls in "${!EXPLAINED[@]}"; do
    printf '  %-20s %s\n' "$cls" "${EXPLAINED[$cls]}"
done
[[ $KEEP -eq 1 ]] || rm -rf "$WORK"
((disagree == 0 && corrupt_failed == 0)) || { printf 'fsck-differential: FAIL\n'; exit 1; }
printf 'fsck-differential: PASS\n'
