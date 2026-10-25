#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 10 (Phase 2, HIGH): FreeLoader loads a >11.56 MiB payload from f2fs and reaches it.
#
# Why 11.56 MiB: that is where f2fs's inode address arithmetic leaves the 923 direct
# addresses and starts using the indirect node block (i_nid[0]), so the reader must follow a
# node tree rather than a flat array.  A smaller payload would pass with a reader that never
# exercises that path.
#
# Assertion shape (unchanged from journey 01): the payload announces itself on COM1 and cannot
# do so unless its bytes were read from the f2fs volume.  The payload will additionally checksum
# its own loaded image, because "the marker ran" alone would not prove the *whole* file was
# read correctly.
#
# BLOCKED ON, precisely:
#   * a FreeLoader build with contrib/freeldr-f2fs/f2fs_boot.c wired into fs.c's mount list
#     (the reader workstream), passed here as --boot-files;
#   * a boot type that reads more than 512 bytes: BootType=BootSector+BootSectorFile reads
#     exactly one sector (miscboot.c, ArcRead 512) and is therefore unusable for this journey.
#     The two candidates are BootType=Linux with a bzImage-protocol payload (which FreeLoader
#     does read whole, syssize*16 bytes) or the NT path (needs a SYSTEM hive).
#   * the fixture volume: mkfs.f2fs 1.16 + sload.f2fs work on a regular image file on this host,
#     so that half is ready:
#       truncate -s 64M vol.img && mkfs.f2fs -f -l E2E vol.img
#       sload.f2fs -f <dir with the payload at /> vol.img
JOURNEY_TITLE="FreeLoader loads a >11.56 MiB payload from f2fs (indirect levels)"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the f2fs FreeLoader build + a whole-file boot type; BootSectorFile reads 512 bytes only"
