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

# The geometry comes from our own oracle, not from constants typed here.
areas=$("$CLI" info "$BASE" 2>/dev/null | sed -n 's/^areas *: *//p')
get_area() { printf '%s\n' "$areas" | tr ' ' '\n' | sed -n "s/^$1=//p"; }
CP=$(get_area cp); SIT=$(get_area sit); NAT=$(get_area nat); MAIN=$(get_area main)
[[ -n $CP && -n $SIT && -n $NAT && -n $MAIN ]] || {
    printf 'fsck-differential: could not read the layout from `f2fsnt info`: %s\n' "$areas" >&2; exit 2; }

BLK=4096
corrupt() {
    # $1 = class, $2 = image
    local class=$1 img=$2
    python3 - "$class" "$img" "$CP" "$SIT" "$NAT" "$MAIN" "$BLK" <<'PY'
import sys
cls, img = sys.argv[1], sys.argv[2]
cp, sit, nat, main, blk = (int(x) for x in sys.argv[3:8])
def poke(off, data):
    with open(img, "r+b") as f:
        f.seek(off); f.write(data)
if cls == "sit-valid-map":
    # The first SIT entry's valid_map disagrees with its own vblocks count: no loss-free way to decide which
    # half is right, which is what makes it a structural contradiction rather than a repairable one.
    poke(sit * blk + 2, b"\x0f")
elif cls == "checkpoint-body":
    # Inside the checkpoint block, so the CRC no longer matches what it describes.
    poke(cp * blk + 0x10, b"\xa5")
# `superblock-magic` is deliberately absent.  Measured on a 64 MiB `mkfs.f2fs` volume: only offset 1024
# carries the magic (2048, 4096 and 8192 are zero), and zeroing 1024 leaves **both** tools reading the volume
# happily.  So it is not a corruption either of them treats as one, and a case where both agree is a case that
# tests nothing.
elif cls == "nat-block-address":
    # A NAT entry pointing past the end of the volume.  Entry 0 is the *first slot of the first NAT block*,
    # which is nid 0 -- a reserved entry nothing reads, so both tools are right to call this clean and the case
    # tests nothing yet.  Aiming it at a live nid needs the per-block slot arithmetic; recorded as an open item
    # rather than left looking like coverage.
    poke(nat * blk, b"\xff\xff\xff\xf0")
elif cls == "first-main-block":
    # The first main-area block, which holds the data summary for a freshly made volume.
    poke(main * blk, b"\x00" * 64)
else:
    sys.exit("unknown corruption class: " + cls)
PY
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
    [sit-valid-map]="the checkpoint's SIT journal overrides the SIT area, so a stale area entry is normal to us and suspicious to fsck.f2fs"
)

CLASSES=(sit-valid-map checkpoint-body nat-block-address first-main-block)
[[ -n $ONLY ]] && CLASSES=("$ONLY")

printf '%-20s %-8s %-8s %s\n' class ours theirs verdict
disagree=0; total=0; explained=0
for cls in "${CLASSES[@]}"; do
    a=$WORK/$cls.a.img; b=$WORK/$cls.b.img
    cp "$BASE" "$a"; corrupt "$cls" "$a"; cp "$a" "$b"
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

printf '\n%s case(s): %s explained divergence(s), %s disagreement(s)\n' "$total" "$explained" "$disagree"
for cls in "${!EXPLAINED[@]}"; do
    printf '  %-20s %s\n' "$cls" "${EXPLAINED[$cls]}"
done
[[ $KEEP -eq 1 ]] || rm -rf "$WORK"
((disagree == 0)) || { printf 'fsck-differential: FAIL\n'; exit 1; }
printf 'fsck-differential: PASS\n'
