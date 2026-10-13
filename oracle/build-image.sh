#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Builds the oracle images and the fixture tree the differential tests read.
#
# The point of this script is that every expected value comes from the official
# f2fs-tools, never from this repository:
#
#   mkfs.f2fs  -> the on-disk layout
#   sload.f2fs -> a populated volume with known content, without needing mount,
#                 a loop device, FUSE or root
#   fsck.f2fs  -> independent confirmation that the image is structurally sound
#   dump.f2fs  -> the reference decoding of superblock and checkpoint, which the
#                 Rust tests compare against field by field
#
# Requires: mkfs.f2fs, sload.f2fs, fsck.f2fs, dump.f2fs, python3.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FIX="${HERE}/fixture"
IMGDIR="${HERE}/img"
LOGS="${HERE}/logs"
IMAGE="${IMGDIR}/f2fs-base.img"
SIZE="${F2FSNT_ORACLE_SIZE:-256M}"

for t in mkfs.f2fs sload.f2fs fsck.f2fs dump.f2fs python3; do
    command -v "$t" >/dev/null 2>&1 || { echo "missing tool: $t" >&2; exit 3; }
done

mkdir -p "$IMGDIR" "$LOGS"

# ---------------------------------------------------------------------------
# Fixture tree
#
# The sizes are chosen to land exactly on the block-mapping level boundaries of
# a 4 KiB-block volume:
#
#   923  blocks -> the last level-0 (i_addr) slot
#   924  blocks -> the first level-1 slot (i_nid[0], a direct node)
#   1942 blocks -> the first i_nid[1] slot (the second direct node)
#   2960 blocks -> the first i_nid[2] slot (single-indirect, level 2)
#
# Level 3 (i_nid[4], double indirect) needs an 8.5 GiB file and is therefore
# covered by a synthetic in-memory test instead; see docs/verification.md.
#
# File *content* is a deterministic function of the absolute block index, so a
# wrongly mapped block cannot compare equal by accident.
# ---------------------------------------------------------------------------
generate_fixture() {
    rm -rf "$FIX"
    mkdir -p "$FIX/sub/deep" "$FIX/many"
    python3 - "$FIX" <<'PY'
import os, sys

root = sys.argv[1]
MASK = (1 << 64) - 1


def block_bytes(b):
    """4096 bytes that depend on the absolute block index b."""
    out = bytearray(b.to_bytes(8, "little"))
    x = (b * 0x9E3779B97F4A7C15 + 0xD1B54A32D192ED03) & MASK
    for _ in range(511):
        x = (x * 6364136223846793005 + 1442695040888963407) & MASK
        out += x.to_bytes(8, "little")
    assert len(out) == 4096
    return bytes(out)


def write_sized(rel, nbytes):
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    full, rem = divmod(nbytes, 4096)
    with open(path, "wb") as f:
        for b in range(full):
            f.write(block_bytes(b))
        if rem:
            f.write(block_bytes(full)[:rem])


def write_text(rel, text):
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(text.encode("utf-8"))


write_sized("empty", 0)
write_text("tiny.txt", "inline!\n")
write_text("hello.txt", "hello f2fs\n")

# Inline-data boundary.  MAX_INLINE_DATA is NOT a constant: it is
# 4*(923 - extra_isize - inline_xattr_addrs - 1), so with the default 50
# inline-xattr descriptors the real limit is 3488 bytes, not the 3688 the
# header's arithmetic suggests for an inode with no inline xattr.  Both
# candidate boundaries are written so the test can assert the *rule*
# (inline iff size <= the inode's own max_inline_data()) rather than a
# hard-coded number.
write_sized("inline_max.bin", 3688)
write_sized("inline_over.bin", 3689)
write_sized("inline_x_max.bin", 3488)
write_sized("inline_x_over.bin", 3489)

# Block-mapping level boundaries.
write_sized("lvl0_max.bin", 923 * 4096)
write_sized("lvl1_first.bin", 924 * 4096)
write_sized("lvl1_second.bin", 1942 * 4096)
write_sized("lvl2_first.bin", 2960 * 4096)

# Nested directories.
write_text("sub/deep/leaf.txt", "deep file\n")
write_text("sub/mid.txt", "mid\n")

# A directory large enough to need several dentry blocks and real hash buckets.
for i in range(600):
    write_text("many/file%04d" % i, "entry %d\n" % i)

# Non-ASCII names (UTF-8) and the 255-byte name limit.
write_text("dosya-\u0131\u011f\u00fc\u015f\u00f6\u00e7.txt", "turkish name\n")
write_text("a" * 255, "max length name\n")

# Symlinks: both storage forms (3688 bytes is MAX_INLINE_DATA), and both target
# shapes.  A 4000-byte target exceeds the inline limit so it forces a slow
# symlink, while staying under the kernel's 4096-byte PATH_MAX for symlink(2).
os.symlink("hello.txt", os.path.join(root, "sym_short"))
os.symlink("x" * 4000, os.path.join(root, "sym_long"))
os.symlink("../sub/deep/leaf.txt", os.path.join(root, "many", "up_leaf"))
os.symlink("/sub/deep", os.path.join(root, "sym_abs_dir"))

# A literal colon in a filename is legal in F2FS.  NT treats ':' as the
# alternate-data-stream separator, so a driver must not turn this round-trip
# into a stream reference.
write_text("colon:name.txt", "literal colon in the name\n")

# FIFOs and device nodes: F2FS supports them, and their identity lives in
# i_mode plus (for chr/blk) the first two i_addr slots.  Device nodes need
# CAP_MKNOD, so creation is attempted and tolerated when unavailable.
import stat
try:
    os.mkfifo(os.path.join(root, "fifo"))
except OSError as e:
    print("Info: could not create fifo:", e)
try:
    os.mknod(os.path.join(root, "chardev"), stat.S_IFCHR | 0o644, os.makedev(1, 3))
except OSError as e:
    print("Info: could not create chardev (needs CAP_MKNOD):", e)
PY
}

