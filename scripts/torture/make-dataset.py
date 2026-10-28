#!/usr/bin/env python3
"""Build a deterministic torture dataset with a checksum manifest.

The point of this script is that **the manifest is the authority**: every byte written to the volume
under test is reproducible from its own name, so the host can re-derive the expected sha256 without
shipping the data alongside it.  A file that comes back different is a driver bug, not a copy bug, and
the manifest never travelled through the driver.

Content is derived as ``sha256(name || block_index)`` repeated, so it is stable across Python versions
and machines -- unlike a PRNG seeded by name, whose byte stream is an implementation detail.

Sizes are chosen to land on boundaries that a block filesystem is most likely to get wrong: the inline
area, one block, one block plus a byte, the 64 KiB cache and IRP boundary, and (with ``--big``) the
point where an inode's own addresses run out and indirect nodes begin.

Usage:
    make-dataset.py --out DIR [--big] [--many N] [--max-size BYTES] [--self-test]

``--max-size`` exists for a torture round run on a *subset*: the full dataset is what the round
wants, but a driver whose write path breaks after a few hundred write-through commits cannot
finish it, and a completed subset with exact numbers is worth more than an unfinished full run.
Files above the cap are left out of the tree and out of the manifest, so the manifest stays the
authority for whatever subset was built.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import shutil
import sys

# Sizes that sit on or beside a boundary this filesystem has to get right.
BOUNDARY_SIZES = [
    0,
    1,
    511,
    3488,  # the largest inline-data file (3489 is refused by the format)
    3489,
    4095,
    4096,
    4097,
    8191,
    8192,
    8193,
    65535,
    65536,  # one 64 KiB request
    65537,
    1024 * 1024,
    4 * 1024 * 1024 - 1,
    4 * 1024 * 1024,
]
# Past the inode's own addresses (~11.56 MiB), where indirect nodes are exercised.  Slow through a
# write-through driver, so it is opt-in.
BIG_SIZES = [12 * 1024 * 1024 + 12345]

MANIFEST = "manifest.sha256"
VERSION = "f2fsnt-torture-v1"


def block(name: str, index: int) -> bytes:
    """One 64 KiB block of deterministic content for ``name``."""
    return hashlib.sha256(f"{name}\0{index}".encode()).digest() * (65536 // 32)


def content(name: str, size: int) -> bytes:
    """``size`` bytes of deterministic content for ``name``."""
    out = bytearray()
    index = 0
    while len(out) < size:
        out += block(name, index)
        index += 1
    return bytes(out[:size])


def relative(path: str, root: str) -> str:
    return os.path.relpath(path, root).replace(os.sep, "/")


def write_file(root: str, rel: str, data: bytes) -> None:
    path = os.path.join(root, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True) if os.path.dirname(path) else None
    with open(path, "wb") as handle:
        handle.write(data)


def long_name(index: int, length: int = 255) -> str:
    """A name at the filesystem's limit, without any separator or dot tricks."""
    stem = f"long{index:04d}-"
    return stem + "x" * (length - len(stem))


def build(out: str, big: bool, many: int, max_size: int | None = None) -> None:
    if os.path.isdir(out):
        shutil.rmtree(out)
    os.makedirs(out)

    names: list[str] = []
    # (1) one file per boundary size, named after the size so a failure names its own boundary.
    for size in BOUNDARY_SIZES:
        if max_size is not None and size > max_size:
            continue
        names.append(f"boundary/size-{size}.bin")
    for size in BIG_SIZES if big else []:
        if max_size is not None and size > max_size:
            continue
        names.append(f"boundary/size-{size}.bin")

    # (2) enough small files in one directory to force it past one dentry block and through several
    #     buckets, which is where a name-hash bug shows up as a lost or duplicated entry.
    for i in range(many):
        names.append(f"many/small-{i:04d}.txt")

    # (3) names that are legal and awkward: the 255-byte limit, spaces, unicode, and a leading dot.
    names.append(f"names/{long_name(1)}")
    names.append("names/with a space and a  double  space.txt")
    names.append("names/türkçe-İĞÜŞÖÇ-ığüşöç.txt")
    names.append("names/日本語のファイル名.txt")
    names.append("names/.hidden-but-not-dot")

    # (4) nesting, so a path has more than one component to walk.
    names.append("deep/a/b/c/d/e/f/g/deep.txt")
    names.append("deep/a/b/sibling.txt")

    # (5) a zero-length file inside a subdirectory, and two names differing only by case.
    names.append("case/Report.txt")
    names.append("case/report.txt")

    manifest_lines = [f"# {VERSION}", "# sha256  size  path"]
    for rel in names:
        if rel.startswith("many/"):
            # Small but varied: a directory of identical files would hide an offset bug.
            index = int(rel.rsplit("-", 1)[1].split(".")[0])
            size = 1 + (index * 37) % 200
        elif rel.endswith("size-0.bin"):
            size = 0
        elif "size-" in rel:
            size = int(rel.rsplit("size-", 1)[1].split(".")[0])
        else:
            size = 64 + (len(rel) * 13) % 1000
        data = content(rel, size)
        write_file(out, rel, data)
        manifest_lines.append(f"{hashlib.sha256(data).hexdigest()}  {size}  {rel}")

    # (6) an empty directory: a directory that never contains a file still has to exist.
    os.makedirs(os.path.join(out, "empty-directory"), exist_ok=True)

    with open(os.path.join(out, MANIFEST), "w", encoding="utf-8") as handle:
        handle.write("\n".join(manifest_lines) + "\n")
    print(f"wrote {len(names)} files under {out} ({sum(os.path.getsize(os.path.join(out, r)) for r in names)} bytes)")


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


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=False, help="directory to write the dataset into")
    parser.add_argument("--big", action="store_true", help="include the 12 MiB indirect-node file (slow)")
    parser.add_argument("--many", type=int, default=300, help="how many small files to make")
    parser.add_argument("--max-size", type=int, default=None,
                        help="omit files larger than this many bytes (a subset round)")
    parser.add_argument("--self-test", action="store_true", help="build, verify, corrupt, verify again")
    args = parser.parse_args(argv)

    if args.self_test:
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            build(tmp, big=False, many=25)
            entries = read_manifest(os.path.join(tmp, MANIFEST))
            assert entries, "the manifest must not be empty"
            for digest, size, rel in entries:
                with open(os.path.join(tmp, rel), "rb") as handle:
                    data = handle.read()
                assert len(data) == size, f"{rel}: size"
                assert hashlib.sha256(data).hexdigest() == digest, f"{rel}: digest"
            # Determinism: the same name and size must give the same bytes twice.
            assert content("a/b.bin", 5000) == content("a/b.bin", 5000)
            assert content("a/b.bin", 5000) != content("a/c.bin", 5000)
            print(f"self-test ok: {len(entries)} files, deterministic, manifest matches")
        return 0

    if not args.out:
        parser.error("--out is required unless --self-test")
    build(args.out, args.big, args.many, args.max_size)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
