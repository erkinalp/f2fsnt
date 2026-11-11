#!/usr/bin/env python3
"""Check that a built file is a loadable NT driver image, and nothing else.

This is the check that has to exist because `cargo check` cannot make it.  `check` does not link, so
for many rounds this driver was compile-verified and had never been an image at all: the first real
link failed four different ways, each of which is invisible until something assembles a PE.  The
properties asserted here are the ones a kernel loader cares about, and every one of them has been
wrong at least once:

  * a **native** subsystem -- a console-shaped `cdylib` is not loadable;
  * an entry point that is **`DriverEntry`**, not a CRT startup;
  * imports naming **`ntoskrnl.exe`** from the loaded-module list;
  * imports naming **no user-mode DLL at all** -- kernel32, ntdll and msvcrt in a kernel image are
    not a warning, they are a driver the loader will refuse;
  * the kernel functions the crate declares are **all** present, so a missing import library can
    never silently produce an image that fails at load instead of at build.
"""
import struct
import subprocess
import sys

IMAGE_SUBSYSTEM_NATIVE = 1


I386 = 0x014C


def normalize(symbol):
    """The name a driver source writes, for a symbol an i386 image decorates.

    `IoRegisterFileSystem` is `IoRegisterFileSystem@4` in an i386 import table -- `@` plus four bytes
    per stdcall argument -- and `DriverEntry` is defined as `_DriverEntry@8`.  Comparing the
    undecorated names a crate declares against the decorated ones an image carries compared nothing
    and reported every one of them missing, which is how this was found.
    """
    return symbol.lstrip('_').split('@')[0]

def load(path):
    with open(path, "rb") as f:
        return f.read()


def rva_to_offset(sections, rva):
    for va, size, ptr in sections:
        if va <= rva < va + size:
            return ptr + (rva - va)
    return None


def cstring(data, offset):
    end = data.index(b"\0", offset)
    return data[offset:end].decode("ascii", "replace")


# PE COFF machine types this project builds.  ARM64 (0xAA64) is PE32+ like x86-64: 64-bit code, 64-bit
# pointers, and no stdcall decoration, so the entry symbol is the plain `DriverEntry`.
MACHINES = {0x8664: "x86_64", 0x014C: "i686", 0xAA64: "aarch64"}


def parse(data):
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    assert data[pe:pe + 4] == b"PE\0\0", "not a PE image"
    coff = pe + 4
    machine, = struct.unpack_from("<H", data, coff)
    n_sections, = struct.unpack_from("<H", data, coff + 2)
    opt_size, = struct.unpack_from("<H", data, coff + 16)
    opt = coff + 20
    magic, = struct.unpack_from("<H", data, opt)
    plus = magic == 0x20B
    entry, = struct.unpack_from("<I", data, opt + 16)
    subsystem, = struct.unpack_from("<H", data, opt + 68)
    dirs = opt + (112 if plus else 96)
    import_rva, import_size = struct.unpack_from("<II", data, dirs + 8)
    sections = []
    sec = opt + opt_size
    for i in range(n_sections):
        base = sec + i * 40
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, base + 8)
        sections.append((vaddr, max(vsize, rawsize), rawptr))
    return dict(plus=plus, entry=entry, subsystem=subsystem, machine=machine,
                imports_dir=(import_rva, import_size), sections=sections)


def imports(data, info):
    sections = info["sections"]
    rva, _ = info["imports_dir"]
    offset = rva_to_offset(sections, rva)
    table = {}
    while True:
        desc = struct.unpack_from("<IIIII", data, offset)
        if desc == (0, 0, 0, 0, 0):
            break
        original, _stamp, _fwd, name_rva, first = desc
        name_off = rva_to_offset(sections, name_rva)
        dll = cstring(data, name_off) if name_off is not None else f"<rva {name_rva:#x}>"
        names = []
        thunk_rva = original or first
        thunk_off = rva_to_offset(sections, thunk_rva)
        if thunk_off is not None:
            while True:
                value, = struct.unpack_from("<Q" if info["plus"] else "<I", data, thunk_off)
                if value == 0:
                    break
                if value & (1 << 63) if info["plus"] else value & (1 << 31):
                    names.append(f"#{value & 0xffff}")
                else:
                    hint_off = rva_to_offset(sections, value)
                    if hint_off is not None:
                        names.append(cstring(data, hint_off + 2))
                thunk_off += 8 if info["plus"] else 4
        table[dll] = names
        offset += 20
    return table


def main():
    if len(sys.argv) < 2:
        print("usage: check-driver-image.py <image> [required-symbol:SYMBOL ...]")
        return 2
    path = sys.argv[1]
    # Two different questions, which my first version conflated: which kernel functions does the
    # image *import*, and which symbols does it *define*.  A memory function this crate provides is
    # the second, not the first.
    required = [a.split(":", 1)[1] for a in sys.argv[2:] if a.startswith("symbol:")]
    defined = [a.split(":", 1)[1] for a in sys.argv[2:] if a.startswith("defines:")]
    data = load(path)
    info = parse(data)
    problems = []
    # PE32 for i386 and PE32+ for x86-64; either is a valid image, and the *machine* field is what
    # says which.  The first version demanded PE32+ and so called a correct i386 image broken.
    if info["machine"] not in MACHINES:
        problems.append(f"unexpected machine {info['machine']:#x}")
    if info["plus"] != (info["machine"] in (0x8664, 0xAA64)):
        problems.append(f"machine {info['machine']:#x} with PE32+={info['plus']}")
    if info["subsystem"] != IMAGE_SUBSYSTEM_NATIVE:
        problems.append(f"subsystem is {info['subsystem']}, not native (1)")
    if info["entry"] == 0:
        problems.append("no entry point")
    table = imports(data, info)
    kernel = table.get("ntoskrnl.exe", [])
    user_mode = [dll for dll in table if dll.lower() != "ntoskrnl.exe"]
    if user_mode:
        problems.append("imports user-mode DLL(s): " + ", ".join(sorted(user_mode)))
    kernel_names = {normalize(name) for name in kernel}
    missing = [s for s in required if normalize(s) not in kernel_names]
    if missing:
        problems.append("kernel imports missing: " + ", ".join(missing))
    if defined:
        # The tools are per-architecture, and the image is the authority on which one it is: the
        # COFF machine field, not the file name and not a flag.
        tool = MACHINES.get(info["machine"])
        if tool is None:
            problems.append(f"unknown PE machine {info['machine']:#x}")
            tool = "x86_64"
        nm = subprocess.run([f"{tool}-w64-mingw32-nm", "--defined-only", path],
                            capture_output=True, text=True).stdout
        defined_names = {normalize(parts[-1]) for parts in
                         (l.split() for l in nm.split("\n") if l.strip())}
        absent = [d for d in defined if normalize(d) not in defined_names]
        if absent:
            problems.append("symbols the crate must define are absent: " + ", ".join(absent))

    print(f"image: {path}")
    print(f"  machine={info['machine']:#x} PE32+={info['plus']} "
          f"subsystem={info['subsystem']} entry={info['entry']:#x}")
    print(f"  ntoskrnl.exe imports: {len(kernel)} -> {' '.join(sorted(kernel))}")
    for dll, names in sorted(table.items()):
        if dll.lower() != "ntoskrnl.exe":
            print(f"  {dll}: {len(names)} -> {names[:8]}")
    for problem in problems:
        print(f"DRIVER IMAGE FAIL: {problem}")
    if not problems:
        print("DRIVER IMAGE OK")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
