#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""FAT16 image builder/reader and MBR disk assembler for the E2E boot harness.

Why this file exists
--------------------
The E2E harness has to lay down a BIOS-bootable disk: an MBR, a FAT boot partition
holding FreeLoader + freeldr.ini, and a second partition holding the payload.  The
host has no mtools (`mcopy`/`mdir`/`mformat` are all absent) and no loop-mount
privilege, so the plumbing is done here with the standard library only.

Scope, stated rather than implied
---------------------------------
* **Writer**: FAT16 and FAT32, 8.3 names only, no long-file-name entries, no timestamps
  newer than the fixed epoch below.  FAT32 exists here because that is what the reference
  LiberNT ESP uses and what FreeLoader's fat32.S boot sector expects.
* **VBR install**: the assembled boot sector replaces the volume's first sector and its BPB.
  A multi-sector VBR (FreeLoader's fat32.S is 1024 bytes) is written the way its own code
  expects to find it, which is *not* "the next sector": fat32.S does

      mov eax, 0x0e ; add eax, HiddenSectors ; read 1 sector -> 0000:7E00 ; jmp 7E00

  so the helper must sit at *absolute* LBA hidden_sectors + 14, and the BPB's hidden-sectors
  field must therefore hold the partition's start LBA.  Getting that field wrong is silent:
  the read lands in the MBR gap, 0000:7E00 stays zeroed, and the machine jumps into zeros.
  (The reference LiberNT ESP has the same helper at its partition-relative sector 14.)  That is enough for a boot partition
  (FREELDR.SYS, ROSLOAD.EXE, FREELDR.INI) and a payload partition, and it keeps the
  images byte-reproducible.  A name that is not 8.3 is a hard error, never silently
  mangled: a mangled name would make a boot failure look like a filesystem bug.
* **Reader**: FAT12/FAT16/FAT32, read-only, 8.3 + VFAT long names (long names are
  read for display because ReactOS installs use them; they are never written).
* No sparse files, no fragmented-file API: files are written contiguously in a
  canonical (sorted) order, so two runs produce identical images.

Determinism: volume serial, timestamps and cluster allocation are all fixed, so
`--out` images built from the same inputs are byte-identical.  The harness relies on
that to make a red run comparable to a green one.

Commands
--------
  fat-mk   --out IMG --size-mib N [--fat 16|32] [--hidden SECTORS]
           [--cluster-sectors K] [--label LBL]
           [--vbr FILE] [--add HOSTFILE:/DOS/PATH ...] [--add-dir HOSTDIR:/DOS/PATH]
  fat-ls   IMG [PATH]
  fat-stat IMG PATH                                 (exit 1 if the path is absent)
  fat-get  IMG PATH OUTFILE
  mbr-mk   --out IMG --size-mib N --mbr-code FILE
           --part START,COUNT,TYPE,ACTIVE ...      (start/count in 512-byte sectors)
  part-put --disk IMG --part N --image PART.IMG     (copy a whole partition image in)
  parts    IMG                                      (print the partition table)
  self-test

Everything is 512-byte sectors, which is what both the FreeLoader boot code and
QEMU's IDE emulation assume.
"""

import argparse
import os
import struct
import sys

SECTOR = 512
# Fixed, deterministic metadata.  A boot fixture has no use for real timestamps.
FAT_DATE = ((2026 - 1980) << 9) | (1 << 5) | 1   # 2026-01-01
FAT_TIME = 0                                      # 00:00:00
VOLUME_SERIAL = 0xE2E0B007
ATTR_READONLY = 0x01
ATTR_DIRECTORY = 0x10
ATTR_ARCHIVE = 0x20
ATTR_VOLUME_ID = 0x08
ATTR_LFN = 0x0F
# FreeLoader's fat32.S reads its second-stage helper from absolute LBA hidden+14.
VBR_HELPER_SECTOR = 14

SHORT_OK = set(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!#$%&'()-@^_`{}~")


class ImageError(Exception):
    pass


# ---------------------------------------------------------------------------
# 8.3 names
# ---------------------------------------------------------------------------

def name_to_short(name):
    """'system32' / 'ntoskrnl.exe' -> b'SYSTEM32   ' / b'NTOSKRNL EXE'.

    Raises instead of mangling: a boot fixture must not silently differ from
    what freeldr.ini says.
    """
    name = name.strip()
    if name in (".", ".."):
        return name.upper().ljust(11).encode("ascii")
    if "." in name:
        base, _, ext = name.rpartition(".")
    else:
        base, ext = name, ""
    base = base.upper()
    ext = ext.upper()
    if not base:
        raise ImageError("empty base name in %r" % name)
    if len(base) > 8 or len(ext) > 3:
        raise ImageError(
            "not an 8.3 name: %r (base=%r ext=%r); this writer does not emit LFN entries"
            % (name, base, ext))
    for ch in (base + ext).encode("ascii", "replace"):
        if ch not in SHORT_OK:
            raise ImageError("character %r not allowed in 8.3 name %r" % (chr(ch), name))
    return base.ljust(8).encode("ascii") + ext.ljust(3).encode("ascii")


def short_to_name(raw):
    """b'NTOSKRNL EXE' -> 'NTOSKRNL.EXE' (the writer's canonical form)."""
    base = raw[0:8].decode("ascii", "replace").rstrip()
    ext = raw[8:11].decode("ascii", "replace").rstrip()
    return base + ("." + ext if ext else "")


# ---------------------------------------------------------------------------
# Volume geometry
# ---------------------------------------------------------------------------

class Geometry:
    """Geometry for a FAT16 or FAT32 volume.  `fat_bits` decides which fields matter."""

    def __init__(self, total_sectors, cluster_sectors, fat_bits=16, reserved=None,
                 nfats=2, root_entries=None):
        self.bytes_per_sector = SECTOR
        self.fat_bits = fat_bits
        self.cluster_sectors = cluster_sectors
        self.reserved = (4 if fat_bits == 16 else 32) if reserved is None else reserved
        self.nfats = nfats
        self.root_entries = (512 if fat_bits == 16 else 0) if root_entries is None else root_entries
        self.total_sectors = total_sectors
        self.root_dir_sectors = (self.root_entries * 32 + SECTOR - 1) // SECTOR
        entry_bytes = 2 if fat_bits == 16 else 4
        fatsz = 1
        for _ in range(24):
            avail = total_sectors - self.reserved - nfats * fatsz - self.root_dir_sectors
            clusters = avail // cluster_sectors
            need = ((clusters + 2) * entry_bytes + SECTOR - 1) // SECTOR
            if need == fatsz:
                break
            fatsz = need
        self.sectors_per_fat = fatsz
        self.data_sectors = (total_sectors - self.reserved - nfats * fatsz
                             - self.root_dir_sectors)
        self.cluster_count = self.data_sectors // cluster_sectors
        self.first_data_sector = self.reserved + nfats * fatsz + self.root_dir_sectors
        self.cluster_bytes = cluster_sectors * SECTOR
        if fat_bits == 16:
            if not (4085 <= self.cluster_count <= 65524):
                raise ImageError(
                    "FAT16 needs 4085..65524 clusters, got %d (size=%d sectors, "
                    "cluster=%d sectors); pick another --cluster-sectors"
                    % (self.cluster_count, total_sectors, cluster_sectors))
        else:
            # Deliberately not enforcing FAT32's 65525-cluster floor: mkfs.fat itself puts
            # 16 KiB clusters on a 64 MiB volume, which yields ~4095 clusters while the BPB
            # still says FAT32 (fatsz16 == 0, root_entries == 0).  The reference LiberNT ESP
            # is exactly such a volume, and FreeLoader's fat32.S boots it.
            if self.cluster_count < 512:
                raise ImageError(
                    "FAT32 volume of %d clusters is too small to be useful; use --fat 16"
                    % self.cluster_count)

    def cluster_offset(self, cluster):
        assert cluster >= 2, cluster
        return (self.first_data_sector + (cluster - 2) * self.cluster_sectors) * SECTOR

    def capacity_bytes(self):
        return self.cluster_count * self.cluster_bytes


def pick_cluster_sectors(total_sectors, fat_bits=16):
    """Smallest cluster size that keeps the volume inside the FAT range we accept."""
    if fat_bits == 16:
        for cs in (1, 2, 4, 8, 16, 32, 64):
            try:
                Geometry(total_sectors, cs, 16)
                return cs
            except ImageError:
                continue
        raise ImageError("volume of %d sectors cannot be a FAT16 volume" % total_sectors)
    # FAT32: keep the cluster count modest (a 4 KiB-cluster 64 MiB volume has ~16 000
    # clusters) instead of the 65525 threshold the spec asks for, for the reason above.
    for cs in (1, 2, 4, 8, 16, 32, 64):
        geo = Geometry(total_sectors, cs, 32)
        if geo.cluster_count <= 16384:
            return cs
    return 64


# ---------------------------------------------------------------------------
# The builder
# ---------------------------------------------------------------------------

class Node:
    def __init__(self, name, is_dir, data=b"", is_root=False):
        self.name = name              # 11-byte short name; None for the root
        self.is_root = is_root
        self.is_dir = is_dir
        self.data = data
        self.children = []
        self.cluster = 0
        self.size = 0

    def child(self, short):
        for c in self.children:
            if c.name == short:
                return c
        return None

    def add_path(self, relpath, data):
        """Create (or replace) a file at a '/'-or-'\\'-separated path."""
        parts = [p for p in relpath.replace("\\", "/").split("/") if p and p != "."]
        if not parts:
            raise ImageError("empty path")
        node = self
        for part in parts[:-1]:
            short = name_to_short(part)
            nxt = node.child(short)
            if nxt is None:
                nxt = Node(short, True)
                node.children.append(nxt)
            elif not nxt.is_dir:
                raise ImageError("path component %r is a file" % part)
            node = nxt
        short = name_to_short(parts[-1])
        existing = node.child(short)
        if existing is not None:
            if existing.is_dir:
                raise ImageError("%r already exists as a directory" % parts[-1])
            existing.data = data
            return existing
        n = Node(short, False, data)
        node.children.append(n)
        return n

    def mkdir_path(self, relpath):
        parts = [p for p in relpath.replace("\\", "/").split("/") if p and p != "."]
        node = self
        for part in parts:
            short = name_to_short(part)
            nxt = node.child(short)
            if nxt is None:
                nxt = Node(short, True)
                node.children.append(nxt)
            elif not nxt.is_dir:
                raise ImageError("%r is a file" % part)
            node = nxt
        return node


def build_volume(size_bytes, files, dirs=(), vbr=None, label="E2EBOOT", fat_bits=16,
                 geometry=None, hidden_sectors=0):
    """Return the bytes of a FAT16/FAT32 volume populated with `files` ([('/PATH', bytes)])."""
    total_sectors = size_bytes // SECTOR
    geo = geometry or Geometry(total_sectors,
                               pick_cluster_sectors(total_sectors, fat_bits), fat_bits)
    root = Node(None, True, is_root=True)
    for d in dirs:
        root.mkdir_path(d)
    for path, data in files:
        root.add_path(path, data)

    def ordered(node):
        """Depth-first, sorted: directories allocate before their children."""
        result = []
        for c in sorted(node.children, key=lambda n: n.name):
            if c.is_dir:
                result.append(c)
                result.extend(ordered(c))
            else:
                result.append(c)
        return result

    alloc_order = ([root] if geo.fat_bits == 32 else []) + ordered(root)

    next_cluster = 2
    fat = {}
    for node in alloc_order:
        if node.is_dir:
            entries = (0 if node.is_root else 2) + len(node.children)
            need = max(1, (entries * 32 + geo.cluster_bytes - 1) // geo.cluster_bytes)
        else:
            node.size = len(node.data)
            need = (len(node.data) + geo.cluster_bytes - 1) // geo.cluster_bytes
        if need == 0:
            node.cluster = 0
            continue
        node.cluster = next_cluster
        for i in range(need):
            fat[next_cluster + i] = (next_cluster + i + 1) if i != need - 1 else None
        next_cluster += need
    if next_cluster - 2 > geo.cluster_count:
        raise ImageError(
            "content needs %d clusters, volume has %d; grow the volume size"
            % (next_cluster - 2, geo.cluster_count))

    img = bytearray(geo.total_sectors * SECTOR)

    # --- boot sector -------------------------------------------------------
    bs = bytearray(SECTOR)
    if vbr is not None:
        if len(vbr) < SECTOR:
            raise ImageError("VBR image is %d bytes, expected %d" % (len(vbr), SECTOR))
        bs[:] = vbr[:SECTOR]
    # The BPB is *ours*: the VBR code reads it back from 0x7C00 at run time, so the template
    # inside an assembled boot sector must not survive.
    bs[0:3] = b"\xeb\x3c\x90" if geo.fat_bits == 16 else b"\xeb\x58\x90"
    bs[3:11] = (label[:8] or "E2EBOOT").ljust(8)[:8].encode("ascii")
    bs[11:13] = struct.pack("<H", SECTOR)
    bs[13] = geo.cluster_sectors
    bs[14:16] = struct.pack("<H", geo.reserved)
    bs[16] = geo.nfats
    bs[17:19] = struct.pack("<H", geo.root_entries)
    bs[21] = 0xF8
    bs[24:26] = struct.pack("<H", 63)      # sectors per track (nominal; LBA is used)
    bs[26:28] = struct.pack("<H", 16)      # heads
    # Hidden sectors = sectors before this volume on the disk, i.e. the partition start LBA.
    # Part of the FAT contract, and load-bearing for FreeLoader: its boot sectors compute
    # their absolute LBA reads as `sector + HiddenSectors`.
    bs[28:32] = struct.pack("<I", hidden_sectors)
    if geo.fat_bits == 16:
        if geo.total_sectors < 0x10000:
            bs[19:21] = struct.pack("<H", geo.total_sectors)
            bs[32:36] = struct.pack("<I", 0)
        else:
            bs[19:21] = struct.pack("<H", 0)
            bs[32:36] = struct.pack("<I", geo.total_sectors)
        bs[22:24] = struct.pack("<H", geo.sectors_per_fat)
        bs[36] = 0x80
        bs[38] = 0x29
        bs[39:43] = struct.pack("<I", VOLUME_SERIAL)
        bs[43:54] = (label or "E2EBOOT").upper()[:11].ljust(11).encode("ascii")
        bs[54:62] = b"FAT16   "
    else:
        bs[19:21] = struct.pack("<H", 0)
        bs[22:24] = struct.pack("<H", 0)
        bs[32:36] = struct.pack("<I", geo.total_sectors)
        bs[36:40] = struct.pack("<I", geo.sectors_per_fat)
        bs[40:42] = struct.pack("<H", 0)          # ext_flags: mirror both FATs
        bs[42:44] = struct.pack("<H", 0)          # fs version
        bs[44:48] = struct.pack("<I", 2)          # root cluster
        bs[48:50] = struct.pack("<H", 1)          # FSInfo sector
        bs[50:52] = struct.pack("<H", 6)          # backup boot sector
        bs[64] = 0x80
        bs[66] = 0x29
        bs[67:71] = struct.pack("<I", VOLUME_SERIAL)
        bs[71:82] = (label or "E2EBOOT").upper()[:11].ljust(11).encode("ascii")
        bs[82:90] = b"FAT32   "
    bs[510:512] = b"\x55\xaa"
    img[0:SECTOR] = bs
    vbr_extra = b""
    if vbr is not None and len(vbr) > SECTOR:
        vbr_extra = vbr[SECTOR:]
        helper_sectors = (len(vbr_extra) + SECTOR - 1) // SECTOR
        if geo.fat_bits != 32:
            raise ImageError("multi-sector VBR is only supported on FAT32 (fat32.S)")
        if geo.reserved < VBR_HELPER_SECTOR + helper_sectors:
            raise ImageError(
                "reserved sectors (%d) cannot hold the VBR helper at sector %d"
                % (geo.reserved, VBR_HELPER_SECTOR))
    if geo.fat_bits == 32:
        # Keep a backup boot sector where the BPB says it lives; harmless if unused.
        bs_copy = bytearray(bs)
        bs_copy[0:3] = b"\xeb\x58\x90"
        img[6 * SECTOR:7 * SECTOR] = bs_copy
        fsi = bytearray(SECTOR)
        struct.pack_into("<I", fsi, 0, 0x41615252)
        struct.pack_into("<I", fsi, 484, 0x61417272)
        free_count = geo.cluster_count - (next_cluster - 2)
        struct.pack_into("<I", fsi, 488, free_count)
        struct.pack_into("<I", fsi, 492, next_cluster)
        struct.pack_into("<I", fsi, 508, 0xAA550000)
        img[SECTOR:2 * SECTOR] = fsi
        if vbr_extra:
            # Where fat32.S itself looks for it (see the VBR install note at the top).
            off = VBR_HELPER_SECTOR * SECTOR
            img[off:off + len(vbr_extra)] = vbr_extra

    # --- FATs --------------------------------------------------------------
    fatsz_bytes = geo.sectors_per_fat * SECTOR
    fat_bytes = bytearray(fatsz_bytes)
    if geo.fat_bits == 16:
        struct.pack_into("<H", fat_bytes, 0, 0xFFF8)
        struct.pack_into("<H", fat_bytes, 2, 0xFFFF)
        for cl, nxt in fat.items():
            struct.pack_into("<H", fat_bytes, cl * 2, 0xFFFF if nxt is None else nxt)
    else:
        struct.pack_into("<I", fat_bytes, 0, 0x0FFFFFF8)
        struct.pack_into("<I", fat_bytes, 4, 0x0FFFFFFF)
        for cl, nxt in fat.items():
            struct.pack_into("<I", fat_bytes, cl * 4, 0x0FFFFFFF if nxt is None else nxt)
    for i in range(geo.nfats):
        off = (geo.reserved + i * geo.sectors_per_fat) * SECTOR
        img[off:off + fatsz_bytes] = fat_bytes

    # --- directory data ----------------------------------------------------
    def dir_entries(node, parent_cluster):
        out = bytearray()
        if not node.is_root:
            out += entry_for(node, parent_cluster, dot=True)
            out += entry_for(parent_cluster, 0, dotdot=True)
        for c in node.children:
            out += entry_for(c, node.cluster if c.is_dir else 0)
        return out

    def entry_for(target, parent_cluster, dot=False, dotdot=False):
        e = bytearray(32)
        if dot:
            e[0:11] = b".          "
            e[11] = ATTR_DIRECTORY
            cl = target.cluster
            struct.pack_into("<H", e, 26, cl & 0xFFFF)
            if geo.fat_bits == 32:
                struct.pack_into("<H", e, 20, (cl >> 16) & 0xFFFF)
            return bytes(e)
        if dotdot:
            e[0:11] = b"..         "
            e[11] = ATTR_DIRECTORY
            cl = 0 if parent_cluster == 0 else parent_cluster
            struct.pack_into("<H", e, 26, cl & 0xFFFF)
            if geo.fat_bits == 32:
                struct.pack_into("<H", e, 20, (cl >> 16) & 0xFFFF)
            return bytes(e)
        e[0:11] = target.name
        e[11] = ATTR_DIRECTORY if target.is_dir else ATTR_ARCHIVE
        struct.pack_into("<H", e, 14, FAT_TIME)
        struct.pack_into("<H", e, 16, FAT_DATE)
        struct.pack_into("<H", e, 18, FAT_DATE)
        struct.pack_into("<H", e, 22, FAT_TIME)
        struct.pack_into("<H", e, 24, FAT_DATE)
        struct.pack_into("<H", e, 26, target.cluster & 0xFFFF)
        if geo.fat_bits == 32:
            struct.pack_into("<H", e, 20, (target.cluster >> 16) & 0xFFFF)
        struct.pack_into("<I", e, 28, target.size)
        return bytes(e)

    if geo.fat_bits == 16:
        root_off = (geo.reserved + geo.nfats * geo.sectors_per_fat) * SECTOR
        root_bytes = dir_entries(root, 0)
        if len(root_bytes) > geo.root_dir_sectors * SECTOR:
            raise ImageError("root directory needs %d bytes, area is %d"
                             % (len(root_bytes), geo.root_dir_sectors * SECTOR))
        img[root_off:root_off + len(root_bytes)] = root_bytes

    for node in alloc_order:
        if node.cluster == 0:
            continue
        off = geo.cluster_offset(node.cluster)
        if node.is_dir:
            data = dir_entries(node, 0)
            if len(data) > geo.cluster_bytes:
                raise ImageError("directory %r spills past one cluster" % node.name)
            img[off:off + len(data)] = data
        else:
            img[off:off + len(node.data)] = node.data

    return bytes(img), geo, root


def build_fat16(size_bytes, files, dirs=(), vbr=None, label="E2EBOOT", geometry=None):
    """FAT16 convenience wrapper (kept for the self-test and for payload partitions)."""
    return build_volume(size_bytes, files, dirs, vbr, label, 16, geometry)


# ---------------------------------------------------------------------------
# Reader (FAT12/16/32, read-only)
# ---------------------------------------------------------------------------

class Reader:
    def __init__(self, path, offset=0):
        self.f = open(path, "rb")
        self.offset = offset
        self.f.seek(offset)
        bs = self.f.read(SECTOR)
        if len(bs) < SECTOR or bs[510:512] != b"\x55\xaa":
            raise ImageError("%s: no 0xAA55 boot signature at offset %d" % (path, offset))
        self.bps, self.spc, self.reserved, self.nfats = struct.unpack_from("<HBHB", bs, 11)
        self.root_entries = struct.unpack_from("<H", bs, 17)[0]
        tot16 = struct.unpack_from("<H", bs, 19)[0]
        fatsz16 = struct.unpack_from("<H", bs, 22)[0]
        self.fatsz = fatsz16
        tot32 = struct.unpack_from("<I", bs, 32)[0]
        self.total_sectors = tot16 or tot32
        self.root_clus = struct.unpack_from("<I", bs, 44)[0]
        if self.fatsz == 0:  # FAT32
            self.fatsz = struct.unpack_from("<I", bs, 36)[0]
        self.root_dir_sectors = (self.root_entries * 32 + self.bps - 1) // self.bps
        data = self.total_sectors - self.reserved - self.nfats * self.fatsz - self.root_dir_sectors
        clusters = data // self.spc
        # The BPB decides the FAT type, not the cluster count: mkfs.fat will happily put
        # 16 KiB clusters on a small volume, which keeps the count in the FAT16 range while
        # the volume is FAT32 in every structural way (fatsz16 == 0, root_entries == 0).
        if fatsz16 == 0 and self.root_entries == 0:
            self.fat_bits = 32
        elif clusters < 4085:
            self.fat_bits = 12
        else:
            self.fat_bits = 16
        self.fat_start = (self.reserved * self.bps)
        self.root_start = (self.reserved + self.nfats * self.fatsz) * self.bps
        self.data_start = self.root_start + self.root_dir_sectors * self.bps
        self.cluster_bytes = self.spc * self.bps

    def close(self):
        self.f.close()

    def _read_at(self, off, n):
        self.f.seek(self.offset + off)
        return self.f.read(n)

    def fat_entry(self, cluster):
        if self.fat_bits == 12:
            off = self.fat_start + cluster + cluster // 2
            v = struct.unpack("<H", self._read_at(off, 2))[0]
            return (v >> 4) if (cluster & 1) else (v & 0xFFF)
        if self.fat_bits == 16:
            return struct.unpack("<H", self._read_at(self.fat_start + cluster * 2, 2))[0]
        return struct.unpack("<I", self._read_at(self.fat_start + cluster * 4, 4))[0] & 0x0FFFFFFF

    def chain(self, cluster, limit=1 << 20):
        out = []
        seen = set()
        while 2 <= cluster < 0x0FFFFFF8 and cluster not in seen and len(out) < limit:
            out.append(cluster)
            seen.add(cluster)
            cluster = self.fat_entry(cluster)
        return out

    def cluster_off(self, cluster):
        return self.data_start + (cluster - 2) * self.cluster_bytes

    def read_chain(self, cluster, size=None):
        buf = bytearray()
        for c in self.chain(cluster):
            buf += self._read_at(self.cluster_off(c), self.cluster_bytes)
        return bytes(buf[:size]) if size is not None else bytes(buf)

    def root_bytes(self):
        if self.fat_bits == 32:
            return self.read_chain(self.root_clus)
        return self._read_at(self.root_start, self.root_dir_sectors * self.bps)

    def list_dir(self, path="/"):
        node = self._resolve(path)
        if node["attr"] & ATTR_DIRECTORY:
            if node["cluster"] == 0 and node["is_root"]:
                data = self.root_bytes()
            else:
                data = self.read_chain(node["cluster"])
        else:
            raise ImageError("%s is not a directory" % path)
        entries = []
        lfn = []
        for i in range(0, len(data) - 31, 32):
            e = data[i:i + 32]
            if e[0] == 0x00:
                break
            if e[0] == 0xE5:
                continue
            attr = e[11]
            if attr == ATTR_LFN:
                seq = e[0] & 0x1F
                chunk = e[1:11] + e[14:26] + e[28:32]
                lfn.append((seq, chunk))
                continue
            name = short_to_name(e[0:11])
            if e[0:11] == b".          " or e[0:11] == b"..         ":
                continue
            if attr & ATTR_VOLUME_ID:
                lfn = []
                continue
            long_name = None
            if lfn:
                parts = [c for _, c in sorted(lfn)]
                raw = b"".join(parts)
                txt = raw.decode("utf-16-le", "replace")
                long_name = txt.split("\x00")[0]
            lfn = []
            cluster = struct.unpack_from("<H", e, 26)[0]
            if self.fat_bits == 32:
                cluster |= struct.unpack_from("<H", e, 20)[0] << 16
            entries.append({
                "name": name,
                "longname": long_name,
                "attr": attr,
                "size": struct.unpack_from("<I", e, 28)[0],
                "cluster": cluster,
            })
        return entries

    def _resolve(self, path):
        parts = [p for p in path.replace("\\", "/").split("/") if p and p != "."]
        cur = {"name": "/", "attr": ATTR_DIRECTORY, "cluster": self.root_clus
               if self.fat_bits == 32 else 0, "size": 0, "is_root": True}
        for part in parts:
            entries = self.list_dir_at(cur)
            want = part.upper()
            hit = None
            for e in entries:
                if e["name"] == want or (e["longname"] or "").upper() == want:
                    hit = e
                    break
            if hit is None:
                raise ImageError("%s: not found (at %r, %d entries)"
                                 % (path, part, len(entries)))
            cur = hit
        return cur

    def list_dir_at(self, node):
        if node["attr"] & ATTR_DIRECTORY:
            if node.get("is_root") and self.fat_bits != 32:
                data = self.root_bytes()
            else:
                data = self.read_chain(node["cluster"])
        else:
            raise ImageError("not a directory")
        entries = []
        lfn = []
        for i in range(0, len(data) - 31, 32):
            e = data[i:i + 32]
            if e[0] == 0x00:
                break
            if e[0] == 0xE5:
                continue
            attr = e[11]
            if attr == ATTR_LFN:
                seq = e[0] & 0x1F
                chunk = e[1:11] + e[14:26] + e[28:32]
                lfn.append((seq, chunk))
                continue
            if e[0:11] in (b".          ", b"..         "):
                lfn = []
                continue
            if attr & ATTR_VOLUME_ID:
                lfn = []
                continue
            long_name = None
            if lfn:
                raw = b"".join(c for _, c in sorted(lfn))
                long_name = raw.decode("utf-16-le", "replace").split("\x00")[0]
            lfn = []
            cluster = struct.unpack_from("<H", e, 26)[0]
            if self.fat_bits == 32:
                cluster |= struct.unpack_from("<H", e, 20)[0] << 16
            entries.append({"name": short_to_name(e[0:11]), "longname": long_name,
                            "attr": attr, "size": struct.unpack_from("<I", e, 28)[0],
                            "cluster": cluster})
        return entries

    def get_file(self, path):
        node = self._resolve(path)
        if node["attr"] & ATTR_DIRECTORY:
            raise ImageError("%s is a directory" % path)
        return self.read_chain(node["cluster"], node["size"])


# ---------------------------------------------------------------------------
# MBR
# ---------------------------------------------------------------------------

PTYPES = {"fat16": 0x06, "fat16lba": 0x0E, "fat32": 0x0C, "ntfs": 0x07,
          "efi": 0xEF, "f2fs": 0x83, "linux": 0x83}


def build_mbr(total_sectors, parts, mbr_code=None, disk_sig=0xE2E0B007):
    """parts: list of dicts {start, count, type, active}."""
    if len(parts) > 4:
        raise ImageError("an MBR holds four primary partitions")
    mbr = bytearray(SECTOR)
    if mbr_code is not None:
        code = mbr_code[:440]
        mbr[0:len(code)] = code
    else:
        mbr[0:2] = b"\xfa\xeb"   # cli; jmp self -- fails loudly, never silently
    for i, p in enumerate(parts):
        off = 446 + 16 * i
        ptype = p["type"]
        if isinstance(ptype, str):
            ptype = PTYPES[ptype.lower()] if ptype.lower() in PTYPES else int(ptype, 0)
        mbr[off + 0] = 0x80 if p.get("active") else 0x00
        mbr[off + 1:off + 4] = b"\x00\x02\x00"     # CHS start: harmless, LBA is used
        mbr[off + 4] = ptype
        mbr[off + 5:off + 8] = b"\xfe\xff\xff"     # CHS end: out of range, LBA is used
        struct.pack_into("<I", mbr, off + 8, p["start"])
        struct.pack_into("<I", mbr, off + 12, p["count"])
    struct.pack_into("<I", mbr, 440, disk_sig)
    mbr[510:512] = b"\x55\xaa"
    return bytes(mbr)


def read_part_table(path):
    with open(path, "rb") as f:
        mbr = f.read(SECTOR)
    if mbr[510:512] != b"\x55\xaa":
        raise ImageError("%s: no MBR signature" % path)
    out = []
    for i in range(4):
        off = 446 + 16 * i
        active = mbr[off] == 0x80
        ptype = mbr[off + 4]
        start, count = struct.unpack_from("<II", mbr, off + 8)
        if count:
            out.append({"index": i + 1, "active": active, "type": ptype,
                        "start": start, "count": count})
    return out


# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------

def collect_files(add_args, add_dirs):
    files = []
    dirs = list(add_dirs or [])
    for spec in add_args or []:
        if "@" in spec and ":" not in spec.split("@")[0]:
            host, _, guest = spec.partition("@")
        else:
            host, _, guest = spec.partition(":")
        if not guest:
            guest = "/" + os.path.basename(host)
        if os.path.isdir(host):
            for root_dir, _, names in os.walk(host):
                for n in sorted(names):
                    full = os.path.join(root_dir, n)
                    rel = os.path.relpath(full, host).replace(os.sep, "/")
                    with open(full, "rb") as f:
                        files.append((guest.rstrip("/") + "/" + rel, f.read()))
        else:
            with open(host, "rb") as f:
                files.append((guest, f.read()))
    return files, dirs


def cmd_fat_mk(args):
    size_bytes = args.size_mib * 1024 * 1024
    total_sectors = size_bytes // SECTOR
    fat_bits = args.fat
    cs = args.cluster_sectors or pick_cluster_sectors(total_sectors, fat_bits)
    geo = Geometry(total_sectors, cs, fat_bits)
    files, dirs = collect_files(args.add, args.add_dir)
    vbr = None
    if args.vbr:
        with open(args.vbr, "rb") as f:
            vbr = f.read()
    img, geo, root = build_volume(size_bytes, files, dirs, vbr=vbr, label=args.label,
                                  fat_bits=fat_bits, geometry=geo,
                                  hidden_sectors=args.hidden)
    with open(args.out, "wb") as f:
        f.write(img)
    used = sum(max(0, (len(d) + geo.cluster_bytes - 1) // geo.cluster_bytes)
               for _, d in files)
    print("wrote %s: %d bytes, FAT%d, %d-byte clusters, %d clusters, %d file(s), "
          "%d cluster(s) used, %d KiB free"
          % (args.out, len(img), geo.fat_bits, geo.cluster_bytes, geo.cluster_count, len(files),
             used, (geo.cluster_count - used) * geo.cluster_bytes // 1024))
    return 0


def cmd_fat_ls(args):
    r = Reader(args.image, args.offset)
    try:
        for e in r.list_dir(args.path):
            kind = "d" if e["attr"] & ATTR_DIRECTORY else "-"
            lfn = (" (%s)" % e["longname"]) if e["longname"] else ""
            print("%s %-12s %8d %s%s" % (kind, e["name"], e["size"],
                                         "clus=%d" % e["cluster"], lfn))
    finally:
        r.close()
    return 0


def cmd_fat_stat(args):
    r = Reader(args.image, args.offset)
    try:
        node = r._resolve(args.path)
    except ImageError as e:
        print("absent: %s" % e)
        return 1
    finally:
        r.close()
    kind = "dir" if node["attr"] & ATTR_DIRECTORY else "file"
    print("%s %s size=%d cluster=%d" % (kind, args.path, node["size"], node["cluster"]))
    return 0


def cmd_fat_get(args):
    r = Reader(args.image, args.offset)
    try:
        data = r.get_file(args.path)
    finally:
        r.close()
    with open(args.out, "wb") as f:
        f.write(data)
    print("extracted %s: %d bytes -> %s (sha256 %s)"
          % (args.path, len(data), args.out,
             __import__("hashlib").sha256(data).hexdigest()[:16]))
    return 0


def cmd_mbr_mk(args):
    parts = []
    for spec in args.part:
        fields = spec.split(",")
        if len(fields) < 3:
            raise ImageError("--part wants START,COUNT,TYPE[,ACTIVE], got %r" % spec)
        parts.append({"start": int(fields[0]), "count": int(fields[1]),
                      "type": fields[2],
                      "active": len(fields) > 3 and
                                 fields[3].strip().lower() in ("1", "yes", "true", "active", "boot")})
    code = None
    if args.mbr_code:
        with open(args.mbr_code, "rb") as f:
            code = f.read()
    mbr = build_mbr(args.size_mib * 1024 * 1024 // SECTOR, parts, code)
    with open(args.out, "wb") as f:
        f.write(mbr)
    print("wrote %s (%d bytes): %s" % (args.out, len(mbr),
          "; ".join("p%d start=%d count=%d type=%s active=%s"
                    % (i + 1, p["start"], p["count"], hex(p["type"]) if isinstance(p["type"], int) else p["type"], p["active"])
                    for i, p in enumerate(parts))))
    return 0


def cmd_part_put(args):
    parts = read_part_table(args.disk)
    idx = args.part - 1
    if idx >= len(parts):
        raise ImageError("%s has %d partition(s), no partition %d"
                         % (args.disk, len(parts), args.part))
    p = parts[idx]
    with open(args.image, "rb") as f:
        data = f.read()
    capacity = p["count"] * SECTOR
    if len(data) > capacity:
        raise ImageError("partition %d holds %d sectors (%d bytes), image is %d bytes"
                         % (args.part, p["count"], capacity, len(data)))
    with open(args.disk, "r+b") as f:
        f.seek(p["start"] * SECTOR)
        f.write(data)
    print("wrote %d bytes into partition %d of %s (offset %d, capacity %d bytes)"
          % (len(data), args.part, args.disk, p["start"] * SECTOR, capacity))
    return 0


def cmd_parts(args):
    for p in read_part_table(args.disk):
        print("p%d %s type=0x%02x start_lba=%d count=%d offset=%d bytes"
              % (p["index"], "active" if p["active"] else "      ", p["type"],
                 p["start"], p["count"], p["start"] * SECTOR))
    return 0


def cmd_self_test(args):
    import hashlib
    fails = 0

    def check(cond, what):
        nonlocal fails
        if not cond:
            fails += 1
            print("FAIL: %s" % what)

    # 1. 8.3 name conversion
    check(name_to_short("ntoskrnl.exe") == b"NTOSKRNLEXE", "8.3 uppercase")
    check(name_to_short("freeldr.sys") == b"FREELDR SYS", "8.3 with short base")
    check(name_to_short("hal.dll") == b"HAL     DLL", "8.3 hal")
    check(short_to_name(b"HAL     DLL") == "HAL.DLL", "8.3 round trip")
    try:
        name_to_short("freeldr.ini.bak")
        check(False, "long extension must raise")
    except ImageError:
        check(True, "")

    # 2. geometry picks FAT16
    for mib in (8, 16, 32, 64):
        geo = Geometry(mib * 1024 * 1024 // SECTOR, pick_cluster_sectors(mib * 1024 * 1024 // SECTOR))
        check(4085 <= geo.cluster_count <= 65524,
              "%d MiB lands in FAT16 cluster range (got %d)" % (mib, geo.cluster_count))

    # 3. build -> read back, subdirectories, and determinism
    payload = bytes(range(256)) * 40     # 10 KiB, several clusters
    files = [("/FREELDR.SYS", b"fl" * 9000),
             ("/REACTOS/SYSTEM32/NTOSKRNL.EXE", payload),
             ("/REACTOS/SYSTEM32/HAL.DLL", b"hal")]
    img1, geo, _ = build_fat16(16 * 1024 * 1024, files, vbr=None, label="E2EBOOT")
    img2, _, _ = build_fat16(16 * 1024 * 1024, files, vbr=None, label="E2EBOOT")
    check(hashlib.sha256(img1).hexdigest() == hashlib.sha256(img2).hexdigest(),
          "build is deterministic")
    tmp = "/tmp/diskimg-selftest.img"
    with open(tmp, "wb") as f:
        f.write(img1)
    r = Reader(tmp)
    try:
        got = r.get_file("/REACTOS/SYSTEM32/NTOSKRNL.EXE")
        check(got == payload, "read back payload through a subdirectory")
        names = sorted(e["name"] for e in r.list_dir("/"))
        check("FREELDR.SYS" in names, "root listing has FREELDR.SYS")
        names = sorted(e["name"] for e in r.list_dir("/REACTOS/SYSTEM32"))
        check("HAL.DLL" in names, "subdir listing has HAL.DLL")
        check(len(r.get_file("/FREELDR.SYS")) == 18000, "file size round trip")
    finally:
        r.close()

    # 3b. FAT32 round trip (the boot-partition layout the reference ESP uses)
    img32, geo32, _ = build_volume(64 * 1024 * 1024, files, fat_bits=32, label="E2EBOOT")
    check(geo32.fat_bits == 32, "fat_bits 32")
    tmp32 = "/tmp/diskimg-selftest32.img"
    with open(tmp32, "wb") as f:
        f.write(img32)
    r = Reader(tmp32)
    try:
        check(r.fat_bits == 32, "reader detects FAT32 from the BPB")
        got = r.get_file("/REACTOS/SYSTEM32/NTOSKRNL.EXE")
        check(got == payload, "FAT32 read back payload through a subdirectory")
        names = sorted(e["name"] for e in r.list_dir("/"))
        check("FREELDR.SYS" in names, "FAT32 root listing has FREELDR.SYS")
        check(len(r.get_file("/FREELDR.SYS")) == 18000, "FAT32 file size round trip")
    finally:
        r.close()

    # 4. MBR
    mbr = build_mbr(100000, [{"start": 2048, "count": 32768, "type": "fat16", "active": True},
                             {"start": 34816, "count": 32768, "type": "f2fs"}])
    check(mbr[510:512] == b"\x55\xaa", "MBR signature")
    check(mbr[446] == 0x80, "active flag")
    check(mbr[446 + 4] == 0x06, "type byte")
    check(struct.unpack_from("<I", mbr, 446 + 8)[0] == 2048, "start LBA")

    print("self-test: %d check(s) failed" % fails)
    return 1 if fails else 0


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="cmd", required=True)

    s = sub.add_parser("fat-mk")
    s.add_argument("--out", required=True)
    s.add_argument("--size-mib", type=int, required=True)
    s.add_argument("--cluster-sectors", type=int)
    s.add_argument("--fat", type=int, choices=(16, 32), default=16)
    s.add_argument("--hidden", type=int, default=0,
                   help="sectors before this volume on the disk (the partition start LBA); "
                        "FreeLoader's boot sectors add it to their absolute LBA reads")
    s.add_argument("--label", default="E2EBOOT")
    s.add_argument("--vbr")
    s.add_argument("--add", action="append", metavar="HOSTFILE:/DOS/PATH")
    s.add_argument("--add-dir", action="append", metavar="HOSTDIR:/DOS/PATH")
    s.set_defaults(func=cmd_fat_mk)

    s = sub.add_parser("fat-ls")
    s.add_argument("image")
    s.add_argument("path", nargs="?", default="/")
    s.add_argument("--offset", type=int, default=0)
    s.set_defaults(func=cmd_fat_ls)

    s = sub.add_parser("fat-stat")
    s.add_argument("image")
    s.add_argument("path")
    s.add_argument("--offset", type=int, default=0)
    s.set_defaults(func=cmd_fat_stat)

    s = sub.add_parser("fat-get")
    s.add_argument("image")
    s.add_argument("path")
    s.add_argument("out")
    s.add_argument("--offset", type=int, default=0)
    s.set_defaults(func=cmd_fat_get)

    s = sub.add_parser("mbr-mk")
    s.add_argument("--out", required=True)
    s.add_argument("--size-mib", type=int, required=True)
    s.add_argument("--mbr-code")
    s.add_argument("--part", action="append", required=True)
    s.set_defaults(func=cmd_mbr_mk)

    s = sub.add_parser("part-put")
    s.add_argument("--disk", required=True)
    s.add_argument("--part", type=int, required=True)
    s.add_argument("--image", required=True)
    s.set_defaults(func=cmd_part_put)

    s = sub.add_parser("parts")
    s.add_argument("disk")
    s.set_defaults(func=cmd_parts)

    s = sub.add_parser("self-test")
    s.set_defaults(func=cmd_self_test)

    args = p.parse_args(argv)
    try:
        return args.func(args)
    except ImageError as e:
        print("diskimg: %s" % e, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
