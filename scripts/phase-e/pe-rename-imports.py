#!/usr/bin/env python3
"""Rename the DLL imports of a PE file by rewriting each import descriptor's name in place.

The uF2FS provider imports four things the ReactOS 0.4.16 image cannot satisfy, and the medium ships shims
under different names.  A DLL placed at the *apiset* name does not work (ReactOS resolves `api-ms-win-core-*`
through its schema), so the import has to name the shim, and a PE's import name is a NUL-terminated string
whose length cannot change -- these substitutions are all equal or shorter and are padded with NULs.

**Rewrite the descriptors, not a byte search.**  A search-and-replace over the file also matches strings that
happen to sit in the same section, and it is what once emptied five import descriptors (they then pointed at
zeroed bytes and the DLL could not load).  Reading the descriptor table and rewriting exactly the strings it
names is small and checkable, which is why it lives here.

Usage: pe-rename-imports.py <pe-file> <old=newname> [<old=new> ...]
"""
import struct
import sys

MAPPING = {
    "kernel32.dll": "k32f2fs.dll",
    "ws2_32.dll": "wf2fs.dll",
    "api-ms-win-core-synch-l1-2-0.dll": "f2fsshim.dll",
    "bcryptprimitives.dll": "f2fsshim.dll",
}

# Every replacement must be **no longer** than the name it replaces: a PE import name is a NUL-terminated
# string in place, and writing a longer one shifts the rest of `.idata` -- which is how an earlier version of
# this tool left five descriptors pointing at zeroed bytes (ws2f2fs.dll is 12 bytes, ws2_32.dll is 10).


def sections(data):
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    nsec = struct.unpack_from("<H", data, pe + 6)[0]
    opt = pe + 24
    magic = struct.unpack_from("<H", data, opt)[0]
    dd = opt + (96 if magic == 0x10B else 112)
    so = opt + struct.unpack_from("<H", data, pe + 20)[0]
    out = []
    for i in range(nsec):
        off = so + i * 40
        vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", data, off + 8)
        out.append((vaddr, vsize, rawptr, rawsize))
    return dd, out


def rva_to_off(sects, rva):
    for vaddr, vsize, rawptr, rawsize in sects:
        if vaddr <= rva < vaddr + max(vsize, rawsize):
            return rawptr + (rva - vaddr)
    return None


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    path = argv[1]
    mapping = dict(MAPPING)
    for arg in argv[2:]:
        old, _, new = arg.partition("=")
        mapping[old.lower()] = new

    data = bytearray(open(path, "rb").read())
    dd, sects = sections(data)
    imp_rva, imp_size = struct.unpack_from("<II", data, dd + 8)
    desc = rva_to_off(sects, imp_rva)
    if desc is None:
        print("no import directory")
        return 1

    renamed = 0
    index = 0
    while True:
        entry = desc + index * 20
        name_rva = struct.unpack_from("<I", data, entry + 12)[0]
        if name_rva == 0:
            break
        name_off = rva_to_off(sects, name_rva)
        if name_off is None:
            print("descriptor %d: name RVA %#x not mapped" % (index, name_rva))
            return 1
        end = data.index(b"\0", name_off)
        name = bytes(data[name_off:end]).decode("ascii", "replace")
        new = mapping.get(name.lower())
        if new is not None and len(new) > len(name):
            print("  %-34s REFUSED: %s is longer than the name it replaces" % (name, new))
            return 1
        if new is not None and new.lower() != name.lower():
            encoded = new.encode("ascii") + b"\0" * (end - name_off - len(new))
            data[name_off:end] = encoded
            print("  %-34s -> %s" % (name, new))
            renamed += 1
        else:
            print("  %-34s (kept)" % name)
        index += 1

    open(path, "wb").write(bytes(data))
    print("%d import name(s) renamed in %s" % (renamed, path))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
