#!/usr/bin/env python3
"""Compare an installed LiberNT/F2FS volume against the medium's `Windows/` tree.

usage: verify-installed-tree.py <installed.img> <medium.iso> [--keep]

Both sides are read with the same tools the rest of the project uses: the volume is extracted with
`f2fsnt extract`, the medium with `xorriso`.  The comparison is case-insensitive (F2FS preserves case,
the source tree and the setup disagree on some), and it reports:

  identical     path present on both sides, same size, same sha256
  missing       in the source, absent from the volume      (some are intentional: see IGNORE)
  differing     present on both sides but the bytes differ (registry hives are built by setup, not copied)
  extra         on the volume, not in the source           (profiles, logs, pagefile -- expected)

The `RUNS` output is the interesting one: a corruption caused by a partial write shows up as a handful of
16-byte runs inside an otherwise identical file.
"""
import hashlib
import os
import subprocess
import sys

F2FSNT = '/home/erkinalp/f2fsnt/target/debug/f2fsnt'
WORK = '/var/tmp/verify-tree'

# Files the setup does not copy, or is expected to rewrite.
IGNORE = {
    'iexplore.exe', 'unattend.inf', 'welcome.ini', 'system32/applaunch.exe', 'system32/config/bcd-template',
}
REWRITTEN = {
    'system32/config/default', 'system32/config/sam', 'system32/config/security', 'system32/config/software',
    'system32/config/system', 'system32/hal.dll', 'system32/drivers/f2fs.sys',
    'winsxs/x86_microsoft.windows.common-controls_6595b64144ccf1df_6.0.2600.2982_none_deadbeef/comctl32.dll',
}


def files(root):
    out = {}
    for dp, dn, fn in os.walk(root):
        for f in fn:
            p = os.path.join(dp, f)
            out[os.path.relpath(p, root).replace('\\', '/').lower()] = p
    return out


def sha(path):
    h = hashlib.sha256()
    with open(path, 'rb') as fh:
        for b in iter(lambda: fh.read(1 << 20), b''):
            h.update(b)
    return h.hexdigest()


def runs(a, b):
    n = min(len(a), len(b))
    diff = [i for i in range(n) if a[i] != b[i]]
    if not diff:
        return []
    out = []
    start = prev = diff[0]
    for i in diff[1:]:
        if i == prev + 1:
            prev = i
        else:
            out.append((start, prev))
            start = prev = i
    out.append((start, prev))
    return out


def main():
    img, iso = sys.argv[1], sys.argv[2]
    os.makedirs(WORK, exist_ok=True)
    vol = os.path.join(WORK, 'volume')
    med = os.path.join(WORK, 'medium')
    if not os.path.isdir(vol):
        subprocess.run([F2FSNT, 'extract', img, '/', vol], check=True, stdout=subprocess.DEVNULL)
    if not os.path.isdir(med):
        subprocess.run(['xorriso', '-osirrox', 'on', '-indev', iso, '-extract', '/Windows', med],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    src = files(os.path.join(med, 'Windows'))
    dst = files(os.path.join(vol, 'Windows'))
    identical, missing, differing, ignored = 0, [], [], 0
    for rel, p in src.items():
        if rel in IGNORE:
            ignored += 1
            continue
        q = dst.get(rel)
        if q is None:
            missing.append(rel)
            continue
        if os.path.getsize(p) != os.path.getsize(q) or sha(p) != sha(q):
            differing.append(rel)
            continue
        identical += 1
    extra = sorted(set(dst) - set(src))
    print(f'identical {identical}  missing {len(missing)}  differing {len(differing)}  '
          f'ignored {ignored}  extra {len(extra)}')
    for rel in missing:
        print(f'  missing   {rel}')
    for rel in differing:
        tag = 'rewritten' if rel in REWRITTEN else 'CORRUPT?'
        print(f'  differing {rel}  ({tag})')
        if tag == 'CORRUPT?':
            da = open(src[rel], 'rb').read()
            db = open(dst[rel], 'rb').read()
            r = runs(da, db)
            print(f'            sizes {len(da)}/{len(db)}, {len(r)} run(s): {r[:8]}')


if __name__ == '__main__':
    main()
