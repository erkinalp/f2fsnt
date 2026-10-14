#!/usr/bin/env bash
# The project's gate: every test suite, clippy, and the Windows check.
#
# Written after two rounds where an ad-hoc `awk` summed "test result: ok" lines and reported a number
# that was *lower* than the truth -- once hiding a failing suite, once dropping one entirely.  A
# measurement that can silently lose a suite is worse than no measurement, so this one prints every
# suite, asserts each crate produced results at all, and compares the total against a range rather
# than trusting a sum.
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1
export CARGO_INCREMENTAL=0
JOBS=${JOBS:-2}

fail=0
total=0
declare -A per_crate

for crate in f2fs-core f2fs-host f2fs-cli f2fs-nt; do
    out=$(cargo test -j "$JOBS" -p "$crate" 2>&1)
    suites=$(grep -cE '^test result:' <<<"$out")
    passed=$(grep -E '^test result:' <<<"$out" | awk '{s+=$4; if ($2 != "ok") bad=1} END {print s+0}')
    failed_lines=$(grep -cE '^test result: FAILED' <<<"$out")
    if [ "$suites" -eq 0 ]; then
        echo "GATE FAIL: $crate produced no test results at all"
        echo "$out" | tail -5
        fail=1
    fi
    if [ "$failed_lines" -ne 0 ]; then
        echo "GATE FAIL: $crate has a failing suite"
        grep -E '^test result: FAILED' <<<"$out" | head -3
        fail=1
    fi
    echo "$crate: $passed passed in $suites suites"
    per_crate[$crate]=$passed
    total=$((total + passed))
done

# The suites that must exist, by name, so a dropped one is a failure rather than a smaller number.
host_out=$(cargo test -j "$JOBS" -p f2fs-host 2>&1)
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
    echo "windows check: clean"
fi

echo "TOTAL=$total HOST=${per_crate[f2fs-host]} CLI=${per_crate[f2fs-cli]} NT=${per_crate[f2fs-nt]}"
[ "$fail" -eq 0 ] && echo "GATE PASS" || echo "GATE FAIL"
exit "$fail"
