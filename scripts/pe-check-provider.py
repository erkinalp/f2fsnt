#!/usr/bin/env python3
"""Check that the ReactOS 0.4.16 `uf2fs.dll` can load, and that its shims actually cover it.

This is the check that exists because 1.0.0 shipped a provider that could not load on the image it was
built for: `uf2fs.dll` statically imported NT 6 entry points (`kernel32.dll!CompareStringOrdinal`,
`ws2_32.dll!GetHostNameW`, the `api-ms-win-core-synch` wait/wake calls and `bcryptprimitives!ProcessPrng`)
that ReactOS 0.4.16 does not have.  The loader printed

    (ntdll/ldr/ldrpe.c:1034) Failed to snap kernel32.dll!CompareStringOrdinal for uf2fs.dll

and the installer showed an "Entry Point Not Found" box.  The fix has two halves, and this checker asserts
both of them against the artefacts that will ship:

  1. **the renamed provider's import table names no DLL the image cannot satisfy** -- a rename of
     `kernel32.dll` to `k32f2fs.dll` is pointless if one descriptor keeps the old name, and there were two
     `kernel32` descriptors (one upper-case) in the table;
  2. **every function the renamed provider imports from a shim is exported by that shim** -- a forwarder
     list that is one name short is exactly as fatal as no shim at all, and the list is long (109 kernel32
     names), so it is parsed rather than eyeballed.

Both halves are read from the PE files themselves.  `objdump -p` was what found the 1.0.0 defect, but its
text output is a rendering, not a contract; the import and export directories are the contract.

Usage:
    pe-check-provider.py <renamed-uf2fs.dll> --shim=<name>=<path> [--shim=...]
    pe-check-provider.py <plain-uf2fs.dll> --plain

`--plain` is the other half of "do not silently replace the plain DLL": the NT 6+ build must still import the
real DLLs (its whole point is that it does not need the shims), so a renamed file in its place is a failure.

Exit status: 0 when the claim holds, 1 when it does not.
"""
import struct
import sys

PE32_MAGIC = 0x10B
PE32_PLUS_MAGIC = 0x20B

# What the 0.4.16 image cannot satisfy.  A release provider for that image may import NONE of these
# directly: it must name a shim instead, and the shims are shipped beside it.
FORBIDDEN = ("kernel32.dll", "ws2_32.dll", "bcryptprimitives.dll")
FORBIDDEN_PREFIXES = ("api-ms-win-core-",)
# `msvcrt.dll`, `ntdll.dll` and `userenv.dll` are importable on 0.4.16 and are deliberately not checked.


class Pe:
    """The two directories this script needs, read from the file itself."""

    def __init__(self, path):
        self.path = path
        with open(path, "rb") as f:
            self.data = f.read()
        if self.data[:2] != b"MZ":
            raise SystemExit(f"{path}: not a PE file (no MZ header)")
        pe = struct.unpack_from("<I", self.data, 0x3C)[0]
        if self.data[pe:pe + 4] != b"PE\0\0":
            raise SystemExit(f"{path}: not a PE file (no PE signature)")
        nsec = struct.unpack_from("<H", self.data, pe + 6)[0]
        opt_size = struct.unpack_from("<H", self.data, pe + 20)[0]
        opt = pe + 24
        magic = struct.unpack_from("<H", self.data, opt)[0]
        if magic == PE32_MAGIC:
            self.dd = opt + 96
        elif magic == PE32_PLUS_MAGIC:
            self.dd = opt + 112
        else:
            raise SystemExit(f"{path}: unknown optional-header magic {magic:#x}")
        self.magic = magic
        so = opt + opt_size
        self.sections = []
        for i in range(nsec):
            off = so + i * 40
            vsize, vaddr, rawsize, rawptr = struct.unpack_from("<IIII", self.data, off + 8)
            self.sections.append((vaddr, vsize, rawptr, rawsize))

    def directory(self, index):
        return struct.unpack_from("<II", self.data, self.dd + index * 8)

    def offset(self, rva):
        for vaddr, vsize, rawptr, rawsize in self.sections:
            if vaddr <= rva < vaddr + max(vsize, rawsize):
                return rawptr + (rva - vaddr)
        return None

    def cstring(self, rva):
        off = self.offset(rva)
        if off is None:
            return None
        end = self.data.index(b"\0", off)
        return self.data[off:end].decode("ascii", "replace")

    def imports(self):
        """[(dll_name, [(kind, name_or_ordinal), ...]), ...] in descriptor order."""
        rva, _size = self.directory(1)
        if rva == 0:
            return []
        base = self.offset(rva)
        if base is None:
            raise SystemExit(f"{self.path}: import directory RVA {rva:#x} is not mapped")
        out = []
        index = 0
        while True:
            oft, _stamp, _chain, name_rva, ft = struct.unpack_from("<IIIII", self.data, base + index * 20)
            if name_rva == 0:
                break
            dll = self.cstring(name_rva)
            functions = []
            thunk_off = self.offset(oft or ft)
            if thunk_off is not None:
                width = 4 if self.magic == PE32_MAGIC else 8
                while True:
                    entry = struct.unpack_from("<I", self.data, thunk_off)[0] if width == 4 else \
                        struct.unpack_from("<Q", self.data, thunk_off)[0]
                    if entry == 0:
                        break
                    if entry & (1 << (width * 8 - 1)):
                        functions.append(("ordinal", entry & 0xFFFF))
                    else:
                        # IMAGE_IMPORT_BY_NAME: a two-byte hint, then the name.
                        functions.append(("name", self.cstring(entry + 2)))
                    thunk_off += width
            out.append((dll, functions))
            index += 1
        return out

    def exports(self):
        """The exported names, as the loader sees them."""
        rva, _size = self.directory(0)
        if rva == 0:
            return []
        base = self.offset(rva)
        if base is None:
            return []
        (_chars, _stamp, _maj, _min, _name, _base, _nfunc, nnames, _funcs, names, _ords) = \
            struct.unpack_from("<IIHHIIIIIII", self.data, base)
        names_off = self.offset(names)
        if names_off is None:
            return []
        out = []
        for i in range(nnames):
            name_rva = struct.unpack_from("<I", self.data, names_off + i * 4)[0]
            name = self.cstring(name_rva)
            if name:
                out.append(name)
        return out


