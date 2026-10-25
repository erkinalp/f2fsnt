#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Ask a running QEMU for a screenshot through its monitor socket.

Why this exists: FreeLoader's own crash report -- the `*** Fatal System Error` /
`Exception ... GENERAL PROTECTION FAULT` screen, and its ASSERT failures -- is drawn on the VGA
console and *never* appears on the serial debug channel.  A harness that only keeps the serial
log therefore records "nothing happened" for the most interesting class of failure.  So on a red
run the harness grabs this too.

Usage: screendump.py SOCKET OUT.ppm [timeout-seconds]

QEMU writes the screenshot in Netpbm (P6) whatever the file is named.  Exits non-zero if the
socket does not answer or the file never appears.
"""

import os
import socket
import sys
import time


def main(argv):
    if len(argv) < 3:
        sys.exit("usage: screendump.py SOCKET OUT.ppm [timeout]")
    sock_path, out = argv[1], argv[2]
    timeout = float(argv[3]) if len(argv) > 3 else 10.0
    if not os.path.exists(out):
        pass
    else:
        os.unlink(out)

    deadline = time.time() + timeout
    try:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(2.0)
        s.connect(sock_path)
    except Exception as e:
        sys.exit("screendump: cannot connect to %s: %s" % (sock_path, e))

    try:
        try:
            s.recv(65536)                      # the monitor's banner
        except socket.timeout:
            pass
        s.sendall(("screendump %s\n" % out).encode())
        while time.time() < deadline:
            if os.path.exists(out) and os.path.getsize(out) > 0:
                # The file appears before the write finishes; wait for a stable size.
                size = os.path.getsize(out)
                time.sleep(0.15)
                if os.path.getsize(out) == size:
                    print("screendump: %s (%d bytes)" % (out, size))
                    return 0
            time.sleep(0.05)
        sys.exit("screendump: %s never appeared" % out)
    finally:
        try:
            s.close()
        except Exception:
            pass


if __name__ == "__main__":
    sys.exit(main(sys.argv))
