"""Put files into a FAT16 or FAT32 filesystem image without mtools.

usage: fatput.py <image> <NAME.EXT>=<hostpath> [...]

Handles what a boot partition needs: 8.3 names, the root directory, and every FAT copy.  The image must
already carry a filesystem made by mkfs.vfat; this only fills it.  FAT32 keeps its root directory in clusters,
so files go there through the cluster chain, and the FAT entries are 4 bytes wide.
"""
import struct
import sys

IMAGE = sys.argv[1]
FILES = [a.split('=', 1) for a in sys.argv[2:]]

img = bytearray(open(IMAGE, 'rb').read())


def u16(off):
    return struct.unpack_from('<H', img, off)[0]


def u32(off):
    return struct.unpack_from('<I', img, off)[0]


bps = u16(11)
spc = img[13]
reserved = u16(14)
nfats = img[16]
root_entries = u16(17)
total16 = u16(19)
fatsz = u16(22) or u32(36)          # FAT32 carries FATSize16 = 0 and the real size in FATSize32
total32 = u32(32)
total = total16 if total16 else total32
fat32 = root_entries == 0

root_secs = (root_entries * 32 + bps - 1) // bps
root_start = reserved + nfats * fatsz
data_start = root_start + root_secs
nclusters = (total - data_start) // spc
assert nclusters < (0x0FFFFFF0 if fat32 else 0xFFF0), 'not the FAT type this image claims'

fat = bytearray(fatsz * bps)


def set_fat(cluster, value):
    if fat32:
        struct.pack_into('<I', fat, cluster * 4, value & 0x0FFFFFFF)
    else:
        struct.pack_into('<H', fat, cluster * 2, value)


set_fat(0, 0x0FFFFFF8 if fat32 else 0xFFF8)
set_fat(1, 0x0FFFFFFF if fat32 else 0xFFFF)

# FAT32: cluster 2 holds the root directory; file data starts at cluster 3.
next_free = 3 if fat32 else 2
root_capacity = spc * bps if fat32 else root_entries * 32
root = bytearray(root_capacity)
slot = 0

for name, path in FILES:
    data = open(path, 'rb').read()
    base, _, ext = name.partition('.')
    entry = bytearray(32)
    entry[0:8] = base.upper().ljust(8).encode()
    entry[8:11] = ext.upper().ljust(3).encode()
    entry[11] = 0x20                                    # archive
    clusters = (len(data) + spc * bps - 1) // (spc * bps)
    first = next_free if clusters else 0
    for i in range(clusters):
        c = next_free + i
        set_fat(c, 0x0FFFFFFF if (fat32 and i == clusters - 1) else (0xFFFF if (not fat32 and i == clusters - 1) else c + 1))
        off = (data_start + (c - 2) * spc) * bps
        chunk = data[i * spc * bps:(i + 1) * spc * bps]
        img[off:off + len(chunk)] = chunk
    next_free += clusters
    struct.pack_into('<H', entry, 26, first)
    struct.pack_into('<I', entry, 28, len(data))
    assert (slot + 1) * 32 <= len(root), 'root directory full'
    root[slot * 32:(slot + 1) * 32] = entry
    slot += 1

if fat32:
    set_fat(2, 0x0FFFFFFF)                              # one cluster is enough for 16 entries
    root_off = (data_start + 0 * spc) * bps             # root directory lives in cluster 2
    img[root_off:root_off + len(root)] = root
else:
    root_off = root_start * bps
    img[root_off:root_off + len(root)] = root

for n in range(nfats):
    off = (reserved + n * fatsz) * bps
    img[off:off + len(fat)] = fat

open(IMAGE, 'wb').write(img)
print('wrote %d file(s); %s, data starts at sector %d' % (len(FILES), 'FAT32' if fat32 else 'FAT16', data_start))
