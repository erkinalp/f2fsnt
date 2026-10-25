#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Build a test image that covers two on-disk cases no available tool emits.

Why this exists
---------------
Every image in ``oracle/img`` was produced by ``mkfs.f2fs`` + ``sload.f2fs``, and neither tool ever
writes an **inline directory** (the inode-block dentry layout with its own bitmap, slot count and
reserved gap) or a **FIFO** dentry (``sload.f2fs`` silently skips non-regular files: the fixture's
``fifo`` never reaches the volume, and ``f2fsnt stat <img> /fifo`` says "not found").  So the two
cases the boot reader must handle are unreachable through the images under test, and unreachable
through this repo's writer as well -- ``mutate.rs`` refuses ``create_in_an_inline_dir`` and has no
special-file creation.

This script therefore *re-encodes* an existing, oracle-verified image:

  * the root directory and ``/sub/deep`` are rewritten as inline dentry blocks in their inodes, from
    their own existing dentry blocks -- no entry is invented, only its placement changes;
  * with ``--fifo``, the ``/empty`` entry becomes ``/fifo`` with ``F2FS_FT_FIFO`` and its inode's
    ``i_mode`` becomes ``S_IFIFO|0664``, which is what a real ``mknod`` would have produced.

The geometry is derived here from the format's own macros (and from
``crates/f2fs-core/src/layout.rs``), and the *result* is validated by two independent readers: this
script's parser below, and the Rust oracle (``f2fsnt ls`` / ``stat`` / ``cat``).  The hash
implementation is checked against every hash code already stored in the image before it is trusted
for the one entry it has to compute.

Usage:
  make-inline-dentry-image.py --out /var/tmp/inline.img [--in oracle/img/f2fs-base.img] [--fifo]
