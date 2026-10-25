#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 13 (Phase 2, MEDIUM): a bare `mkfs.f2fs` volume with no writes at all still boots.
#
# This is the first-boot case: nothing but mkfs has ever touched the volume, so the root inode
# exists only in the checkpoint's NAT journal.  A reader that skips the NAT journal sees an
# empty volume -- the same defect that once made a fresh volume unmountable in the Rust core.
#
# Fixture (buildable on this host today, see docs/e2e-boot.md):
#   truncate -s 64M vol.img && mkfs.f2fs -f -l E2E vol.img
# with the payload placed by sload.f2fs (which then also writes; a *truly* bare volume has no
# payload, so this journey's payload is the smallest possible one and the point is that the NAT
# journal alone resolves it).
#
# BLOCKED ON: the f2fs FreeLoader build.
JOURNEY_TITLE="A bare mkfs.f2fs volume (NAT journal only) boots"
JOURNEY_RISK="MEDIUM"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the f2fs FreeLoader build; fixture command is already validated on this host"
