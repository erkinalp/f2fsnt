#!/usr/bin/env bash
# Build the release tree and tarball for `f2fsnt`.
#
# What this is for: a release has to be reproducible from a checkout, and it has to be *checked* before
# it is published.  So this script runs the gate itself rather than trusting a number someone pasted in,
# builds every artefact the release ships, lays them out, and writes the provenance that lets a user see
# what they were given.  A tarball whose gate did not pass is not produced.
#
# Usage:
#   scripts/release.sh                 # -> /media/BNG/relbuild/dist/f2fsnt-<version>{,.tar.gz}
#   OUT=/some/where scripts/release.sh # a different output root
#   SKIP_GATE=1 scripts/release.sh     # iterate on packaging only -- NOT a release
#
# The output root is the only place this script writes.  Build products go where cargo already puts
# them (`target`, which this checkout symlinks to /media/BNG/relbuild/f2fsnt-target) and to a
# `CARGO_TARGET_DIR` under /media/BNG/relbuild for the separate `nt-shim` workspace.  Nothing else in
# the tree is touched, and the script fails if the tree state changed while it ran.
set -euo pipefail

cd "$(dirname "$0")/.." || exit 1
repo=$PWD

# ---------------------------------------------------------------------------------------------
# The version and the tree state, before anything is built.

