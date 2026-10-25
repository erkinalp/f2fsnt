#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Build a bzImage-protocol probe payload for journey 10.

Why this exists
---------------
Journey 10 has to prove that a >11.56 MiB file was read correctly from the payload volume,
not merely that *something* got control.  FreeLoader's BootType=Linux is the only boot type in
this tree that reads a whole file (BootSectorFile reads exactly 512 bytes), so the probe is
shaped like a Linux kernel:

    bytes 0..511          boot sector: 0xAA55 at 0x1FE, SetupSectors=2 at 0x1F1
    bytes 512..1535       setup: header at 0x202, code entered at 0x9020:0000 in real mode
    bytes 1536..EOF       the "kernel" image: read and relocated to 0x100000

SetupSectors is 2, not 1, and that is load-bearing.  linuxboot.c reads the setup as
`ArcRead(file, setup+512, SetupSectorSize - 512)`; with SetupSectors == 1 that length is 0, and
a zero-byte read walks FreeLoader's FAT driver into the
`ASSERT(LengthInCluster <= BytesPerCluster && LengthInCluster > 0)` at fat.c:1278 -- so the
machine dies *before* the kernel is read, with the assertion on the VGA console and nothing on
the serial port.  A real bzImage has multiple setup sectors, which is why nobody sees this.
The second setup sector is padding here.

The setup code prints E2E:F2FS:PAYLOAD:ALIVE, then checksums the relocated image in place
(unreal mode) and prints E2E:F2FS:PAYLOAD:CHECKSUM:OK|FAIL with the value it computed.  The
host knows the expected value, so a reader that returns the right bytes for the first clusters
and garbage for the rest cannot pass.

Size and checksum are compile-time constants in the setup code, so the payload is
self-describing: no side channel tells it what to expect.

Usage:
    linux-probe.py --out PAYLOAD.bin [--kernel-bytes N] [--setup PATH] [--nasm PATH]
    linux-probe.py --self-test

The default kernel image is 13 MiB (the file is 1024 bytes longer: boot sector + setup), which is
  * > 11.56 MiB, so f2fs's inode has left i_addr[923] and i_nid[0..1] behind and is walking
    the indirect node (i_nid[2]):  (923 + 1018 + 1018) * 4096 = 12 120 064 bytes;
  * a whole multiple of 128 KiB, which is the chunk FreeLoader reads at a time
    (linuxboot.c: LINUX_READ_CHUNK_SIZE 0x20000) -- so the final chunk is never a short read
    past EOF, and a failure here cannot be blamed on that edge.
