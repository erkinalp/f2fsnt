#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Build the three pieces of media a torture round needs, from one dataset directory:
#
#   src.iso    an ISO9660/Joliet CD -- the guest's read-only source.  xorriso writes it; the
#              *names* are not the dataset's, because they cannot be: a directory record is at
#              most 255 bytes, so the dataset's 255-byte name does not fit at all, Joliet stops at
#              64 (103 with -joliet-long), and the primary tree is a single case.  The CD
#              therefore carries short data names plus `index.txt`, the name authority that maps
#              each of them to the name it must have on the volume under test.
#   f2fs.img   a 256 MiB MBR disk whose single partition starts at LBA 2048, formatted by
#              mkfs.f2fs and empty.  The guest mounts it as the volume under test (`D:`).
#   out.img    the same, empty, the "external storage" the data is copied off to (`E:`).
#
# Both disks are built the same way on purpose: the copy-out half must not be able to win by
# having an easier volume than the copy-in half.
#
# Why an MBR disk rather than a bare partition file: the driver mounts a *partition*, and a
# partition is what the guest's disk/partition driver offers it.  The geometry is the same one the
# rename/link rounds used (partition 2048..524287, 522240 sectors), so a failure here is not a
# change of shape.
#
# Usage:
#   build-media.sh [--out DIR] [--dataset DIR] [--big] [--many N] [--max-size BYTES]
#                   [--vol-mb N] [--no-iso-check]
#
# The dataset is built with make-dataset.py when --dataset does not already hold a manifest, and is
# verified against that manifest before anything is built from it -- a host that has silently
# flipped a bit must not be allowed to produce the media.
set -euo pipefail

# The host's locale is Turkish, and it changes ISO9660 name translation: an "i" came out as "_"
# in the primary tree (MAN_FEST.SHA256, _NDEX.TXT) when the locale leaked in.  Joliet was already
# correct, but the media should not depend on which locale built it.
export LC_ALL=C

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
TORTURE=$ROOT/scripts/torture
WORK=${TORTURE_WORK:-/var/tmp/torture-work}
OUT=$WORK/media
DATASET=$WORK/dataset
BIG=0
MANY=300
MAX_SIZE=0
VOL_MB=256
ISO_CHECK=1

while (($#)); do
    case $1 in
        --out) OUT=$2; shift 2 ;;
        --dataset) DATASET=$2; shift 2 ;;
        --big) BIG=1; shift ;;
        --many) MANY=$2; shift 2 ;;
        --max-size) MAX_SIZE=$2; shift 2 ;;
        --vol-mb) VOL_MB=$2; shift 2 ;;
        --no-iso-check) ISO_CHECK=0; shift ;;
        -h|--help) sed -n '3,30p' "$0"; exit 0 ;;
        *) echo "build-media: unknown argument $1" >&2; exit 2 ;;
    esac
done

say() { printf '%s\n' "$*"; }
die() { printf 'build-media: %s\n' "$*" >&2; exit 1; }

for tool in python3 xorriso mkfs.f2fs truncate dd sha256sum; do
    command -v "$tool" >/dev/null || die "missing tool: $tool"
done

mkdir -p "$OUT"

# ---------------------------------------------------------------- the dataset

if [[ ! -f $DATASET/manifest.sha256 ]]; then
    say "dataset: building $DATASET (big=$BIG many=$MANY)"
    args=(--out "$DATASET" --many "$MANY")
    ((BIG)) && args+=(--big)
    ((MAX_SIZE)) && args+=(--max-size "$MAX_SIZE")
    python3 "$TORTURE/make-dataset.py" "${args[@]}"
else
    say "dataset: reusing $DATASET"
fi

say "dataset: verifying the tree against its manifest before building from it"
python3 "$TORTURE/verify.py" --manifest "$DATASET/manifest.sha256" --dir "$DATASET" --quiet \
    || die "the dataset tree does not match its manifest; refusing to build media from it"

# ---------------------------------------------------------------- the index and the staged tree

STAGE=$OUT/stage
rm -rf "$STAGE"
mkdir -p "$STAGE/data"

python3 - "$DATASET" "$STAGE" <<'PY'
import hashlib, os, sys

dataset, stage = sys.argv[1], sys.argv[2]
manifest = os.path.join(dataset, "manifest.sha256")
entries = []
with open(manifest, encoding="utf-8") as handle:
    for line in handle:
        line = line.rstrip("\n")
        if not line or line.startswith("#"):
            continue
        digest, size, rel = line.split("  ", 2)
        entries.append((digest, int(size), rel))

lines = [
    "# f2fsnt torture index v1",
    "# F<TAB>iso-name<TAB>true-name<TAB>size<TAB>sha256",
    "# D<TAB>true-directory",
]
directories = set()
for index, (digest, size, rel) in enumerate(entries, 1):
    iso = "data/f%05d.bin" % index
    source = os.path.join(dataset, rel)
    target = os.path.join(stage, iso)
    with open(source, "rb") as src, open(target, "wb") as dst:
        data = src.read()
        dst.write(data)
    if hashlib.sha256(data).hexdigest() != digest or len(data) != size:
        raise SystemExit("dataset changed underfoot: %s" % rel)
    lines.append("F\t%s\t%s\t%d\t%s" % (iso, rel, size, digest))
    parent = os.path.dirname(rel)
    while parent:
        directories.add(parent)
        parent = os.path.dirname(parent)

