#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 11 (Phase 2, HIGH): the human-edited config still boots -- FreeLDR.INI, and paths in
# the wrong case inside it.
#
# This is the requirement that makes case folding a boot property rather than a nicety: the
# person holding a broken machine edits the ini by hand, on a filesystem that (on the OS side)
# folds case for them, and writes FREELDR.INI / \REACTOS\SYSTEM32\NTOSKRNL.EXE in whatever case
# they typed.  A reader that only does exact matches turns that into an unbootable machine.
#
# Two distinct lookups are under test, and they are handled by different code:
#   * the ini's own name -- resolved by FreeLoader's FAT driver on the boot partition, not by us;
#   * every path inside the ini that lands on f2fs -- resolved by contrib/freeldr-f2fs.
#
# BLOCKED ON: the f2fs reader's case-insensitive fallback.  Note that it must be exact-match
# FIRST: an f2fs volume may hold both README and readme, and folding must never shadow the exact
# name (docs/freeldr-f2fs.md), so the fixture must contain such a pair and assert the exact one
# is the one that boots.
JOURNEY_TITLE="FreeLDR.INI and wrong-case payload paths still boot"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the f2fs reader's exact-then-fold lookup, plus a fixture holding an exact/fold pair"