"""

import argparse
import os
import struct
import subprocess
import sys
import tempfile

MIB = 1024 * 1024
DEFAULT_KERNEL = 13 * MIB        # the checksummed image itself; the file is 1024 bytes longer
F2FS_INDIRECT_THRESHOLD = (923 + 1018 + 1018) * 4096   # first byte that needs i_nid[2]
HDRS = 0x53726448                # 'HdrS'
SETUP_SECTORS = 2                # see the note in the docstring: 1 trips fat.c:1278
SETUP_LOAD_ADDRESS = 0x90200     # where the setup is copied and entered (9020:0000)
KERNEL_LOAD_ADDRESS = 0x100000   # LOAD_HIGH
CHUNK = 0x20000                  # LinuxBoot.c read size


def kernel_pattern(nbytes):
    """Deterministic, position-dependent image content.

    Position-dependent matters: a pattern that repeats every block would still checksum equal
    if the reader returned block 5 twenty times, which is exactly the bug this journey is for.
    """
    out = bytearray(nbytes)
    for i in range(nbytes // 4):
        struct.pack_into("<I", out, i * 4, (i * 2654435761) & 0xFFFFFFFF)
    return bytes(out)


def checksum(data, base=KERNEL_LOAD_ADDRESS):
    """The same 32-bit fold the setup stub computes.

    Each dword is XORed with its own *address* before being added.  A plain additive sum would
    be blind to two blocks trading places -- the sum of a permutation is the same number --
    and "the image is in the wrong order but sums equal" is precisely the bug this journey must
    catch (a reader walking indirect nodes into the wrong block order).
    """
    total = 0
    for i in range(0, len(data) & ~3, 4):
        total = (total + (struct.unpack_from("<I", data, i)[0] ^ (base + i))) & 0xFFFFFFFF
    return total


def build_setup(nasm, setup_src, kernel_size, expected_sum):
    if not os.path.isfile(setup_src):
        sys.exit("linux-probe: missing setup source %s" % setup_src)
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "setup.bin")
        cmd = [nasm, "-f", "bin",
               "-DPROBE_KERNEL_SIZE=%d" % kernel_size,
               "-DPROBE_EXPECTED_SUM=%d" % expected_sum,
               "-o", out, setup_src]
        rc = subprocess.run(cmd, capture_output=True, text=True)
        if rc.returncode != 0:
            sys.exit("linux-probe: nasm failed:\n%s%s" % (rc.stdout, rc.stderr))
        data = open(out, "rb").read()
    if len(data) > 512:
        sys.exit("linux-probe: setup code is %d bytes, must fit in one sector" % len(data))
    return data.ljust(512, b"\x00")


def build_payload(nasm, setup_src, kernel_bytes):
    if kernel_bytes <= 0:
        sys.exit("linux-probe: kernel size must be positive")
    kernel = kernel_pattern(kernel_bytes)
    if len(kernel) % CHUNK:
        sys.exit("linux-probe: kernel image must be a multiple of %d bytes, got %d"
                 % (CHUNK, len(kernel)))
    expected = checksum(kernel)

    boot = bytearray(512)
    boot[0x1F1] = SETUP_SECTORS                       # SetupSectors
    struct.pack_into("<H", boot, 0x1FE, 0xAA55)       # BootFlag, checked by linuxboot.c
    setup_sector = build_setup(nasm, setup_src, len(kernel), expected)
    setup = bytearray(setup_sector.ljust(512 * SETUP_SECTORS, b"\x00"))
    # The Linux setup header, which the loader parses (linuxboot.c + include/linux.h).
    struct.pack_into("<I", setup, 0x02, HDRS)         # SetupHeaderSignature
    struct.pack_into("<H", setup, 0x06, 0x0202)       # Version: new-style, >= 0x0201
    setup[0x11] = 0x01                                # LoadFlags: LOAD_HIGH
    struct.pack_into("<I", setup, 0x14, KERNEL_LOAD_ADDRESS)   # Code32Start
    struct.pack_into("<I", setup, 0x18, 0)            # RamdiskAddress
    struct.pack_into("<I", setup, 0x1C, 0)            # RamdiskSize
    if setup[0:2] != b"\xeb\x2e":
        sys.exit("linux-probe: setup must start with the short jump over the header")
    return bytes(boot) + bytes(setup) + kernel, expected


def self_test(nasm, setup_src):
    fails = 0

    def check(cond, what):
        nonlocal fails
        if not cond:
            fails += 1
            print("FAIL: %s" % what)

    payload, expected = build_payload(nasm, setup_src, DEFAULT_KERNEL)
    base = 512 + 512 * SETUP_SECTORS      # first byte of the kernel image in the file
    overhead = base
    check(len(payload) == DEFAULT_KERNEL + overhead,
          "file is %d bytes, expected %d" % (len(payload), DEFAULT_KERNEL + overhead))
    check(payload[510:512] == b"\x55\xaa", "boot sector ends with the 0xAA55 pattern")
    check(payload[0x1F1] == SETUP_SECTORS, "SetupSectors == %d" % SETUP_SECTORS)
    check(payload[512 + 2:512 + 6] == b"HdrS", "setup header signature at 0x202")
    check(struct.unpack_from("<H", payload, 512 + 6)[0] == 0x0202, "header version")
    check(payload[512 + 0x11] == 0x01, "LOAD_HIGH set")
    check(struct.unpack_from("<I", payload, 512 + 0x14)[0] == KERNEL_LOAD_ADDRESS,
          "Code32Start == 0x100000")
    check(DEFAULT_KERNEL > F2FS_INDIRECT_THRESHOLD,
          "kernel image size %d exceeds the f2fs indirect threshold %d"
          % (DEFAULT_KERNEL, F2FS_INDIRECT_THRESHOLD))
    check(DEFAULT_KERNEL % CHUNK == 0, "kernel image is a whole number of 128 KiB chunks")
    # The checksum the stub compares against must be the one the host computes, and the image
    # must not be accidentally order-insensitive: swap two 4 KiB blocks and the sum must move.
    check(checksum(payload[base:]) == expected, "host checksum matches the embedded one")
    a, b = base + 4096, base + 8192
    swapped = bytearray(payload)
    swapped[a:a + 4096], swapped[b:b + 4096] = payload[b:b + 4096], payload[a:a + 4096]
    check(checksum(swapped[base:]) != expected, "checksum detects two swapped 4 KiB blocks")
    print("self-test: %d check(s) failed" % fails)
    return 1 if fails else 0


def main(argv=None):
    here = os.path.dirname(os.path.abspath(__file__))
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--out")
    p.add_argument("--kernel-bytes", type=int, default=DEFAULT_KERNEL,
                   help="size of the checksummed kernel image (file is 1024 bytes larger)")
    p.add_argument("--setup", default=os.path.join(here, "linux-probe-setup.S"))
    p.add_argument("--nasm", default="nasm")
    p.add_argument("--self-test", action="store_true")
    args = p.parse_args(argv)

    if args.self_test:
        return self_test(args.nasm, args.setup)
    if not args.out:
        p.error("--out is required unless --self-test")

    payload, expected = build_payload(args.nasm, args.setup, args.kernel_bytes)
    with open(args.out, "wb") as f:
        f.write(payload)
    print("wrote %s: %d bytes (%d KiB), kernel image %d bytes, expected checksum 0x%08x"
          % (args.out, len(payload), len(payload) // 1024,
             len(payload) - (512 + 512 * SETUP_SECTORS), expected))
    return 0


if __name__ == "__main__":
    sys.exit(main())