# Directories that hold no file still have to exist on the volume; the dataset has one.
for base, dirs, files in os.walk(dataset):
    rel = os.path.relpath(base, dataset).replace(os.sep, "/")
    if rel == ".":
        continue
    directories.add(rel)
for directory in sorted(directories):
    lines.append("D\t%s" % directory)

with open(os.path.join(stage, "index.txt"), "w", encoding="utf-8", newline="\n") as handle:
    handle.write("\n".join(lines) + "\n")

# The manifest itself travels on the CD as evidence, but it is *not* in the index: it must never
# reach the volume under test, and verify.py would (rightly) call it an extra file.
with open(manifest, "rb") as src, open(os.path.join(stage, "manifest.sha256"), "wb") as dst:
    dst.write(src.read())

print("staged %d files, %d directories" % (len(entries), len(directories)))
PY

# ---------------------------------------------------------------- the ISO

say "iso: writing $OUT/src.iso"
xorriso -as mkisofs \
    -iso-level 3 -J -joliet-long \
    -V TORTURESRC \
    -o "$OUT/src.iso" \
    "$STAGE" 2> "$OUT/xorriso.log"
say "iso: $(stat -c %s "$OUT/src.iso") bytes"

if ((ISO_CHECK)); then
    # Read the ISO back through xorriso and require every staged data file's digest to survive the
    # trip.  This is the only chance to catch a bad ISO on the host: the guest cannot tell the
    # difference between a damaged CD and a damaged driver.
    CHECK=$OUT/iso-extract
    rm -rf "$CHECK"
    mkdir -p "$CHECK"
    xorriso -osirrox on -indev "$OUT/src.iso" -extract / "$CHECK" 2> "$OUT/xorriso-extract.log"
    python3 - "$STAGE" "$CHECK" <<'PY'
import hashlib, os, sys

stage, check = sys.argv[1], sys.argv[2]
bad = 0
checked = 0
for line in open(os.path.join(stage, "index.txt"), encoding="utf-8"):
    line = line.rstrip("\n")
    if not line or line.startswith("#"):
        continue
    fields = line.split("\t")
    if fields[0] != "F":
        continue
    iso, _true, size, digest = fields[1], fields[2], int(fields[3]), fields[4]
    path = os.path.join(check, iso)
    if not os.path.isfile(path):
        print("ISO MISSING %s" % iso)
        bad += 1
        continue
    data = open(path, "rb").read()
    if len(data) != size or hashlib.sha256(data).hexdigest() != digest:
        print("ISO DIGEST %s" % iso)
        bad += 1
    checked += 1
    del data
print("iso-check: %d files, %d bad" % (checked, bad))
raise SystemExit(1 if bad else 0)
PY
    rm -rf "$CHECK"
fi

# ---------------------------------------------------------------- the two F2FS disks

part_bytes=$(( VOL_MB * 1024 * 1024 - 2048 * 512 ))
disk_bytes=$(( VOL_MB * 1024 * 1024 ))
start_lba=2048
sectors=$(( part_bytes / 512 ))

for side in d e; do
    disk=$OUT/$side.img
    vol=$OUT/$side-part.img
    case $side in
        d) label=TORTURE-D ;;
        e) label=TORTURE-E ;;
    esac
    say "f2fs: $disk (partition lba $start_lba +$sectors sectors, label $label)"
    rm -f "$vol" "$disk"
    truncate -s "$part_bytes" "$vol"
    mkfs.f2fs -f -l "$label" "$vol" > "$OUT/mkfs-$side.log" 2>&1 \
        || { cat "$OUT/mkfs-$side.log" >&2; die "mkfs.f2fs failed for $side"; }
    truncate -s "$disk_bytes" "$disk"

    python3 - "$disk" "$start_lba" "$sectors" <<'PY'
import struct, sys

disk, start, sectors = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
# The MBR layout the working rounds used: bootable flag clear, type 0x83, the same CHS bytes
# (the geometry is a lie on a modern disk, but the fields have to be *something*, and copying the
# bytes a booting volume used is one less variable).
entry = struct.pack(
    "<B3sB3sII",
    0x00,
    bytes((0x20, 0x21, 0x00)),
    0x83,
    bytes((0xA2, 0x02, 0x20)),
    start,
    sectors,
)
mbr = bytearray(512)
mbr[446:462] = entry
mbr[510:512] = b"\x55\xaa"
with open(disk, "r+b") as handle:
    handle.seek(0)
    handle.write(mbr)
PY

    dd if="$vol" of="$disk" bs=512 seek="$start_lba" conv=notrunc status=none
    rm -f "$vol"

    # The partition must carry the F2FS magic at its own offset 1024, where the driver looks.
    magic=$(xxd -p -l 4 -s $(( start_lba * 512 + 1024 )) "$disk")
    [[ $magic == 1020f5f2 ]] || die "$disk: no F2FS magic at partition offset 1024 (got $magic)"
done

# ---------------------------------------------------------------- what was built

{
    say "dataset    $DATASET"
    say "files      $(grep -c '^[0-9a-f]\{64\}  ' "$DATASET/manifest.sha256" || true)"
    say "max-size   ${MAX_SIZE:-0}"
    say "iso        $OUT/src.iso $(stat -c %s "$OUT/src.iso")"
    say "mkfs.f2fs  $(mkfs.f2fs -V 2>&1 | head -1)"
    say "xorriso    $(xorriso --version 2>&1 | head -1)"
} > "$OUT/build.txt"

( cd "$OUT" && sha256sum src.iso d.img e.img > media.sha256 )
say "built:"
cat "$OUT/build.txt"
cat "$OUT/media.sha256"
