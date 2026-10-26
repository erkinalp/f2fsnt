#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Execute the loader's actual relocation stub under an x86 emulator, in both directions.

The model in `model.py` reasons about *where* the stub's page must be; this runs the stub's machine code and
checks what it does.  The two are complementary, and only this one can catch a wrong `ja`/`jb`, a missing
`cld`, or a direction flag left set for the real-mode hand-off -- the failure modes that a code review reads
past.

The stub is position independent by construction (register and immediate operands only), so it can be placed
anywhere; the test copies its bytes out of the built object, puts it in a page, points the three registers at
a source and a destination, and runs until the `call ebp` that hands off to real mode.  What it does *not*
run is the hand-off itself: `ebp` is pointed at a trap address so the emulator stops exactly there.

Usage:
    stub_emu_test.py <path-to-linux.S.obj>        # the built object, as check-stub-size.sh takes it
Run it with the interpreter that has unicorn installed (a venv is fine).
"""
import struct
import subprocess
import sys

try:
    from unicorn import Uc, UC_ARCH_X86, UC_MODE_32, UC_HOOK_CODE
    from unicorn.x86_const import (
        UC_X86_REG_EAX, UC_X86_REG_EBP, UC_X86_REG_ECX, UC_X86_REG_EDI, UC_X86_REG_ESI,
        UC_X86_REG_EFLAGS, UC_X86_REG_EIP, UC_X86_REG_ESP,
    )
except ImportError:
    sys.exit("stub_emu_test: unicorn is not installed (python3 -m venv + pip install unicorn)")

# Where the test puts things.  Any address works -- the stub has no absolute references.
STUB_AT = 0x0010_0000
STACK_AT = 0x00F0_0000      # the stub pushes five arguments and a return address; it needs a real stack
STOP_AT = 0x0020_0000       # `ebp` points here, so the hand-off becomes the stop condition
MEM_AT = 0x0100_0000
MEM_LEN = 0x0020_0000


def stub_bytes(obj_path):
    """The stub's own bytes, taken from the built object rather than retyped here."""
    nm = "i686-w64-mingw32-nm"
    objcopy = "i686-w64-mingw32-objcopy"
    out = subprocess.run([nm, obj_path], capture_output=True, text=True, check=True).stdout
    start = end = None
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[2] == "LinuxRelocationStub":
            start = int(parts[0], 16)
        elif len(parts) == 3 and parts[2] == "LinuxRelocationStubEnd":
            end = int(parts[0], 16)
    if start is None or end is None:
        sys.exit("stub_emu_test: the stub labels are missing -- are they still .globl?")
    text = subprocess.run([objcopy, "-O", "binary", "--only-section=.text", obj_path, "/dev/stdout"],
                          capture_output=True, check=True).stdout
    return text[start:end], start, end


def run_stub(code, src, dst, size, fill):
    """Run the stub once; return the memory after it, and whether it reached the hand-off."""
    uc = Uc(UC_ARCH_X86, UC_MODE_32)
    uc.mem_map(0, 0x0300_0000)
    uc.mem_write(STUB_AT, code)

    # **Aperiodic on purpose.**  The first version used `(i*37+11) & 0xFF`, which has period 256, and the
    # overlap test shifts by 0x1000 -- 16 periods -- so a copy that corrupted its own source produced
    # byte-identical output and the test passed with the direction branch inverted.  Mixing in `i >> 8` makes
    # the pattern unique over any practical distance, which is what makes an overlap test able to fail.
    pattern = bytes((i * 37 + (i >> 8) + 11) & 0xFF for i in range(size)) if size else b""
    if size:
        uc.mem_write(src, pattern)
    # No canary: the obvious place for one (just past MEM_AT+MEM_LEN) is inside the *source* range for the
    # upward case, and writing it corrupted the pattern the copy was supposed to reproduce -- a false failure
    # that cost a debug cycle and explains the "first difference at 0xFF000" it reported.  The comparison
    # against the pattern is the real check.


    touched = {"stop": False}

    def on_code(uc, address, size_, user):
        if address == STOP_AT:
            touched["stop"] = True
            uc.emu_stop()

    uc.hook_add(UC_HOOK_CODE, on_code)

    uc.reg_write(UC_X86_REG_ESI, src)
    uc.reg_write(UC_X86_REG_EDI, dst)
    uc.reg_write(UC_X86_REG_ECX, size)
    uc.reg_write(UC_X86_REG_EBP, STOP_AT)
    uc.reg_write(UC_X86_REG_ESP, STACK_AT + 0x1000)   # a fresh stack, or the pushes go nowhere
    try:
        # No `until`: unicorn stops *before* executing an address given as `until`, so the hook that records
        # reaching the hand-off would never run and the test would report a false negative.  The hook is the
        # stop condition; `count` is only a safety cap.
        uc.emu_start(STUB_AT, 0, count=1 << 26)
    except Exception as exc:                                    # noqa: BLE001 - reported below
        return None, False, str(exc)

    flags = uc.reg_read(UC_X86_REG_EFLAGS)
    got = bytes(uc.mem_read(dst, size)) if size else b""
    return (got, flags, pattern), touched["stop"], None


def check(code, src, dst, size, label):
    result, stopped, error = run_stub(code, src, dst, size, None)
    if error:
        sys.exit(f"{label}: the emulator faulted: {error}")
    if not stopped:
        sys.exit(f"{label}: the stub never reached the real-mode hand-off")
    got, flags, pattern = result
    if got != pattern:
        first = next((i for i, (a, b) in enumerate(zip(got, pattern)) if a != b), None)
        sys.exit(f"{label}: the copy is wrong; first difference at {first}")
    if flags & (1 << 10):
        sys.exit(f"{label}: the direction flag is SET at the hand-off; real-mode code expects it clear")
    print(f"PASS {label}: {size} bytes, direction flag clear at the hand-off")


def self_test(obj_path):
    code, start, end = stub_bytes(obj_path)
    print(f"stub: {end - start} bytes from {obj_path} (0x{start:x}..0x{end:x})")
    checks = 0
    base = MEM_AT + 0x0010_0000
    # Downward: destination below source -- the case journey 10 exercises for real.
    check(code, base + 0x0040_0000, base, 0x30_0000, "downward, 3 MiB")
    checks += 1
    # Upward: destination above source -- the case no boot can reach.  This is the point of the test.
    check(code, base, base + 0x0040_0000, 0x30_0000, "upward, 3 MiB")
    checks += 1
    # Overlapping in both directions, which is where a wrong direction shows up as corruption rather than
    # as a missing copy: copy a range onto itself shifted by a few bytes.
    check(code, base + 0x1000, base, 0x20000, "downward overlapping")
    checks += 1
    check(code, base, base + 0x1000, 0x20000, "upward overlapping")
    checks += 1
    # Edges: one byte, and zero (which the loader checks for, but the stub must also survive).
    check(code, base + 8, base, 1, "one byte down")
    checks += 1
    check(code, base, base + 8, 1, "one byte up")
    checks += 1
    check(code, base, base + 0x100, 0, "zero length")
    checks += 1
    print(f"stub emulation: {checks} checks, 0 failed")
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: stub_emu_test.py <linux.S.obj>")
    sys.exit(self_test(sys.argv[1]))
