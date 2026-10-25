#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# Journey 12 (Phase 2, HIGH): a volume with an unsupported feature bit produces a NAMED refusal
# and does not hang.
#
# This is the stability contract from docs/freeldr-f2fs.md: "a loader that prints 'unsupported
# feature bits 0x...' is recoverable; one that hangs is not".  The journey therefore asserts
# three things: the refusal text is present, it names the feature, and the marker never appears
# -- and it must fail the run if the refusal is replaced by a timeout.
#
# BLOCKED ON: the reader's feature-bit classification (the deliverable is the classification
# itself, with each bit named) and a fixture that sets a rejected bit.  mkfs.f2fs 1.16 has
# -O feature1[,feature2] (e.g. "encrypt", "compression", "verity"), so the fixture side is
# available; the byte-level patch that turns one bit on without a supporting tool is the
# fallback if -O refuses to combine with a small volume.
JOURNEY_TITLE="Unsupported f2fs feature is refused by name, without hanging"
JOURNEY_RISK="HIGH"
JOURNEY_PHASE="2"
JOURNEY_PENDING_REASON="needs the reader's named feature-bit refusal and a fixture volume carrying a rejected bit"
