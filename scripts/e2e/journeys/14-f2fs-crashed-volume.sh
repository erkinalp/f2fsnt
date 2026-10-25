#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 14 (Phase 2, MEDIUM): a volume that was never cleanly unmounted still boots, read-only.
#
# The fixture clears CP_UMOUNT_FLAG in the checkpoint, which is what a power loss leaves behind.
# The expected behaviour is the reader's stated property: it does not consult the counters, so a
# volume the OS driver would mount read-only is still bootable.  The journey asserts the payload
# runs and that the serial log does not contain a repair/second-attempt loop.
#
# BLOCKED ON: the f2fs FreeLoader build, plus a fixture step that clears the flag.  The flag is
# in checkpoint.ckpt.flags (first checkpoint pack at cp_blkaddr); the exact offset must be taken
# from the Rust core's layout.rs rather than guessed, and the checkpoint checksum must be
# recomputed or the reader will (correctly) reject the pack.
JOURNEY_TITLE="A crashed f2fs volume (CP_UMOUNT_FLAG clear) boots read-only"
JOURNEY_RISK="MEDIUM"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the f2fs FreeLoader build and a checkpoint patch that also fixes its checksum"
