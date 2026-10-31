#!/bin/sh
# Stage a self-booting one-disk ReactOS-on-F2FS system with `f2fsnt stage-boot`.
#
#   one-disk-boot-fixture.sh <disk.img> <f2fs-partition.img> [loader-dir] [f2fsnt]
#
# The work lives in the tool (crates/f2fs-cli/src/stage.rs), which writes the MBR, formats the 16 MiB FAT16 boot
# partition, places `freeldr.sys` and `rosload.exe` and the generated `freeldr.ini`, merges the VBR into the
# partition's own boot sector, appends the F2FS system partition and then reads every one of those back.  This
# script only supplies the paths -- keeping a second copy of the rules here is how the first version of this
# phase drifted from what the tool does.
set -eu
DISK=${1:?usage: one-disk-boot-fixture.sh <disk.img> <f2fs-partition.img> [loader-dir] [f2fsnt]}
F2FS=${2:?usage: one-disk-boot-fixture.sh <disk.img> <f2fs-partition.img> [loader-dir] [f2fsnt]}
LOADER=${3:-/home/erkinalp/libernt-build/boot/freeldr}
F2FSNT=${4:-${F2FSNT:-f2fsnt}}

exec "$F2FSNT" stage-boot "$DISK" --f2fs="$F2FS" --loader-dir="$LOADER"
