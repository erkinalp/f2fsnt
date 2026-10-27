#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only
"""Read a running QEMU's VGA text console as text.

A *release* FreeLoader has no serial output at all: `debug.h` is one `#if DBG` block, so `TRACE`, `ERR` and
`DbgPrint` vanish together and the screen is the only channel left.  A harness that greps the serial log
therefore cannot see the driver's mount line or its refusal.  This reads the text buffer, so the result is
exact -- the same characters the BIOS put there, with no recognition step in between.

FreeLoader runs the console in VGA text mode (720x400 screenshots are 80x25 cells at a 9x16 font), so the
buffer is at 0xB8000, two bytes per cell: character, then attribute.

Usage:
    screentext.py SOCKET OUT.txt [timeout]     read the console of a running guest
    screentext.py --self-test                  start a headless QEMU and prove the mechanism, no guest needed
"""

import os
import re
import socket
import subprocess
import sys
import tempfile
import time

VGA_TEXT = 0xB8000
COLS, ROWS = 80, 25
CELLS = COLS * ROWS * 2


def hmp(sock, command, quiet=0.3):
    """Send one HMP command and drain the reply.

    A single recv is not enough -- `xp /4000b` answers with roughly 24 KB -- and the leftover bytes would be
    silently dropped, which is what made an earlier version look like "the console is blank".  `xp` is used
    rather than `pmemsave` because HMP parses a command's numeric arguments as expressions:
    `pmemsave 0xb8000 4000 /home/...` is read as 4000 divided by the path, and refused with
    `invalid char 'h' in expression`.
    """
    sock.sendall((command + "\n").encode())
    chunks = []
    while True:
        try:
            chunk = sock.recv(65536)
        except socket.timeout:
            break
        if not chunk:
            break
        chunks.append(chunk)
        sock.settimeout(quiet)
    return b"".join(chunks).decode("utf-8", "replace")


ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
BYTE = re.compile(r"0x[0-9a-fA-F]{1,2}")


def bytes_from(reply):
    """The data bytes out of an `xp` reply.

    The monitor echoes the command as it is typed, complete with readline control sequences
    (`0x\x1b[K\x1b[D...xp`), so a naive "token starts with 0x" filter picks up half an escape sequence and
    `int(..., 16)` raises.  Strip the escapes and accept only a whole 0xNN.
    """
    clean = ANSI.sub("", reply)
    return [int(w, 16) for w in clean.split() if BYTE.fullmatch(w)]


def decode(raw):
    """The text buffer as lines, each stripped of trailing blanks."""
    lines = []
    for row in range(ROWS):
        chars = []
        for col in range(COLS):
            ch = raw[(row * COLS + col) * 2]
            chars.append(chr(ch) if 0x20 <= ch < 0x7F else " ")
        lines.append("".join(chars).rstrip())
    while lines and not lines[-1]:
        lines.pop()
    return "\n".join(lines) + ("\n" if lines else "")


def read_console(sock_path, timeout=10.0):
    try:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(2.0)
        s.connect(sock_path)
    except Exception as e:                                    # noqa: BLE001 - reported to the caller
        raise RuntimeError("cannot connect to %s: %s" % (sock_path, e))
    try:
        try:
            s.recv(65536)                                     # the monitor banner
        except socket.timeout:
            pass
        deadline = time.time() + timeout
        while True:
            reply = hmp(s, "xp /%db 0x%x" % (CELLS, VGA_TEXT))
            words = bytes_from(reply)
            if len(words) >= CELLS:
                return decode(bytes(words[:CELLS]))
            if time.time() >= deadline:
                raise RuntimeError("only %d of %d bytes came back: %s"
                                   % (len(words), CELLS, " ".join(reply.split())[:160]))
            time.sleep(0.1)
    finally:
        try:
            s.close()
        except Exception:
            pass


def write_console(sock_path, out, timeout=10.0):
    text = read_console(sock_path, timeout)
    with open(out, "w", encoding="utf-8") as fh:
        fh.write(text)
    nonblank = len([line for line in text.splitlines() if line.strip()])
    if nonblank == 0:
        raise RuntimeError("the console is blank -- wrong video mode, or the buffer moved")
    return nonblank


def self_test():
    """Prove the read path against a QEMU that boots nothing.

    Nothing is written into the buffer: `xp` can read 0xB8000 (that is what this uses) but the address is the
    VGA device's memory rather than RAM, so the monitor's `writeb` does not reach it -- an earlier version of
    this test tried exactly that and read back an empty screen.  What matters is that a real console decodes,
    so the firmware's own output is the fixture.
    """
    qemu = os.environ.get("QEMU", "qemu-system-i386")
    work = tempfile.mkdtemp(prefix="screentext-")
    sock_path = os.path.join(work, "monitor.sock")
    proc = subprocess.Popen(
        [qemu, "-display", "none", "-m", "16", "-monitor", "unix:%s,server,nowait" % sock_path],
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        deadline = time.time() + 15
        while time.time() < deadline and not os.path.exists(sock_path):
            if proc.poll() is not None:
                sys.exit("self-test: qemu exited: %s" % proc.stderr.read().decode()[:200])
            time.sleep(0.05)
        if not os.path.exists(sock_path):
            sys.exit("self-test: the monitor socket never appeared")
        time.sleep(2.5)                                        # let the firmware draw something
        text = read_console(sock_path)
        rows = [line for line in text.splitlines() if line.strip()]
        if not rows:
            sys.exit("self-test: the console decoded as blank")
        print("screentext self-test: %d non-blank row(s); first row %r" % (len(rows), rows[0]))
        return 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()


def main(argv):
    if len(argv) == 2 and argv[1] == "--self-test":
        return self_test()
    if len(argv) < 3:
        sys.exit("usage: screentext.py SOCKET OUT.txt [timeout]  |  screentext.py --self-test")
    timeout = float(argv[3]) if len(argv) > 3 else 10.0
    try:
        nonblank = write_console(argv[1], argv[2], timeout)
    except RuntimeError as e:
        sys.exit("screentext: %s" % e)
    print("screentext: %s (%d non-blank lines)" % (argv[2], nonblank))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
