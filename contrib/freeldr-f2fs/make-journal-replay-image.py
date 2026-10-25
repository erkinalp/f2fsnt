#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Build a test image whose NAT journal is authoritative -- i.e. a dirty volume.

Why this exists
---------------
The boot reader replays the checkpoint's NAT journal, and *no* image under ``oracle/img`` exercises
that path: every one of them was cleanly unmounted, so their journals are empty (verified: the
journal count word at the location ``Checkpoint::journal_location`` names is 0 for the bare
``mkfs.f2fs`` volume and for the ``sload.f2fs`` volume).  A reader that ignores the journal therefore
still passes every test, which is exactly the bug the boot documentation warns about.

This script turns a clean image into the shape a crash leaves behind:

  * one NAT journal entry is written into the checkpoint pack, naming the root inode's *correct*
    block address;
  * both copies of the NAT *area* entry for that node id are pointed at a block that is not the
    inode (same main area, wrong footer);
  * neither the checkpoint page nor the summary block carries a checksum over this region that a
    reader verifies, so no CRC has to be forged -- but the CRC of the checkpoint pages is verified
    here anyway, both before and after, so a broken image cannot be mistaken for a good one.

Result: a reader that replays the journal resolves ``/``; a reader that does not goes to the NAT
area, reads a block whose footer names another node, and must fail.  Both readers here (the C
reader and the Rust oracle, which replays the journal too) are expected to succeed, so the pair
proves the journal path rather than merely "it did not crash".

Usage:  make-journal-replay-image.py --out /var/tmp/journal.img [--in oracle/img/f2fs-base.img]
"""

import argparse
import struct
import sys

BLK = 4096
BLK_PER_SEG_OFF = 0x14
CP_BLKADDR_OFF = 0x4C
NAT_BLKADDR_OFF = 0x54
MAIN_BLKADDR_OFF = 0x5C
BLOCK_COUNT_OFF = 0x24

CKPT_FLAGS_OFF = 0x84
PACK_START_SUM_OFF = 0x8C
SIT_BITMAP_OFF = 0x9C
NAT_BITMAP_OFF = 0xA0
CHKSUM_OFF_OFF = 0xA4

CP_COMPACT_SUM_FLAG = 0x00000004
SUM_JOURNAL_OFF = 3584
NAT_ENTRY_PER_BLOCK = 455
NAT_ENTRY_SIZE = 9

SUPER_MAGIC = 0xF2F52010


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def f2fs_crc(data):
    """`f2fs_crc32(F2FS_SUPER_MAGIC, buf, len)`: reflected CRC-32, no final xor."""
    crc = SUPER_MAGIC
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ (0xEDB88320 if crc & 1 else 0)
    return crc & 0xFFFFFFFF


class Image:
    def __init__(self, path):
        self.f = open(path, "r+b")
        self.f.seek(1024)
        self.sb = self.f.read(BLK)
        assert u32(self.sb, 0) == SUPER_MAGIC, "not an f2fs image"
        self.log_bps = u32(self.sb, BLK_PER_SEG_OFF)
        self.bps = 1 << self.log_bps
        self.cp = u32(self.sb, CP_BLKADDR_OFF)
        self.nat = u32(self.sb, NAT_BLKADDR_OFF)
        self.main = u32(self.sb, MAIN_BLKADDR_OFF)
        self.block_count = u64(self.sb, BLOCK_COUNT_OFF)

    def read(self, blk, n=BLK):
        self.f.seek(blk * BLK)
        data = self.f.read(n)
        assert len(data) == n
        return data

    def write(self, blk, data, off=0):
        self.f.seek(blk * BLK + off)
        self.f.write(data)

    def find_inode_block(self, ino):
        blk = self.main
        while blk < self.block_count:
            b = self.read(blk)
            if u32(b, 4072) == ino and u32(b, 4076) == ino:
                return blk
            blk += 1
        raise SystemExit("inode %d not found" % ino)

    def nat_pair_base(self, index):
        return self.nat + ((index >> self.log_bps) << (self.log_bps + 1)) + \
            (index & (self.bps - 1))

    def check_pack_crc(self, pack):
        """Returns (ok, version).  A pack's checksum covers its own block up to checksum_offset."""
        c = self.read(pack)
        off = u32(c, CHKSUM_OFF_OFF)
        stored = u32(c, off)
        calc = f2fs_crc(c[:off])
        return stored == calc, u64(c, 0), off