generate_fixture

echo "Info: fixture tree at ${FIX}"
du -sh "$FIX" | sed 's/^/Info: fixture size /'

# ---------------------------------------------------------------------------
# Build, populate, verify, dump
# ---------------------------------------------------------------------------
truncate -s "$SIZE" "$IMAGE"

echo "Info: formatting ${IMAGE}"
mkfs.f2fs -f -l f2fsnt "$IMAGE" > "${LOGS}/mkfs-base.log" 2>&1
grep -q 'format successful' "${LOGS}/mkfs-base.log" || { cat "${LOGS}/mkfs-base.log"; exit 1; }

echo "Info: populating via sload.f2fs"
sload.f2fs -f "$FIX" "$IMAGE" > "${LOGS}/sload-base.log" 2>&1

echo "Info: verifying with fsck.f2fs"
fsck.f2fs -f "$IMAGE" > "${LOGS}/fsck-base.log" 2>&1 || true
if grep -qE '\[(Not Ok|Fail)' "${LOGS}/fsck-base.log"; then
    echo "fsck.f2fs reported a problem:" >&2
    cat "${LOGS}/fsck-base.log" >&2
    exit 1
fi
grep -q 'valid_block_count matching with CP.*\[Ok' "${LOGS}/fsck-base.log" \
    || { echo "unexpected fsck output" >&2; cat "${LOGS}/fsck-base.log" >&2; exit 1; }

echo "Info: dumping reference structure"
dump.f2fs -d 1 "$IMAGE" > "${LOGS}/dump-base.txt" 2>&1

# ---------------------------------------------------------------------------
# Second image: extended attributes.
#
# sload.f2fs does not copy xattrs from the source tree, but its `-s` option sets
# security.selinux from a file_contexts file -- real xattr data written by the
# official tool.  dump.f2fs prints the entries, giving an independent oracle for
# the xattr reader across *both* storage layouts (inline area and xattr node).
# ---------------------------------------------------------------------------
XIMG="${IMGDIR}/f2fs-xattr.img"
XSRC="${HERE}/xattr-src"
rm -rf "$XSRC"
mkdir -p "$XSRC"
printf 'hello xattr\n' > "$XSRC/probe.txt"
printf 'second\n' > "$XSRC/other.txt"
printf '/(.*)? u:object_r:system_file:s0\n/probe\\.txt u:object_r:probe_file:s0\n' > "${LOGS}/file_contexts"

truncate -s 64M "$XIMG"
mkfs.f2fs -f -l f2fsxt "$XIMG" > "${LOGS}/mkfs-xattr.log" 2>&1
sload.f2fs -f "$XSRC" -s "${LOGS}/file_contexts" "$XIMG" > "${LOGS}/sload-xattr.log" 2>&1
fsck.f2fs -f "$XIMG" > "${LOGS}/fsck-xattr.log" 2>&1 || true

# `dump.f2fs -i <ino>` on a regular file prompts to dump the file's contents, so
# stdin is closed; the nonzero exit that follows is ignored because the inode and
# xattr lines we parse are printed before the prompt.
: > "${LOGS}/dump-xattr.txt"
for ino in 3 4 5; do
    echo "### inode $ino" >> "${LOGS}/dump-xattr.txt"
    dump.f2fs -i "$ino" "$XIMG" < /dev/null >> "${LOGS}/dump-xattr.txt" 2>&1 || true
done

echo "Info: oracle image ready: ${IMAGE}"
