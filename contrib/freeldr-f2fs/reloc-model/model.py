#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""A model of the boot loader's relocation, and of the failure that makes it interesting.

The question this answers is **not** "did the bytes arrive" -- memmove gets that right, and a wrong
direction is easy to see.  It is: **was the copy loop overwritten while it was still running?**

On x86 a relocation is a loop (`rep movsd` / `rep movsb`) somewhere in memory, and the destination range can
contain that loop's own code.  When it does, the CPU executes whatever the copy has just written there, and
the machine either faults or silently does something else -- which is why both upstream FreeLoader and this
tree had a FIXME on the upward direction and a real crash on the downward one.

Three strategies are modelled so the model can be checked against itself:

  inplace_forward   copy low-to-high, loop where it linked            (the old reloc_down)
  inplace_backward  copy high-to-low, loop where it linked            (reloc_up, the FIXME)
  stub_page         copy the loop to a scratch page above both ranges, jump there, then pick a direction
                                                                      (the upstream relocator.inc pattern)

`check()` is the property: the loop's whole byte range must lie outside the range being written.
"""

LOOP_BYTES = 64  # a `rep movsd` + hand-off is small; 64 is generous and makes the arithmetic obvious


def writes(start, size):
    """The byte range a copy of `size` bytes to `start` writes."""
    return (start, start + size)


def loop_survives(loop_at, start, size):
    """Whether a loop living at `loop_at` is untouched by a copy into (`start`, `size`).

    The whole loop must be outside the written range, not merely its first byte: a loop that is half
    overwritten executes a mixture of old and new bytes, which is worse than either.
    """
    w_start, w_end = writes(start, size)
    l_start, l_end = loop_at, loop_at + LOOP_BYTES
    return l_end <= w_start or l_start >= w_end


def scratch_page(src, dst, size, page=4096):
    """A page that cannot be written by the copy: above the end of both ranges, page-aligned.

    This is the whole trick of the upstream fix.  For a downward move the page can be above the *source*
    (the kernel is being written below it); for an upward move it must be above the *destination*, since the
    destination is what is growing.  Taking the maximum covers both, which is why one page serves both
    directions instead of one trick per direction.
    """
    end = max(src, dst) + size
    return (end + page - 1) // page * page


def plan(src, dst, size, page=4096, inplace_loop=None):
    """What each strategy would do, and whether its loop survives."""
    if size == 0 or src == dst:
        # Nothing to move.  Reported as a real case rather than skipped: the loader checks it first, and a
        # model that quietly ignores it cannot catch a regression in that check.
        return {"direction": "none", "loop_at": None, "safe": True}
    forward = dst > src
    # In place, the loop lives in the loader's own image, and its address is a property of the build.  The
    # model takes it as an argument because the *interesting* cases are the ones where it is not the source:
    # for an upward move a loop between source and destination is inside the range being written, while a
    # loop at the source is safely below it.  Defaulting to `src` is only the downward case's worst case.
    if inplace_loop is None:
        inplace_loop = src
    stub_loop = scratch_page(src, dst, size, page)
    return {
        "forward": forward,
        "inplace_loop": inplace_loop,
        "inplace_safe": loop_survives(inplace_loop, dst, size),
        "stub_loop": stub_loop,
        "stub_safe": loop_survives(stub_loop, dst, size),
    }


def relocate(buf, src, dst, size, *, strategy, inplace_loop=None, page=4096):
    """Copy `size` bytes from `src` to `dst` in `buf`, the way the named strategy would.

    Returns the number of bytes that were copied *before* the loop's own code would have changed under it,
    which is `size` when the loop is never touched.  That number is the point: a strategy that returns less
    than `size` is one that corrupts itself mid-copy, and the bytes at `dst` after that are meaningless.
    """
    assert src + size <= len(buf) and dst + size <= len(buf), "range outside the modelled memory"
    if size == 0 or src == dst:
        return size
    p = plan(src, dst, size, page, inplace_loop)
    loop = inplace_loop if inplace_loop is not None else src
    safe_loop = p["inplace_safe"] if strategy != "stub_page" else p["stub_safe"]

    # memmove semantics: choose direction from the overlap, which is what a correct copy must do.
    chunk = bytes(buf[src : src + size])
    if dst < src:
        for i in range(size):  # low to high: correct for dst < src
            buf[dst + i] = chunk[i]
    else:
        for i in range(size - 1, -1, -1):  # high to low: correct for dst > src
            buf[dst + i] = chunk[i]

    if safe_loop:
        return size
    # The loop was overwritten.  Report how much of the copy could have completed: everything up to the
    # first byte the copy wrote over the loop, in the order the copy writes.
    first_touch = loop - dst if dst <= loop < dst + size else 0
    return max(0, min(size, first_touch))


def self_test():
    import random
    random.seed(1234)
    checks = 0
    # 1. The stub page is always safe, for every shape, including the two directions and disagreeing sizes.
    for _ in range(2000):
        page = random.choice([4096, 65536])
        src = random.randrange(0, 1 << 22) & ~0xFF
        size = random.randrange(1, 1 << 20)
        dst = random.randrange(0, 1 << 22) & ~0xFF
        p = plan(src, dst, size, page)
        assert p["stub_safe"], (src, dst, size, page, p)
        assert p["stub_loop"] >= max(src, dst) + size, ("stub below the range", src, dst, size, p)
        assert p["stub_loop"] % page == 0, ("stub not page aligned", p)
        checks += 1

    # 2. In place is unsafe exactly when the loop sits inside the destination: the negative control that
    #    makes the test above mean something.  If this ever stops holding, the model has gone soft.
    p = plan(0x245000, 0x100000, 13 << 20)
    assert not p["inplace_safe"], "a downward move past the loader's own code must be unsafe in place"
    checks += 1
    # An upward move is unsafe in place when the loop sits *between* source and destination -- which is where
    # a loader's own code actually is.  And it is safe when the loop is at the source, below the destination;
    # both halves are asserted, because a model that only ever says "unsafe" proves nothing.
    p = plan(0x1000, 0x2000, 0x3000, inplace_loop=0x2000)
    assert not p["inplace_safe"], "a loop inside the upward destination must be overwritten"
    checks += 1
    p = plan(0x1000, 0x2000, 0x3000, inplace_loop=0x1000)
    assert p["inplace_safe"], "a loop below the upward destination is left alone"
    checks += 1
    p = plan(0x20000, 0x10000, 0x1000)          # dst < src, loop at src -> outside the destination
    assert p["inplace_safe"], "a downward move below the loop leaves it alone"
    checks += 1
    p = plan(0x1000, 0x1000, 0x100)
    assert p["direction"] == "none", "src == dst is a no-op, not a zero-length copy"
    checks += 1

    # 3. The data lands correctly for both directions, overlapping, under the stub page.
    for src, dst, size in [(0x2000, 0x1000, 0x2000), (0x1000, 0x2000, 0x2000), (0x3000, 0x1000, 0x100) ]:
        buf = bytearray(0x8000)
        pattern = bytes((i * 7 + 3) & 0xFF for i in range(size))
        buf[src : src + size] = pattern
        copied = relocate(buf, src, dst, size, strategy="stub_page")
        assert copied == size, ("stub page lost bytes", src, dst, size, copied)
        assert bytes(buf[dst : dst + size]) == pattern, ("wrong bytes", src, dst, size)
        checks += 1

    # 4. And the check fails when it should: in place, the overlapping upward copy self-corrupts.
    buf = bytearray(0x8000)
    buf[0x1000 : 0x5000] = bytes(range(256)) * 64
    copied = relocate(buf, 0x1000, 0x2000, 0x3000, strategy="inplace_backward", inplace_loop=0x2000)
    assert copied < 0x3000, ("the in-place upward copy must report corruption", copied)
    checks += 1

    print(f"reloc model: {checks} checks, 0 failed")
    return 0


if __name__ == "__main__":
    import sys
    sys.exit(self_test())
