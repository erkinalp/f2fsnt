#!/usr/bin/env python3
"""Measure the NT structures the driver holds as byte arrays, from the headers themselves.

Every offset in `crates/f2fs-nt/src/irp.rs` comes from here.  The C compiler -- not this project's
arithmetic -- is asked for `sizeof` and `offsetof`, and it emits them as constants in generated
assembly, which this reads back.  Two things about doing it this way are worth stating:

  * **it works for any architecture.**  The same source compiled with the i686 and the x86-64
    mingw-w64 compilers produces two sets of numbers, and `irp.rs` selects between them by
    `target_pointer_width`.  That is the difference between a port and a guess: `IRP`'s size goes
    from 208 to something smaller and every field after a pointer move with it.
  * **the i386 PE ABI prefixes symbol names with `_`.**  The first version of this parser matched only
    `off_*` and silently found zero offsets in the 32-bit output -- a measurement that reports
    nothing looks like a failed build, not a wrong parser.

Usage: measure.py <assembly-file> [<assembly-file> ...]  -> prints one column per file, and JSON.
"""
import json
import re
import sys

LABEL = re.compile(r'^_?off_([A-Za-z_0-9]+):')
VALUE = re.compile(r'^\s*\.(quad|long|word|byte)\s+(-?\d+)')


def parse(path):
    offsets = {}
    lines = open(path, errors='replace').read().split('\n')
    for i, line in enumerate(lines):
        match = LABEL.match(line.strip())
        if not match:
            continue
        for j in range(i + 1, min(i + 4, len(lines))):
            value = VALUE.match(lines[j])
            if value:
                offsets[match.group(1)] = int(value.group(2))
                break
    return offsets


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    tables = [parse(p) for p in sys.argv[1:]]
    names = sorted(set().union(*tables)) if tables else []
    width = max((len(n) for n in names), default=4) + 2
    print("name".ljust(width) + "".join(p.rsplit('/', 1)[-1].rjust(8) for p in sys.argv[1:]))
    for name in names:
        row = name.ljust(width)
        for table in tables:
            row += str(table.get(name, '--')).rjust(8)
        print(row)
    missing = [p for p, t in zip(sys.argv[1:], tables) if not t]
    if missing:
        print(f"WARNING: no offsets found in {', '.join(missing)} -- check the label prefix")
    print(json.dumps(tables[0] if len(tables) == 1 else tables))
    return 0


if __name__ == '__main__':
    sys.exit(main())