"""

import argparse
import struct
import sys

BLK = 4096
SIZE_OF_DIR_ENTRY = 11
F2FS_SLOT_LEN = 8
NR_DENTRY_IN_BLOCK = (8 * BLK) // ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * 8 + 1)  # 214
SIZE_OF_DENTRY_BITMAP = (NR_DENTRY_IN_BLOCK + 7) // 8                             # 27
SIZE_OF_RESERVED = BLK - ((SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * NR_DENTRY_IN_BLOCK
                          + SIZE_OF_DENTRY_BITMAP)                                # 3
DENTRY_OFF = SIZE_OF_DENTRY_BITMAP + SIZE_OF_RESERVED                              # 30
FILENAME_OFF = DENTRY_OFF + NR_DENTRY_IN_BLOCK * SIZE_OF_DIR_ENTRY                 # 2384

OFFSET_OF_END_OF_I_EXT = 360
DEF_ADDRS_PER_INODE = 923
DEF_INLINE_RESERVED_SIZE = 1
DEFAULT_INLINE_XATTR_ADDRS = 50

INLINE_XATTR = 0x01
INLINE_DATA = 0x02
INLINE_DENTRY = 0x04
EXTRA_ATTR = 0x20

FT_REG_FILE = 1
FT_DIR = 2
FT_FIFO = 5
FT_SYMLINK = 7

S_IFMT = 0xF000
S_IFIFO = 0x1000
S_IFDIR = 0x4000


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def put16(b, o, v):
    struct.pack_into("<H", b, o, v)


def put32(b, o, v):
    struct.pack_into("<I", b, o, v)


# --- the directory-entry hash, ported from fs/f2fs/hash.c (TEA_hash_name) -----------------------
TEA_DELTA = 0x9E3779B9
TEA_SEED = (0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476)


def str2hashbuf(msg, length, num):
    pad = length | (length << 8)
    pad |= pad << 16
    val = pad
    out = [0, 0, 0, 0]
    w = 0
    for i, byte in enumerate(msg[: num * 4]):
        if i % 4 == 0:
            val = pad
        val = (byte + (val << 8)) & 0xFFFFFFFF
        if i % 4 == 3:
            out[w] = val
            w += 1
            val = pad
            num -= 1
    num -= 1
    if num >= 0 and w < 4:
        out[w] = val
        w += 1
    while True:
        num -= 1
        if num < 0:
            break
        if w < 4:
            out[w] = pad
            w += 1
    return out


def tea_hash_name(name):
    buf = list(TEA_SEED)
    off = 0
    length = len(name)
    while True:
        chunk = name[off:]
        inp = str2hashbuf(chunk, length, 4)
        s = 0
        b0, b1 = buf[0], buf[1]
        a, b, c, d = inp
        for _ in range(16):
            s = (s + TEA_DELTA) & 0xFFFFFFFF
            b0 = (b0 + (((b1 << 4) + a) & 0xFFFFFFFF ^ (b1 + s) & 0xFFFFFFFF
                        ^ ((b1 >> 5) + b) & 0xFFFFFFFF)) & 0xFFFFFFFF
            b1 = (b1 + (((b0 << 4) + c) & 0xFFFFFFFF ^ (b0 + s) & 0xFFFFFFFF
                        ^ ((b0 >> 5) + d) & 0xFFFFFFFF)) & 0xFFFFFFFF
        buf[0] = (buf[0] + b0) & 0xFFFFFFFF
        buf[1] = (buf[1] + b1) & 0xFFFFFFFF
        off += 16
        if length <= 16:
            break
        length -= 16
    return buf[0]


def dentry_hash(name):
    if name in (b".", b".."):
        return 0
    return tea_hash_name(name)


# --- dentry parsing / encoding ------------------------------------------------------------------
class Entry:
    __slots__ = ("hash", "ino", "name", "file_type")

    def __init__(self, h, ino, name, ft):
        self.hash = h
        self.ino = ino
        self.name = name
        self.file_type = ft

    def key(self):
        return (self.name, self.ino, self.file_type)


def parse_block_entries(blk):
    out = []
    slot = 0
    while slot < NR_DENTRY_IN_BLOCK:
        if not (blk[slot >> 3] >> (slot & 7)) & 1:
            slot += 1
            continue
        off = DENTRY_OFF + slot * SIZE_OF_DIR_ENTRY
        h, ino, nlen, ft = u32(blk, off), u32(blk, off + 4), u16(blk, off + 8), blk[off + 10]
        if nlen == 0:
            slot += 1
            continue
        noff = FILENAME_OFF + slot * F2FS_SLOT_LEN
        out.append(Entry(h, ino, blk[noff:noff + nlen], ft))
        slot += (nlen + F2FS_SLOT_LEN - 1) // F2FS_SLOT_LEN
    return out


def inline_geometry(i_inline, i_mode, i_addr0, feature):
    """MAX_INLINE_DATA and friends, exactly as layout.rs derives them."""
    extra_units = (i_addr0 & 0xFFFF) // 4 if (i_inline & EXTRA_ATTR) else 0
    if not (i_inline & INLINE_XATTR):
        xattr = 0
    elif feature & 0x40:  # FLEXIBLE_INLINE_XATTR
        xattr = i_addr0 >> 16
    else:
        xattr = DEFAULT_INLINE_XATTR_ADDRS
    assert extra_units + xattr < DEF_ADDRS_PER_INODE
    addrs = DEF_ADDRS_PER_INODE - extra_units - xattr
    mid = 4 * (addrs - DEF_INLINE_RESERVED_SIZE)
    unit = SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN
    nr = (mid * 8) // (unit * 8 + 1)
    bitmap = (nr + 7) // 8
    reserved = mid - (unit * nr + bitmap)
    dentry_off = bitmap + reserved
    filename_off = dentry_off + nr * SIZE_OF_DIR_ENTRY
    area_off = OFFSET_OF_END_OF_I_EXT + 4 * (extra_units + 1)
    return dict(mid=mid, nr=nr, bitmap=bitmap, reserved=reserved, dentry_off=dentry_off,
                filename_off=filename_off, area_off=area_off, xattr=xattr, extra=extra_units)


def encode_inline(entries, geo):
    area = bytearray(geo["mid"])
    slot = 0
    for e in entries:
        assert slot + (len(e.name) + 7) // 8 <= geo["nr"], "inline area is too small"
        area[slot >> 3] |= 1 << (slot & 7)
        off = geo["dentry_off"] + slot * SIZE_OF_DIR_ENTRY
        put32(area, off, e.hash)
        put32(area, off + 4, e.ino)
        put16(area, off + 8, len(e.name))
        area[off + 10] = e.file_type
        noff = geo["filename_off"] + slot * F2FS_SLOT_LEN
        area[noff:noff + len(e.name)] = e.name
        slot += (len(e.name) + F2FS_SLOT_LEN - 1) // F2FS_SLOT_LEN
    return area, slot


def parse_inline_entries(data, geo):
    out = []
    slot = 0
    while slot < geo["nr"]:
        if not (data[slot >> 3] >> (slot & 7)) & 1:
            slot += 1
            continue
        off = geo["dentry_off"] + slot * SIZE_OF_DIR_ENTRY
        h, ino, nlen, ft = u32(data, off), u32(data, off + 4), u16(data, off + 8), data[off + 10]
        if nlen == 0:
            slot += 1
            continue
        noff = geo["filename_off"] + slot * F2FS_SLOT_LEN
        out.append(Entry(h, ino, data[noff:noff + nlen], ft))
        slot += (nlen + F2FS_SLOT_LEN - 1) // F2FS_SLOT_LEN
    return out


# --- image access ------------------------------------------------------------------------------
class Image:
    def __init__(self, path):
        self.f = open(path, "r+b")
        self.f.seek(1024)
        sb = self.f.read(BLK)
        assert u32(sb, 0) == 0xF2F52010, "not an f2fs image"
        self.main = u32(sb, 0x5C)
        self.block_count = u64(sb, 0x24)
        self.feature = u32(sb, 2180)
        self.sb = sb

    def read(self, blk, n=BLK):
        self.f.seek(blk * BLK)
        data = self.f.read(n)
        assert len(data) == n, "short read at block %d" % blk
        return data

    def write(self, blk, data):
        self.f.seek(blk * BLK)
        self.f.write(data)

    def find_inode_block(self, ino):
        """Inode blocks are the nodes whose footer nid equals their owner inode number."""
        blk = self.main
        while blk < self.block_count:
            b = self.read(blk)
            if u32(b, 4072) == ino and u32(b, 4076) == ino:
                return blk
            blk += 1
        raise SystemExit("inode %d not found in the main area" % ino)


def read_dir_entries(img, inode):
    """The entries of `inode`, from its inline area or its dentry block."""
    i_inline = inode[3]
    if i_inline & INLINE_DENTRY:
        geo = inline_geometry(i_inline, u16(inode, 0), u32(inode, 360), img.feature)
        area = inode[geo["area_off"]:geo["area_off"] + geo["mid"]]
        return parse_inline_entries(area, geo), None
    addr = u32(inode, 360)
    assert addr != 0, "a block directory with no dentry block"
    return parse_block_entries(img.read(addr)), addr


def convert(img, ino, expected, xattr_hint=None):
    blk = img.find_inode_block(ino)
    inode = bytearray(img.read(blk))
    entries, old_addr = read_dir_entries(img, inode)

    # The hash implementation must reproduce every stored hash before it may compute a new one.
    for e in entries:
        assert dentry_hash(e.name) == e.hash, \
            "hash mismatch for %r: %08x != %08x" % (e.name, dentry_hash(e.name), e.hash)

    i_inline = inode[3]
    assert u16(inode, 0) & S_IFMT == S_IFDIR, "inode %d is not a directory" % ino
    geo = inline_geometry(i_inline | INLINE_DENTRY, u16(inode, 0), u32(inode, 360), img.feature)
    area, slots = encode_inline(entries, geo)
    inode[3] = i_inline | INLINE_DENTRY
    # `i_addr[0]` is no longer a block pointer.  Its high half is `i_inline_xattr_size`, which the
    # kernel reads only on a FLEXIBLE_INLINE_XATTR volume and otherwise ignores (it assumes 50).
    # Writing the effective value there is legal on-disk data and lets a reader that (incorrectly)
    # trusts the field agree with one that applies the kernel's rule -- see --xattr-hint.
    put32(inode, 360, 0 if xattr_hint is None else (xattr_hint & 0xFFFF) << 16)
    start = geo["area_off"]
    assert start + geo["mid"] <= 4072, "the inline area would overrun the node footer"
    inode[start:start + geo["mid"]] = area
    img.write(blk, bytes(inode))

    # Re-read what we just wrote and prove the entry set is unchanged.
    again, _ = read_dir_entries(img, inode)
    assert [e.key() for e in again] == [e.key() for e in entries], "re-encoding changed the entries"
    print("inline dir: ino=%-4d was block %s, now %d slots (%d bytes: bitmap %d, reserved %d, "
          "dentry@%d, filename@%d), %d entries, %d slots used"
          % (ino, old_addr, geo["nr"], geo["mid"], geo["bitmap"], geo["reserved"],
             geo["dentry_off"], geo["filename_off"], len(entries), slots))
    return entries


def make_case_twin(img, root_ino):
    """Rename one entry so two names fold to the same string: a case-folding tie-break probe.

    `/hello.txt` (ino 8) already exists; renaming `/tiny.txt` to `hello.TXT` gives a second entry
    that folds onto the same name.  The documented rule is "lexicographically smallest, and
    deterministic" -- `hello.TXT` wins over `hello.txt` because 'T' (0x54) < 't' (0x74) -- while a
    slot-order reader would return `hello.txt`.  The two rules differ on exactly this image.
    """
    blk = img.find_inode_block(root_ino)
    inode = bytearray(img.read(blk))
    i_inline = inode[3]
    geo = inline_geometry(i_inline, u16(inode, 0), u32(inode, 360), img.feature)
    if i_inline & INLINE_DENTRY:
        area = bytearray(inode[geo["area_off"]:geo["area_off"] + geo["mid"]])
        entries = parse_inline_entries(bytes(area), geo)
    else:
        entries = parse_block_entries(img.read(u32(inode, 360)))

    target = next((e for e in entries if e.name == b"tiny.txt"), None)
    if target is None:
        raise SystemExit("no /tiny.txt entry to rename")
    target.name = b"hello.TXT"
    target.hash = dentry_hash(target.name)

    if i_inline & INLINE_DENTRY:
        area, slots = encode_inline(entries, geo)
        inode[geo["area_off"]:geo["area_off"] + geo["mid"]] = area
        img.write(blk, bytes(inode))
    else:
        blkdata = bytearray(BLK)
        slot = 0
        for e in entries:
            blkdata[slot >> 3] |= 1 << (slot & 7)
            off = DENTRY_OFF + slot * SIZE_OF_DIR_ENTRY
            put32(blkdata, off, e.hash)
            put32(blkdata, off + 4, e.ino)
            put16(blkdata, off + 8, len(e.name))
            blkdata[off + 10] = e.file_type
            noff = FILENAME_OFF + slot * F2FS_SLOT_LEN
            blkdata[noff:noff + len(e.name)] = e.name
            slot += (len(e.name) + F2FS_SLOT_LEN - 1) // F2FS_SLOT_LEN
        img.write(u32(inode, 360), bytes(blkdata))
    # The inode is unchanged: it is still the 8-byte file formerly called tiny.txt.
    order = [e.name.decode("utf-8", "replace") for e in entries]
    print("case twin: /tiny.txt -> /hello.TXT (ino %d); fold-equal entries in slot order: %s"
          % (target.ino, [n for n in order if n.lower() == "hello.txt"]))
    return target.ino


def make_fifo(img, root_ino):
    """Rename the `/empty` entry to `/fifo` with F2FS_FT_FIFO and make its inode a FIFO."""
    blk = img.find_inode_block(root_ino)
    inode = bytearray(img.read(blk))
    i_inline = inode[3]
    geo = inline_geometry(i_inline, u16(inode, 0), u32(inode, 360), img.feature)
    if i_inline & INLINE_DENTRY:
        area = bytearray(inode[geo["area_off"]:geo["area_off"] + geo["mid"]])
        entries = parse_inline_entries(bytes(area), geo)
    else:
        entries = parse_block_entries(img.read(u32(inode, 360)))

    target = next((e for e in entries if e.name == b"empty"), None)
    if target is None:
        raise SystemExit("no /empty entry to turn into a FIFO")
    target.name = b"fifo"
    target.file_type = FT_FIFO
    target.hash = dentry_hash(b"fifo")

    if i_inline & INLINE_DENTRY:
        area, slots = encode_inline(entries, geo)
        inode[geo["area_off"]:geo["area_off"] + geo["mid"]] = area
        img.write(blk, bytes(inode))
    else:
        # Rebuild the dentry block from scratch: the entry list is the whole content.
        blkdata = bytearray(BLK)
        slot = 0
        for e in entries:
            blkdata[slot >> 3] |= 1 << (slot & 7)
            off = DENTRY_OFF + slot * SIZE_OF_DIR_ENTRY
            put32(blkdata, off, e.hash)
            put32(blkdata, off + 4, e.ino)
            put16(blkdata, off + 8, len(e.name))
            blkdata[off + 10] = e.file_type
            noff = FILENAME_OFF + slot * F2FS_SLOT_LEN
            blkdata[noff:noff + len(e.name)] = e.name
            slot += (len(e.name) + F2FS_SLOT_LEN - 1) // F2FS_SLOT_LEN
        img.write(u32(inode, 360), bytes(blkdata))

    # The inode behind the entry: mode becomes S_IFIFO|0664, size stays 0.
    iblk = img.find_inode_block(target.ino)
    live = bytearray(img.read(iblk))
    put16(live, 0, S_IFIFO | 0o664)
    img.write(iblk, bytes(live))
    print("fifo entry: ino=%d mode 0100664 -> 0%o (S_IFIFO|0664), entry file_type=%d"
          % (target.ino, S_IFIFO | 0o664, FT_FIFO))
    return target.ino


def refuse_to_write_into_oracle_img(dst):
    """`oracle/img` is generated by the host test's `ensure_image`; nothing here may write into it.

    The fixtures this script produces are scratch images for one test run -- 256 MiB each -- so they
    belong in a scratch directory (the repo's own documentation uses /var/tmp for this), not in a
    tree another workstream regenerates.
    """
    import os
    d = os.path.abspath(dst)
    for bad in ("oracle/img", "oracle/logs"):
        root = os.path.abspath(bad) + os.sep
        if d.startswith(root) or d == root.rstrip(os.sep):
            raise SystemExit("refusing to write %s into %s (generated by the host tests); "
                             "use --out /var/tmp/<name>.img" % (dst, bad))

def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--in", dest="src", default="oracle/img/f2fs-base.img")
    ap.add_argument("--out", dest="dst", required=True)
    ap.add_argument("--fifo", action="store_true", help="also turn /empty into a FIFO entry")
    ap.add_argument("--case-twin", action="store_true",
                    help="also rename /tiny.txt to hello.TXT, so two names fold to the same string")
    ap.add_argument("--xattr-hint", type=int, default=None, metavar="N",
                    help="store N in the high half of i_addr[0] (i_inline_xattr_size). The kernel "
                         "ignores it without FLEXIBLE_INLINE_XATTR, but a reader that trusts the "
                         "field instead of applying the kernel's default of 50 then agrees; used to "
                         "build an oracle-compatible twin of the realistic image")
    ap.add_argument("--root", type=int, default=3)
    ap.add_argument("--deep", type=int, default=632)
    args = ap.parse_args()

    refuse_to_write_into_oracle_img(args.dst)
    with open(args.src, "rb") as f:
        data = f.read()
    with open(args.dst, "wb") as f:
        f.write(data)

    img = Image(args.dst)
    # Root carries no inline xattr; /sub/deep does, so the two geometry variants are both covered.
    convert(img, args.root, None, args.xattr_hint)
    try:
        convert(img, args.deep, None, args.xattr_hint)
    except SystemExit as exc:
        print("note: /sub/deep (ino %d) skipped: %s" % (args.deep, exc))
    if args.fifo:
        make_fifo(img, args.root)
    if args.case_twin:
        make_case_twin(img, args.root)
    img.f.close()
    print("wrote %s (%d blocks, feature 0x%08x)" % (args.dst, img.block_count, img.feature))
    return 0


if __name__ == "__main__":
    sys.exit(main())
