#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# **Cross-layer case test: two independent implementations of the same policy must agree.**
#
# The NT driver (via f2fs-core) and the boot-stage reader (C, contrib/freeldr-f2fs) both resolve names on the
# same volume, and both fold case.  Two implementations of one policy is the default recipe for "we
# implemented folding twice, slightly differently" -- and the failure appears at the worst moment, on a
# machine that was working, after someone edited a config.
#
# The sharpest property to compare is not that both fold.  It is that **an exact match is never shadowed**:
# a volume may legitimately hold both `PAYLOAD.BIN` and `payload.bin`, and a reader that folds
# unconditionally will resolve one name to the other's inode -- losing a file, and picking the wrong one to
# boot.  So this test builds exactly that volume and requires the two readers to see the **same tree**.
#
# Both sides read the image out of band (no boot, no QEMU): the Rust side is `f2fsnt ls -R`, the C side is
# the probe's own tree dump.  A difference in names, inodes or order is a disagreement, and it fails.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
WORK=${WORK:-$REPO/target/e2e/cross-layer}
F2FSNT=${F2FSNT:-$REPO/target/debug/f2fsnt}
READER_SRC=$REPO/contrib/freeldr-f2fs

say() { printf '[cross-layer] %s\n' "$*"; }
fail() { printf '[cross-layer] FAIL: %s\n' "$*" >&2; exit 1; }

[[ -x "$F2FSNT" ]] || fail "$F2FSNT is not built (cargo build -p f2fs-cli)"
command -v gcc >/dev/null || fail "gcc is required to build the C reader"

rm -rf "$WORK" && mkdir -p "$WORK/payload/BOOT"
# The collision the test exists for, plus a nested pair: differs only by case.
printf 'upper\n' >"$WORK/payload/PAYLOAD.BIN"
printf 'lower\n' >"$WORK/payload/payload.bin"
printf 'nested\n' >"$WORK/payload/BOOT/PAYLOAD.BIN"
printf 'nested-low\n' >"$WORK/payload/BOOT/payload.bin"
truncate -s 128M "$WORK/disk.img" || fail "truncate"

# The installer writes the volume: the same writer the NT driver uses (f2fs-core).
"$F2FSNT" install "$WORK/disk.img" --payload="$WORK/payload" >"$WORK/install.log" 2>&1 ||
    { cat "$WORK/install.log"; fail "install failed"; }
say "installed $(grep -c . "$WORK/install.log") lines of install output"

# The C reader, built the same way the gate builds it.
gcc -std=c99 -Wall -Wextra -Werror -Wno-unused-parameter -O1 \
    -o "$WORK/f2fsprobe" "$READER_SRC/f2fs_boot.c" "$READER_SRC/host_main.c" ||
    fail "the C reader does not compile"
say "built the C reader"

# Where the volume starts, from the GPT the installer wrote (the plan puts it on a segment boundary).
read -r VOL_OFFSET VOL_BYTES < <(python3 - "$WORK/disk.img" <<'PY'
import struct, sys
d = open(sys.argv[1], "rb").read(4096)
entries_lba = struct.unpack_from("<Q", d, 512 + 72)[0]
with open(sys.argv[1], "rb") as f:
    f.seek(entries_lba * 512); e = f.read(128 * 2)
first = struct.unpack_from("<Q", e, 128 + 32)[0]
last = struct.unpack_from("<Q", e, 128 + 40)[0]
print(first * 512, (last - first + 1) * 512)
PY
) || fail "could not read the partition table"
say "volume at $VOL_OFFSET ($VOL_BYTES bytes)"
[[ -n "${VOL_OFFSET:-}" ]] || fail "no volume offset"

# Cut the volume out so both readers see exactly the same bytes.
dd if="$WORK/disk.img" of="$WORK/volume.img" bs=512 skip=$((VOL_OFFSET / 512)) count=$((VOL_BYTES / 512)) status=none ||
    fail "could not extract the volume"

# The Rust side.
"$F2FSNT" ls -R "$WORK/volume.img" / >"$WORK/rust.tree" 2>"$WORK/rust.err" ||
    { cat "$WORK/rust.err"; fail "the Rust reader refused the volume"; }
say "Rust reader: $(wc -l <"$WORK/rust.tree") entries"

# The C side.
"$WORK/f2fsprobe" "$WORK/volume.img" --dump-tree >"$WORK/c.tree" 2>"$WORK/c.err" ||
    { cat "$WORK/c.err"; fail "the C reader refused the volume"; }
say "C reader: $(wc -l <"$WORK/c.tree") entries"

# Normalise both to "inode<TAB>path" and compare as sets: order is not a property either reader promises,
# membership and inode identity are.
# The two readers were written by different people and print different shapes:
#   Rust: `drwxr-xr-x  4096 ino=4  links=2  /BOOT`
#   C   : `4 4096 drwxr-xr-x /BOOT`
# Normalise each to "inode<TAB>path" rather than trying to force one format on both.
norm_rust() { sed -E 's/^.*ino=([0-9]+).*[[:space:]]([^[:space:]]+)$/\1\t\2/' "$1"; }
norm_c()    { awk 'NF >= 4 && $1 ~ /^[0-9]+$/ { print $1"\t"$NF }' "$1"; }
norm_rust "$WORK/rust.tree" | awk -F'\t' 'NF == 2' | sort >"$WORK/rust.norm"
norm_c    "$WORK/c.tree"    | awk -F'\t' 'NF == 2' | sort >"$WORK/c.norm"

if ! diff -u "$WORK/rust.norm" "$WORK/c.norm" >"$WORK/diff.txt"; then
    cat "$WORK/diff.txt"
    printf '\n[cross-layer] the two readers disagree about the same volume.\n' >&2
    printf '[cross-layer] artifacts: %s\n' "$WORK" >&2
    exit 1
fi

# The collision must still be two distinct entries with distinct inodes: if both names resolved to one
# inode, the readers agree with each other and are both wrong.
if [[ $(grep -c 'PAYLOAD.BIN' "$WORK/rust.norm") -lt 1 || $(grep -c 'payload.bin' "$WORK/rust.norm") -lt 1 ]]; then
    fail "the case pair is not both present in the Rust reader's tree"
fi
upper=$(grep -P '\t/PAYLOAD\.BIN$' "$WORK/rust.norm" | cut -f1)
lower=$(grep -P '\t/payload\.bin$' "$WORK/rust.norm" | cut -f1)
[[ -n "$upper" && -n "$lower" ]] || fail "root case pair missing from the tree"
[[ "$upper" != "$lower" ]] || fail "the case pair collapsed to one inode ($upper): exact matches are being shadowed"

say "both readers see $(wc -l <"$WORK/rust.norm") identical entries; case pair kept distinct (ino $upper vs $lower)"
say "PASS"
