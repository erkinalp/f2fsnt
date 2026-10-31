#!/bin/sh
# Stage a self-booting one-disk ReactOS-on-F2FS system.
#
#   one-disk-boot-fixture.sh <disk.img> <f2fs-partition.img> <build-dir>
#
# The disk gets an MBR, a 16 MiB FAT16 boot partition at sector 2048, and the F2FS system partition behind it.
# Every step here exists because a measurement said so (docs/phase-e3-bootloader-staging.md):
#
#   * dosmbr.bin is written BEFORE fdisk, because it is a whole sector and would wipe the partition table;
#   * the FAT16 BPB carries the geometry the BIOS uses for its CHS calls -- 255 heads / 63 sectors above the
#     translation threshold (~504 MiB); with 16/63 the same bytes boot on a 34 MiB disk and fail on 1.5 GiB;
#   * the VBR is merged as [0,3) and [0x3E,512) over the partition's own BPB, never written over it;
#   * hidden sectors must be the partition's start sector.
set -eu
DISK=$1
F2FS=$2
BUILD=${3:-/home/erkinalp/libernt-build}
HERE=$(cd "$(dirname "$0")/.." && pwd)

BOOT=/tmp/f2fs-bootpart.img
trap 'rm -f "$BOOT"' EXIT

rm -f "$DISK"
truncate -s 1536M "$DISK"
dd if="$BUILD/boot/freeldr/bootsect/dosmbr.bin" of="$DISK" bs=512 seek=0 conv=notrunc 2>/dev/null
fdisk "$DISK" >/dev/null 2>&1 <<EOF
n
p
1

+16M
t
6
a
1
n
p
2


t
2
83
w
EOF

truncate -s 16M "$BOOT"
mkfs.vfat -F 16 -n BOOT -h 2048 -g 255/63 -s 1 -R 4 -r 512 "$BOOT" >/dev/null 2>&1
python3 "$HERE/scripts/fatput.py" "$BOOT" \
    FREELDR.SYS="$BUILD/boot/freeldr/freeldr/freeldr.sys" \
    ROSLOAD.EXE="$BUILD/boot/freeldr/freeldr/rosload.exe" \
    FREELDR.INI="$HERE/scripts/boot-f2fs.ini"

python3 - "$BOOT" "$BUILD" <<'PY'
import sys
boot, build = sys.argv[1], sys.argv[2]
vbr = open(build + '/boot/freeldr/bootsect/fat.bin', 'rb').read()
img = bytearray(open(boot, 'rb').read())
img[0:3] = vbr[0:3]          # jump + OEM name
img[0x3E:512] = vbr[0x3E:512]  # code, above the FAT12/16 BPB
open(boot, 'wb').write(img)
PY

dd if="$BOOT" of="$DISK" bs=512 seek=2048 conv=notrunc 2>/dev/null
dd if="$F2FS" of="$DISK" bs=512 seek=34816 conv=notrunc 2>/dev/null
echo "staged $DISK: FAT16 boot at sector 2048, F2FS system at sector 34816"
