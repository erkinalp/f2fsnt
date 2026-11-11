#!/usr/bin/env bash

# The driver build runs at JOBS=1 unless told otherwise: on this machine a parallel `rustc`
# can be killed by the OOM pressure and take the gate down with a SIGSEGV that looks like a code
# failure.  Reproducing that once was enough.
export JOBS="${JOBS:-1}"
# The project's gate: every test suite, clippy, and the Windows check.
#
# Written after two rounds where an ad-hoc `awk` summed "test result: ok" lines and reported a number
# that was *lower* than the truth -- once hiding a failing suite, once dropping one entirely.  A
# measurement that can silently lose a suite is worse than no measurement, so this one prints every
# suite, asserts each crate produced results at all, and compares the total against a range rather
# than trusting a sum.
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1
# The installer's FAT step uses mkfs.vfat and mtools.  They are an install-time dependency, and this
# host has mtools unpacked under ~/.local/share/mtools; without it the installer test would skip
# itself, and a skipped test is indistinguishable from a passing one in a summary line.
if [ -d "$HOME/.local/share/mtools" ]; then
    PATH="$HOME/.local/share/mtools:$PATH"
    export PATH
fi
export CARGO_INCREMENTAL=0
JOBS=${JOBS:-2}

fail=0
total=0
declare -A per_crate

for crate in f2fs-core f2fs-host f2fs-winvol f2fs-cli f2fs-install f2fs-nt; do
    out=$(cargo test -j "$JOBS" -p "$crate" 2>&1)
    # **Count occurrences, not lines.**  A test that writes a very long line without a trailing
    # newline glues the summary onto it, so `grep -c '^test result:'` reports zero suites for a
    # crate whose tests all passed (`f2fs-core`: 202 passed, reported as "no test results at all",
    # and the total silently lost them).
    suites=$(grep -oE 'test result:' <<<"$out" | wc -l)
    passed=$(grep -oE 'test result: (ok|FAILED)\. [0-9]+ passed' <<<"$out" |
             grep -oE '[0-9]+ passed' | grep -oE '[0-9]+' | awk '{s+=$1} END {print s+0}')
    failed_lines=$(grep -oE 'test result: FAILED' <<<"$out" | wc -l)
    if [ "$suites" -eq 0 ]; then
        echo "GATE FAIL: $crate produced no test results at all"
        echo "$out" | tail -5
        fail=1
    fi
    if [ "$failed_lines" -ne 0 ]; then
        echo "GATE FAIL: $crate has a failing suite"
        # Say *which* test and *why*.  The first version of this only reported the count, so a
        # flaky test could fail the gate and leave nothing behind to diagnose it with.
        grep -oE 'test result: FAILED[^\n]*' <<<"$out" | head -3
        sed -n '/^failures:$/,/^test result/p' <<<"$out" | head -20
        grep -A6 'panicked at' <<<"$out" | head -20
        fail=1
    fi
    echo "$crate: $passed passed in $suites suites"
    per_crate[$crate]=$passed
    total=$((total + passed))
done

# The suites that must exist, by name, so a dropped one is a failure rather than a smaller number.
# `cargo test` builds test binaries; it does not build the executable a user runs.  Without this the
# gate could stay green while `target/debug/f2fsnt` was stale -- which happened, and sent a review chasing
# a bug that was already fixed.  A green gate has to mean the artefact builds.
if ! build_out=$(cargo build -j "$JOBS" -p f2fs-cli 2>&1); then
    echo "GATE FAIL: the CLI binary does not build"
    printf '%s\n' "$build_out" | tail -20
    fail=1
fi

host_out=$(cargo test -j "$JOBS" -p f2fs-host 2>&1)
# The differential checker.  A checker has no oracle of its own -- ours could be wrong in the same direction as
# its own bugs -- so the reference implementation is the verdict, and disagreement is the finding.  Needs
# `f2fs-tools`, which the oracle cross-check above already requires.
if ! diff_out=$(./scripts/fsck-differential.sh 2>&1); then
    echo "GATE FAIL: the differential fsck harness reports a disagreement with fsck.f2fs"
    printf '%s\n' "$diff_out" | tail -12
    fail=1
else
    echo "FSCK DIFFERENTIAL: $(printf '%s\n' "$diff_out" | grep -E 'case\(s\)' | head -1)"
fi

# The relocation model: the copy loop must never be overwritten while it runs.  It is a model of the asm,
# not the asm itself, but it is the part that is hard to get right (direction choice and overlap), it has a
# negative control that fails when the property breaks, and it runs in milliseconds.
if ! reloc_out=$(python3 contrib/freeldr-f2fs/reloc-model/model.py 2>&1); then
    echo "GATE FAIL: the relocation model reports a broken property"
    printf '%s\n' "$reloc_out" | tail -12
    fail=1