version=$(awk '
    /^\[workspace\.package\]/ { inpkg = 1; next }
    /^\[/ { inpkg = 0 }
    inpkg && /^version[[:space:]]*=/ {
        gsub(/.*=[[:space:]]*"/, "");
        gsub(/".*/, "");
        print;
        exit
    }
' Cargo.toml)
if [ -z "$version" ]; then
    echo "release: could not read the version from Cargo.toml" >&2
    exit 1
fi

# `f2fs-install` used to carry its own `version = "..."`, which is how a release ships two versions.
# Assert the manifests cannot drift rather than re-checking a string that will be edited next time.
if ! grep -q '^version\.workspace = true' crates/f2fs-install/Cargo.toml; then
    echo "release: crates/f2fs-install/Cargo.toml does not take the workspace version" >&2
    exit 1
fi

# Every workspace member must report the same version, and it must be the one the tree advertises.
# `cargo metadata` is the authority here: a manifest that disagrees shows up as a package version,
# not as a grep that happened to match the line we expected.
if ! metadata=$(CARGO_INCREMENTAL=0 cargo metadata --no-deps --format-version 1 2>&1); then
    echo "release: cargo metadata failed:" >&2
    printf '%s\n' "$metadata" >&2
    exit 1
fi
if ! printf '%s' "$metadata" | python3 -c '
import json, sys
want = sys.argv[1]
meta = json.load(sys.stdin)
bad = [p["name"] + " " + p["version"] for p in meta["packages"] if p["version"] != want]
if bad:
    print("versions disagree with Cargo.toml: " + ", ".join(bad), file=sys.stderr)
    sys.exit(1)
' "$version"; then
    echo "release: a workspace member is not at version $version" >&2
    exit 1
fi

command -v git >/dev/null || { echo "release: git is required" >&2; exit 1; }
command -v sha256sum >/dev/null || { echo "release: sha256sum is required" >&2; exit 1; }
command -v tar >/dev/null || { echo "release: tar is required" >&2; exit 1; }

relbuild=${F2FSNT_RELBUILD:-/media/BNG/relbuild}
OUT=${OUT:-$relbuild/dist}
stage=$OUT/f2fsnt-$version
tarball=$OUT/f2fsnt-$version.tar.gz

# The `target` symlink is what keeps this 92%-full `/home` out of the build.  Report where the build
# actually lands instead of assuming; a checkout without the symlink still works, it just fills `/home`.
target_root=$(readlink -f target 2>/dev/null || printf '%s' "$repo/target")
echo "release: version $version"
echo "release: build target directory $target_root"
echo "release: output root $OUT"

JOBS=${JOBS:-1}
export JOBS
export CARGO_INCREMENTAL=0
# Same stack floor as scripts/build-driver.sh: rustc segfaults compiling this workspace below it.
export RUST_MIN_STACK=${RUST_MIN_STACK:-67108864}

# A release that changes the tree is a release nobody can reproduce.  Record the state and compare at
# the end -- the checkout is allowed to be dirty (a release candidate is built before the tag exists),
# but this script must not add to it.
tree_before=$(git status --porcelain --untracked-files=all)

# ---------------------------------------------------------------------------------------------
# The gate.  This is the arbiter, not a formality: the release notes quote its totals and the tarball
# is not produced if it fails.

gate_line=""
if [ "${SKIP_GATE:-0}" = "1" ]; then
    echo "release: SKIP_GATE=1 -- this is a packaging rehearsal, not a release" >&2
    gate_line="GATE SKIPPED (SKIP_GATE=1 -- not a release build)"
else
    mkdir -p "$OUT"
    gate_log=$OUT/f2fsnt-$version.gate.log
    echo "release: running scripts/gate.sh (log: $gate_log)"
    # The gate prints every suite and a total; tee so the log survives a failure and the operator
    # still sees why it failed.
    if ! ./scripts/gate.sh 2>&1 | tee "$gate_log" | tail -n 25; then
        echo "release: the gate failed; refusing to build a tarball" >&2
        exit 1
    fi
    if ! grep -q '^GATE PASS$' "$gate_log"; then
        echo "release: the gate log has no 'GATE PASS'; refusing to build a tarball" >&2
        exit 1
    fi
    gate_line=$(grep -E '^TOTAL=' "$gate_log" | tail -n 1)
    if [ -z "$gate_line" ]; then
        echo "release: the gate log has no TOTAL= line" >&2
        exit 1
    fi
    echo "release: $gate_line"
fi

# ---------------------------------------------------------------------------------------------
# The host binaries.

echo "release: building the host CLI"
cargo build --release -j "$JOBS" -p f2fs-cli
f2fsnt_bin=$target_root/release/f2fsnt
f2format_bin=$target_root/release/f2format
[ -x "$f2fsnt_bin" ] || { echo "release: $f2fsnt_bin was not produced" >&2; exit 1; }
[ -x "$f2format_bin" ] || { echo "release: $f2format_bin was not produced (f2format is a bin target)" >&2; exit 1; }

# The version has to reach the user through the command they will type.  This is the check that the
# workspace version and the printed one agree; it has been wrong before when a binary was stale.
got=$("$f2fsnt_bin" version)
[ "$got" = "f2fsnt $version" ] || { echo "release: 'f2fsnt version' printed '$got', expected 'f2fsnt $version'" >&2; exit 1; }
got=$("$f2format_bin" --version)
[ "$got" = "f2format $version" ] || { echo "release: 'f2format --version' printed '$got', expected 'f2format $version'" >&2; exit 1; }
echo "release: $got"

# ---------------------------------------------------------------------------------------------
# The driver images.  `scripts/build-driver.sh` owns the link flags, the generated import library and
# the image check; this script only calls it and keeps its JOBS/toolchain discipline.
#
# i386 is built at -O0 because that is the image the guest measurements were made with: above -O1 the
# optimiser drops the `IoCompleteRequest` import, which the image check then reports as a missing
# symbol -- a driver that would fail at load rather than at build.  x86-64 uses the default level.

echo "release: building the i686 driver image (-O0, the VM build)"
OPT_LEVEL=0 ./scripts/build-driver.sh i686
echo "release: building the x86_64 driver image"
./scripts/build-driver.sh x86_64

driver_i686=$target_root/i686-pc-windows-gnu/release/f2fs.sys
driver_x86_64=$target_root/x86_64-pc-windows-gnu/release/f2fs.sys
[ -f "$driver_i686" ] || { echo "release: $driver_i686 was not produced" >&2; exit 1; }
[ -f "$driver_x86_64" ] || { echo "release: $driver_x86_64 was not produced" >&2; exit 1; }

# `build-driver.sh` already ran the check; run it again on the files that will ship, because the copy
# between "checked" and "shipped" is exactly where a stale image gets in.
python3 scripts/check-driver-image.py "$driver_i686" \
    symbol:DbgPrint symbol:ExAllocatePoolWithTag symbol:ExFreePoolWithTag \
    symbol:IoCompleteRequest symbol:IoCreateDevice symbol:IoRegisterFileSystem \
    defines:DriverEntry defines:__rust_alloc_error_handler
python3 scripts/check-driver-image.py "$driver_x86_64" \
    symbol:DbgPrint symbol:ExAllocatePoolWithTag symbol:ExFreePoolWithTag \
    symbol:IoCompleteRequest symbol:IoCreateDevice symbol:IoRegisterFileSystem \
    defines:DriverEntry defines:__rust_alloc_error_handler

# ---------------------------------------------------------------------------------------------
# The user-mode fmifs provider.  `nt-shim/` is a separate workspace precisely because it must *not*
# inherit the driver's kernel link flags for the same target, so it gets its own CARGO_TARGET_DIR and
# its own linker wrapper (nt-shim/link-user-mode.sh resolves relative to nt-shim/).

echo "release: building uf2fs.dll (i686-pc-windows-gnu, user mode)"
mkdir -p "$relbuild/nt-shim-target"
(
    cd nt-shim
    CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$relbuild/nt-shim-target" \
        cargo build --target i686-pc-windows-gnu --release -j 1
)
uf2fs=$relbuild/nt-shim-target/i686-pc-windows-gnu/release/uf2fs.dll
[ -f "$uf2fs" ] || { echo "release: $uf2fs was not produced" >&2; exit 1; }
echo "release: uf2fs.dll $(stat -c%s "$uf2fs") bytes"
# The 0.4.16 image does not export WaitOnAddress from the api-set the prebuilt std imports it from;
# `nt-shim/src/synch.rs` defines it locally.  Report what the image actually imports, so a regression
# is visible in the release log rather than in a VM three weeks later.
if command -v i686-w64-mingw32-objdump >/dev/null; then
    i686-w64-mingw32-objdump -p "$uf2fs" | grep -i 'DLL Name' | sed 's/^/release:   /'
fi

# ---------------------------------------------------------------------------------------------
# Lay the tree out.  The only writes are under $OUT; `rm -rf` is guarded by the version being non-empty
# and the path being the one we computed from $OUT.

[ -n "$version" ] || exit 1
case "$stage" in
    "$OUT"/f2fsnt-*) ;;
    *) echo "release: refusing to remove unexpected path $stage" >&2; exit 1 ;;
esac
rm -rf "$stage" "$tarball"
mkdir -p "$stage"/{bin,driver-i686,driver-x86_64,user-mode,docs}

install -m 0755 "$f2fsnt_bin" "$stage/bin/f2fsnt"
install -m 0755 "$f2format_bin" "$stage/bin/f2format"
install -m 0644 "$driver_i686" "$stage/driver-i686/f2fs.sys"
install -m 0644 "$driver_x86_64" "$stage/driver-x86_64/f2fs.sys"
install -m 0644 "$uf2fs" "$stage/user-mode/uf2fs.dll"

for f in LICENSE NOTICE README.md STATUS.md CHANGELOG.md RELEASE.md; do
    [ -f "$f" ] || { echo "release: $f is missing from the tree" >&2; exit 1; }
    install -m 0644 "$f" "$stage/$f"
done
cp -a docs/. "$stage/docs/"

# ---------------------------------------------------------------------------------------------
# Provenance.  `git describe` is allowed to be a bare abbreviated commit: this script runs before the
# tag exists (the tag is made on the commit that carries the release notes it is building).

commit=$(git rev-parse HEAD)
describe=$(git describe --tags --always --dirty 2>/dev/null || printf '%s-no-tags' "$commit")
if [ -n "$(git status --porcelain)" ]; then
    tree_state="dirty (built from a working tree, not a clean commit)"
else
    tree_state="clean"
fi
build_time=$(date -Is)
tz=$(date +%Z)
rustc_version=$(rustc --version)
cargo_version=$(cargo --version)

manifest=$stage/MANIFEST.txt
{
    echo "f2fsnt $version"
    echo
    echo "version:       $version"
    echo "commit:        $commit"
    echo "git describe:  $describe"
    echo "tree:          $tree_state"
    echo "built:         $build_time ($tz)"
    echo "rustc:         $rustc_version"
    echo "cargo:         $cargo_version"
    echo "targets:"
    echo "  bin/f2fsnt, bin/f2format   x86_64-unknown-linux-gnu"
    echo "  driver-i686/f2fs.sys       i686-pc-windows-gnu   (-opt-level=0, the VM build)"
    echo "  driver-x86_64/f2fs.sys     x86_64-pc-windows-gnu"
    echo "  user-mode/uf2fs.dll        i686-pc-windows-gnu   (user-mode link, nt-shim workspace)"
    echo "gate:          ${gate_line:-not run}"
    echo
    echo "artefacts (bytes, path):"
    # MANIFEST.txt cannot list its own size: it is being written right now.
    while IFS= read -r rel; do
        printf '  %10s  %s\n' "$(stat -c%s "$stage/$rel")" "$rel"
    done < <(cd "$stage" && find . -type f ! -name MANIFEST.txt | sed 's|^\./||' | LC_ALL=C sort)
} > "$manifest"

# SHA256SUMS covers every file in the tree except itself.
(
    cd "$stage"
    find . -type f ! -name SHA256SUMS -printf '%P\n' | LC_ALL=C sort | xargs -r sha256sum > SHA256SUMS
)

# The tarball.  Sorted members and fixed ownership so two builds of the same tree differ only where
# the metadata says they should.
tar --sort=name --owner=0 --group=0 --numeric-owner \
    -C "$OUT" -czf "$tarball" "f2fsnt-$version"

# ---------------------------------------------------------------------------------------------
# Nothing may have changed except $OUT.  This is the check that keeps a release build from quietly
# rewriting a tracked file (the generated import library is the one that lives in the tree) or
# dropping scratch files into the repository.

tree_after=$(git status --porcelain --untracked-files=all)
if [ "$tree_before" != "$tree_after" ]; then
    echo "release: the build changed the working tree; that must not happen" >&2
    diff <(printf '%s\n' "$tree_before") <(printf '%s\n' "$tree_after") >&2 || true
    exit 1
fi

echo
echo "release: tree    $stage ($(du -sh "$stage" | cut -f1))"
echo "release: tarball $tarball ($(stat -c%s "$tarball") bytes)"
echo "release: sha256  $(sha256sum "$tarball" | cut -d' ' -f1)"
echo "release: gate    ${gate_line:-not run}"
