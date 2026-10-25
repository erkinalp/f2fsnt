#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
#
# The invariant the assembler would not check for itself.
#
# The relocation stub is copied to a scratch page together with the REGS block it hands to
# Relocator16Boot, at a fixed offset inside that page (LINUX_STUB_REGS_OFFSET, 256).  If the stub ever grows
# past that offset it overwrites the REGS block and the hand-off to real mode reads garbage -- a failure that
# would look like "the kernel does not start" from a long way away.
#
# The assembly-time guard (`.if (End - Start) > LIMIT` / `.error`) cannot be used: since the stub gained its
# direction branch the expression reports "non-constant expression", with a literal bound as well as the
# HEX() macro.  So the labels are exported and measured here instead.  A guard that runs outside the
# assembler cannot be defeated by its constant folding.
#
# Usage: check-stub-size.sh <output-GCC-i386-debug>
set -uo pipefail

BUILD=${1:?usage: check-stub-size.sh <build-dir>}
OBJ=$BUILD/boot/freeldr/freeldr/CMakeFiles/freeldr_common.dir/arch/i386/linux.S.obj
LIMIT=256   # LINUX_STUB_REGS_OFFSET

[[ -f $OBJ ]] || { printf 'check-stub-size: %s not found (build freeldr first)\n' "$OBJ" >&2; exit 2; }
NM=${NM:-i686-w64-mingw32-nm}
command -v "$NM" >/dev/null || { printf 'check-stub-size: %s not found\n' "$NM" >&2; exit 2; }

start=$("$NM" "$OBJ" | awk '$3 == "LinuxRelocationStub" { print "0x"$1 }')
end=$("$NM" "$OBJ" | awk '$3 == "LinuxRelocationStubEnd" { print "0x"$1 }')
[[ -n $start && -n $end ]] || {
    printf 'check-stub-size: the stub labels are missing from %s -- are they still .globl?\n' "$OBJ" >&2
    exit 2
}
size=$(( end - start ))
if (( size > LIMIT )); then
    printf 'check-stub-size: FAIL -- the stub is %d bytes, limit %d; it would overwrite the REGS block\n' \
        "$size" "$LIMIT" >&2
    exit 1
fi
printf 'stub size: %d bytes of %d (0x%x..0x%x)\n' "$size" "$LIMIT" "$start" "$end"