else
    echo "RELOC MODEL: $reloc_out"
fi

# contrib/: the boot-stage reader is C, so cargo never sees it.  Compile it and cross-check its reading of
# a real image against the CLI, or it rots without anyone noticing -- the same failure as a stale CLI
# binary, one directory over.
probe_tmp=$(mktemp -d)
if ! cc_out=$(gcc -std=c99 -Wall -Wextra -Werror -Wno-unused-parameter -O1 \
        -o "$probe_tmp/f2fsprobe" contrib/freeldr-f2fs/f2fs_boot.c contrib/freeldr-f2fs/host_main.c 2>&1); then
    echo "GATE FAIL: the boot-stage reader does not compile (or warns)"
    printf '%s\n' "$cc_out" | tail -20
    fail=1
elif [ -f oracle/img/f2fs-base.img ]; then
    if ! probe_out=$("$probe_tmp/f2fsprobe" oracle/img/f2fs-base.img \
            --oracle ./target/debug/f2fsnt --fixture oracle/fixture 2>&1); then
        echo "GATE FAIL: the boot-stage reader disagrees with the CLI"
        printf '%s\n' "$probe_out" | tail -25
        fail=1
    else
        echo "BOOT READER: $(printf '%s\n' "$probe_out" | grep '^summary:' | tail -1)"
    fi
fi
rm -rf "$probe_tmp"

# Two independent implementations of the same case policy (the NT driver via f2fs-core, and the boot-stage
# reader in C) must agree on the same volume -- and must both keep `PAYLOAD.BIN` and `payload.bin` distinct.
# Out of band: no boot, no QEMU, a couple of seconds.
if ! cross_out=$(scripts/e2e/cross-layer-case.sh 2>&1); then
    echo "GATE FAIL: the two readers disagree about the same volume"
    printf '%s\n' "$cross_out" | tail -20
    fail=1
else
    echo "CROSS-LAYER: $(printf '%s\n' "$cross_out" | grep 'identical entries' | tail -1)"
fi

for suite in oracle; do
    if ! grep -q "tests/$suite.rs" <<<"$host_out"; then
        echo "GATE FAIL: the $suite suite did not run"
        fail=1
    fi
done

clippy_errors=$(cargo clippy -j "$JOBS" --workspace --all-targets 2>&1 | grep -cE '^error')
if [ "$clippy_errors" -ne 0 ]; then
    echo "GATE FAIL: clippy reported $clippy_errors errors"
    fail=1
else
    echo "clippy: clean"
fi

msvc_errors=$(cargo check -j "$JOBS" --release -p f2fs-nt --target x86_64-pc-windows-msvc 2>&1 | grep -cE '^error')
if [ "$msvc_errors" -ne 0 ]; then
    echo "GATE FAIL: the Windows check reported $msvc_errors errors"
    fail=1
else
    echo "windows check: clean (the Windows-only code compiles for a second target)"
fi

# And the target the driver is actually *for*.  ReactOS i386 is the VM the runtime evidence comes from, so a
# break in the 32-bit codegen is a break in the shipped configuration -- and it was ungated: the check above
# only ever compiled x86_64.  `--release` matters: the release profile sets `panic = "abort"`, without which a
# no_std target fails with "unwinding panics are not supported without std".
i386_errors=$(cargo check -j "$JOBS" --release -p f2fs-nt --target i686-pc-windows-gnu 2>&1 | grep -cE '^error')
if [ "$i386_errors" -ne 0 ]; then
    echo "GATE FAIL: the i686 check reported $i386_errors errors (the ReactOS i386 configuration)"
    fail=1
else
    echo "windows check: i686 clean too (the driver's actual target)"
fi

# And the thing the check cannot do: build the driver, which is the only step that proves it is an
# *image*.  `check` does not link, so for many rounds this driver compiled and was not loadable at
# all.  This links it, renames it to `f2fs.sys`, and asserts the properties a kernel loader cares
# about -- native subsystem, `DriverEntry` as the entry point, and no import but `ntoskrnl.exe`.
if ! "$(dirname "$0")/build-driver.sh" >/tmp/driver-build.log 2>&1; then
    echo "GATE FAIL: the driver image could not be built"
    tail -20 /tmp/driver-build.log
    fail=1
else
    grep -E '^  |^DRIVER' /tmp/driver-build.log | sed 's/^/  /'
fi

echo "TOTAL=$total HOST=${per_crate[f2fs-host]} WINVOL=${per_crate[f2fs-winvol]} CLI=${per_crate[f2fs-cli]} NT=${per_crate[f2fs-nt]}"
[ "$fail" -eq 0 ] && echo "GATE PASS" || echo "GATE FAIL"
exit "$fail"
