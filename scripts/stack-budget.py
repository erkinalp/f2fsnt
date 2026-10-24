#!/usr/bin/env python3
"""Reports the largest stack frames in a driver image, and what they mean for a kernel stack.

A kernel dispatch handler runs on a **12 KB** i386 stack -- `IopParseDevice -> IopMountVolume` has
already spent several kilobytes of it before a filesystem driver is entered -- and this project's core
holds on-disk structures *by value*, because their size is the disk layout and `f2fs-core` forbids
`unsafe`, so there is no zero-copy way to avoid the copies.

That makes frame size a correctness property of the build, not a style preference, and it is invisible
from the host: 4 KB frames are free in a user process, so every test passes and the driver faults on
the first real mount.  It was found exactly that way -- a page fault in `__alloca`, which is what a
function with a large frame calls to touch its stack pages.

usage: scripts/stack-budget.py <image> [--limit N]
exit status is 1 when any frame exceeds the limit, so it can gate a build.
"""
import re
import subprocess
import sys

DEFAULT_LIMIT = 1024


def frames(path):
    """(frame size, symbol, address) with a frame over 900 bytes, largest first."""
    out = subprocess.run(['i686-w64-mingw32-objdump', '-d', path],
                         capture_output=True, text=True, check=False).stdout
    name, addr, found = '?', 0, []
    for line in out.splitlines():
        m = re.match(r'^([0-9a-f]+) <(.*)>:', line)
        if m:
            addr, name = int(m.group(1), 16), m.group(2)
            continue
        m = re.search(r'sub\s+\$0x([0-9a-f]+),%esp', line)
        if m:
            size = int(m.group(1), 16)
            if size > 900:
                found.append((size, name, addr))
    return found


def main():
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    path = sys.argv[1]
    limit = DEFAULT_LIMIT
    if '--limit' in sys.argv:
        limit = int(sys.argv[sys.argv.index('--limit') + 1])
    found = sorted(frames(path), reverse=True)
    print(f'{path}: {len(found)} functions with a frame over 900 bytes')
    print('  (resolve an address with: i686-w64-mingw32-nm -nC <image> | grep -B1 -A1 <addr>)')
    over = 0
    for size, name, addr in found[:20]:
        mark = ''
        if size > limit:
            mark = '  <-- over the limit'
            over += 1
        print(f'  {size:6d}  @{addr:#010x}  {name[:78]}{mark}')
    if over:
        print(f'\n{over} frame(s) over {limit} bytes: a kernel dispatch handler cannot afford these.')
        return 1
    print(f'\nall within {limit} bytes')
    return 0


if __name__ == '__main__':
    sys.exit(main())
