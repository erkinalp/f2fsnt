#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 15 (Phase 2, LOW): a file in a subdirectory whose content lives inline in its inode.
#
# Small f2fs files keep their data inside the inode block (i_inline), and small directories keep
# their dentries there too.  A reader that only follows i_addr[] finds an empty root and a
# zero-length file, which is the "a reader that only looks at data blocks will see an empty
# root" trap in docs/freeldr-f2fs.md.
#
# Fixture: sload.f2fs from a tree with a small file under a nested directory, e.g.
#   payload/PAYLOAD.BIN (< 3.5 KiB, so f2fs stores it inline) and payload/SUB/DEEP/...
# The payload itself can be journey 01's 512-byte probe, which also keeps this journey cheap.
#
# BLOCKED ON: the f2fs FreeLoader build.
JOURNEY_TITLE="Subdirectory lookup and an inline-data file read correctly"
JOURNEY_RISK="LOW"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the f2fs FreeLoader build; fixture is a sload.f2fs tree with a sub-3.5 KiB payload"