def parse_pack(img, pack):
    c = img.read(pack)
    flags = u32(c, CKPT_FLAGS_OFF)
    start_sum = u32(c, PACK_START_SUM_OFF)
    return dict(addr=pack, flags=flags, start_sum=start_sum,
                journal_off=0 if flags & CP_COMPACT_SUM_FLAG else SUM_JOURNAL_OFF,
                version=u64(c, 0), nat_bm=u32(c, NAT_BITMAP_OFF),
                sit_bm=u32(c, SIT_BITMAP_OFF))


def write_journal(img, pack, entries):
    """Write a NAT journal into a pack, at the location `journal_location` says."""
    body = bytearray()
    body += struct.pack("<H", len(entries))
    for nid, ver, ino, addr in entries:
        body += struct.pack("<I", nid) + bytes([ver]) + struct.pack("<I", ino) + \
                struct.pack("<I", addr)
    blk = pack["addr"] + pack["start_sum"]
    img.write(blk, bytes(body), pack["journal_off"])
    print("  journal: n=%d at block %d offset %d (pack flags 0x%x)"
          % (len(entries), blk, pack["journal_off"], pack["flags"]))


def poison_nat(img, nid, wrong_addr):
    """Point every copy of `nid`'s NAT entry at `wrong_addr` (a block that is not that node)."""
    index = nid // NAT_ENTRY_PER_BLOCK
    base = img.nat_pair_base(index)
    ent = (nid % NAT_ENTRY_PER_BLOCK) * NAT_ENTRY_SIZE
    for copy in range(2):
        blk = base + copy * img.bps
        b = bytearray(img.read(blk))
        before = u32(b, ent + 5)
        struct.pack_into("<I", b, ent + 5, wrong_addr)
        img.write(blk, bytes(b))
        print("  NAT: copy %d block %d entry for nid %d: %d -> %d"
              % (copy, blk, nid, before, wrong_addr))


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
    ap.add_argument("--ino", type=int, default=3)
    args = ap.parse_args()

    refuse_to_write_into_oracle_img(args.dst)
    with open(args.src, "rb") as f:
        data = f.read()
    with open(args.dst, "wb") as f:
        f.write(data)

    img = Image(args.dst)
    print("root inode %d lives at block %d" % (args.ino, img.find_inode_block(args.ino)))

    packs = []
    for addr in (img.cp, img.cp + img.bps):
        ok, ver, off = img.check_pack_crc(addr)
        packs.append((addr, ok, ver, off))
        print("pack at %d: crc %s, version %d, checksum_offset %d"
              % (addr, "OK" if ok else "BAD", ver, off))
        assert ok, "the source image's own checkpoint CRC does not verify; refusing to build on it"

    chosen = max(packs, key=lambda p: p[2])          # newest wins; ties keep the first (pack One)
    root_blk = img.find_inode_block(args.ino)

    # Poison the NAT area first, so the journal really is the only remaining source of truth.
    wrong = root_blk + 1
    footer = struct.unpack_from("<II", img.read(wrong), 4072)
    assert footer != (args.ino, args.ino), "the chosen 'wrong' block happens to be the inode"
    poison_nat(img, args.ino, wrong)

    for addr, _ok, _ver, _off in packs:
        pack = parse_pack(img, addr)
        write_journal(img, pack, [(args.ino, 0, args.ino, root_blk)])

    for addr, _ok, _ver, _off in packs:
        ok, _v, _o = img.check_pack_crc(addr)
        assert ok, "the checkpoint CRC no longer verifies at %d" % addr
    img.f.close()

    print("wrote %s: nid %d now resolves only through the checkpoint NAT journal" % (args.dst, args.ino))
    return 0


if __name__ == "__main__":
    sys.exit(main())
