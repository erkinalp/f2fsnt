#!/usr/bin/env python3
"""Verify a tree -- on the host, or inside an F2FS image -- against a manifest.

`make-dataset.py` writes `manifest.sha256`; this reads it and re-checks every file.  The manifest is
the authority: it is built from the data before the data ever reaches a volume, so a mismatch means the
volume, not the copy, is wrong.

Two sources are supported on purpose, because the torture round has two halves:

* ``--dir DIR``   -- a tree the guest copied *off* the volume onto another volume, extracted on the
                     host.  This is the "copy it back out and checksum that" half;
* ``--image IMG`` -- an F2FS partition image, read with ``f2fsnt cat`` directly.  This is the
                     independent half: the bytes are re-read by our own reader without the NT driver
                     in the path at all, so a driver bug and a reader bug would have to coincide.

Exit status is 0 only when every file is present, the right size and the right digest.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import subprocess
import sys

MANIFEST = "manifest.sha256"

# One `f2fsnt ls -R` line, as `entry_line` in `crates/f2fs-cli/src/lib.rs` writes it:
#   <mode> <size right-aligned> ino=N links=N <path>
# The path is the authority for the whole rest of the line: it may contain spaces, so it has to
# be matched as a suffix rather than split on the last space (which is what this did, and it
# silently dropped "names/with a space and a  double  space.txt" from the extra-file audit).
ENTRY_LINE = re.compile(
    r"^(?P<mode>[-dlbcps])[-rwxsStT]{9}\s+\d+\s+ino=\d+\s+links=\d+\s+(?P<path>.+)$"
)


def read_manifest(path: str) -> list[tuple[str, int, str]]:
    entries = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            digest, size, rel = line.split("  ", 2)
            entries.append((digest, int(size), rel))
    return entries


class Source:
    """One way of reading the file named ``rel``, or None when it is absent."""

    def read(self, rel: str) -> bytes | None:  # pragma: no cover - overridden
        raise NotImplementedError

    def extra(self, known: set[str]) -> list[str]:  # pragma: no cover - overridden
        return []


class DirectorySource(Source):
    def __init__(self, root: str) -> None:
        self.root = root

    def read(self, rel: str) -> bytes | None:
        path = os.path.join(self.root, rel)
        if not os.path.isfile(path):
            return None
        with open(path, "rb") as handle:
            return handle.read()

    def extra(self, known: set[str]) -> list[str]:
        found = set()
        for base, _dirs, files in os.walk(self.root):
            for name in files:
                rel = os.path.relpath(os.path.join(base, name), self.root).replace(os.sep, "/")
                # The manifest travels with the data; it is not part of it.
                if rel == MANIFEST:
                    continue
                found.add(rel)
        return sorted(found - known)


class ImageSource(Source):
    """Reads through ``f2fsnt cat``, so the driver is not in the path."""

    def __init__(self, image: str, binary: str) -> None:
        self.image = image
        self.binary = binary

    def read(self, rel: str) -> bytes | None:
        result = subprocess.run(
            [self.binary, "cat", self.image, "/" + rel],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if result.returncode != 0:
            return None
        return result.stdout

    def extra(self, known: set[str]) -> list[str]:
        result = subprocess.run(
            [self.binary, "ls", "-R", self.image],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
        )
        if result.returncode != 0:
            return []
        found = set()
        for line in result.stdout.decode("utf-8", "replace").splitlines():
            match = ENTRY_LINE.match(line.rstrip("\r"))
            if match is None:
                continue
            # A directory is not an entry the manifest names.  The manifest lists files only
            # (`empty-directory` deliberately has no entry), so counting the listing's directories
            # as files reported every subdirectory on the volume as an EXTRA -- measured on a
            # host-built volume carrying this very dataset, where all thirteen directories came
            # back as extras and the run could never pass.
            if match.group("mode") == "d":
                continue
            path = match.group("path")
            if path.startswith("/"):
                found.add(path[1:])
        return sorted(found - known)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--manifest", required=True)
    parser.add_argument("--dir", help="verify a host directory")
    parser.add_argument("--image", help="verify an F2FS partition image through f2fsnt")
    parser.add_argument("--f2fsnt", default="target/release/f2fsnt")
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args(argv)

    if bool(args.dir) == bool(args.image):
        parser.error("exactly one of --dir and --image is required")

    entries = read_manifest(args.manifest)
    source: Source = DirectorySource(args.dir) if args.dir else ImageSource(args.image, args.f2fsnt)
    known = {rel for _digest, _size, rel in entries}

    bad = 0
    for digest, size, rel in entries:
        data = source.read(rel)
        if data is None:
            print(f"MISSING  {rel}")
            bad += 1
            continue
        if len(data) != size:
            print(f"SIZE     {rel}: {len(data)} bytes, expected {size}")
            bad += 1
            continue
        got = hashlib.sha256(data).hexdigest()
        if got != digest:
            print(f"DIGEST   {rel}: {got} != {digest}")
            bad += 1

    for rel in source.extra(known):
        print(f"EXTRA    {rel}")
        bad += 1

    if bad:
        print(f"FAIL: {bad} of {len(entries)} entries did not match")
        return 1
    if not args.quiet:
        total = sum(size for _digest, size, _rel in entries)
        print(f"OK: {len(entries)} files, {total} bytes, every digest matches")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