def is_forbidden(dll):
    if dll is None:
        return False
    lowered = dll.lower()
    return lowered in FORBIDDEN or lowered.startswith(FORBIDDEN_PREFIXES)


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    provider_path = argv[1]
    plain = False
    shims = {}
    for arg in argv[2:]:
        if arg == "--plain":
            plain = True
            continue
        if not arg.startswith("--shim="):
            print(f"unknown argument {arg!r}\n")
            print(__doc__)
            return 2
        name, _, path = arg[len("--shim="):].partition("=")
        if not name or not path:
            print(f"--shim= wants NAME=PATH, got {arg!r}")
            return 2
        shims[name.lower()] = path

    provider = Pe(provider_path)
    imports = provider.imports()
    failures = []

    print(f"provider: {provider_path}")
    for dll, functions in imports:
        print(f"  imports {dll or '<unknown>'} ({len(functions)} function(s))")

    forbidden = sorted({dll for dll, _ in imports if is_forbidden(dll)})
    if plain:
        # The NT 6+ build must NOT be renamed: it is the variant that does not need the shims, and a
        # renamed copy here would mean an NT 6+ user silently gets a DLL that depends on four extra files.
        if not forbidden:
            print("  PLAIN FAILURE: no forbidden import at all -- this looks renamed, not the plain build")
            return 1
        print("  plain variant: imports " + ", ".join(forbidden) + " (as the NT 6+ build must)")
        print("PROVIDER OK")
        return 0

    if forbidden:
        for dll in forbidden:
            print(f"  FORBIDDEN: imports {dll} directly; ReactOS 0.4.16 cannot satisfy it")
        failures.append("the provider still imports a DLL the image does not have")
    else:
        print("  forbidden imports: none (kernel32, ws2_32, bcryptprimitives and api-ms-win-core-* are gone)")

    # Every shim named on the command line must be imported by the provider and must cover every function
    # the provider takes from it.  An uncovered name is a load failure at the first call, which on this
    # image means the wizard's "Entry Point Not Found" box rather than a diagnosable error.
    seen = set()
    for name, path in sorted(shims.items()):
        shim = Pe(path)
        exported = set(shim.exports())
        wanted = []
        for dll, functions in imports:
            if (dll or "").lower() == name:
                wanted.extend(functions)
        seen.add(name)
        if not wanted:
            print(f"  {name}: the provider imports nothing from it (shim present but unused)")
            continue
        missing = [value for kind, value in wanted if kind == "name" and value not in exported]
        ordinals = [value for kind, value in wanted if kind == "ordinal"]
        if ordinals:
            failures.append(f"{name}: the provider imports by ordinal, which this check cannot verify")
            print(f"  {name}: ORDINAL imports {ordinals} -- cannot be checked against a name export table")
        if missing:
            failures.append(f"{name}: {len(missing)} import(s) not exported")
            print(f"  {name}: {len(missing)} of {len(wanted)} import(s) NOT exported:")
            for value in sorted(missing):
                print(f"    missing {value}")
        else:
            print(f"  {name}: {len(wanted)}/{len(wanted)} import(s) exported by the shim "
                  f"({len(exported)} export(s) total)")

    # A shim the release ships but the provider never names is dead weight the medium still copies to
    # system32; say so rather than silently shipping it.
    for dll, _ in imports:
        if dll and dll.lower() not in shims and not is_forbidden(dll) and dll.lower().endswith("f2fs.dll"):
            print(f"  note: imports {dll}, which is not one of the shims given to this check")

    if failures:
        for failure in failures:
            print(f"PROVIDER FAIL: {failure}")
        return 1
    print("PROVIDER OK")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
