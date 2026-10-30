"""Point uf2fs.dll's WaitOnAddress import at a DLL we ship instead of the image's apiset.

The ReactOS 0.4.16 image resolves api-ms-win-core-* names through its apiset schema, so the DLL named in the
import table can never be provided by the medium (measured: the same missing-entry-point error with a
correctly named DLL in system32).  The import table names the DLL in an ASCII string, so this rewrites that
string to `f2fssynch.dll` -- a DLL that ships beside the provider and exports the three functions.  The
resulting image needs no other change: the loader fills the same three IAT slots from the new DLL.
"""
import sys

OLD = b'api-ms-win-core-synch-l1-2-0.dll\x00'
NEW = b'f2fssynch.dll'

def main(src, dst):
    data = bytearray(open(src, 'rb').read())
    at = data.find(OLD)
    if at < 0:
        print('nothing to patch (the apiset name is not in the import table)')
        return 1
    if data.find(OLD, at + 1) >= 0:
        print('refusing: the name occurs more than once')
        return 1
    padded = NEW + b'\x00' * (len(OLD) - len(NEW))
    assert len(padded) == len(OLD)
    data[at:at + len(OLD)] = padded
    open(dst, 'wb').write(bytes(data))
    print(f'patched {src} -> {dst}: import names {NEW.decode()} (string at 0x{at:x})')
    return 0

if __name__ == '__main__':
    sys.exit(main(sys.argv[1], sys.argv[2]))
