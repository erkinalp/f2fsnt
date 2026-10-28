# Torture harness

LiberNT's entry bar, in Coburn's words: *"Stress test it. Look at it strangely. Bend it in half. Then
stress test it again. If it breaks, it doesn't ship."* ... *"copy a lot of data to the volume, reboot,
checksum the data against known good checksums. If match, then copy the data from the F2FS volume to
external storage or another volume. Checksum that."*

This directory is the harness for that. **It is being built, not finished** -- what exists and what is
owed is listed at the bottom, and the difference matters.

## The shape

```
 host                              guest (ReactOS under QEMU)
 ----                              --------------------------
 make-dataset.py  ->  src tree     ISO  (read-only, the source of truth)
                      manifest     X:  \\
                                      \\  copy in
                                       D:  F2FS volume under test  (write through the driver)
                                      /        |  reboot, then
                                     /         v
                                   E:  F2FS "external" volume  (copy off through the driver)
 host: verify D: and E: independently
```

Three volumes rather than two because of what has to be *not* trusted:

* the **source** is read-only media, so the guest cannot have altered it;
* the **external** volume is a second F2FS volume written through the same driver, but read back on
  the host by `f2fsnt` -- our own reader, with the NT driver out of the path. A driver bug and a
  reader bug would have to coincide for a corrupted file to pass;
* the **manifest** never travels through the driver at all. It is written by `make-dataset.py` from the
  data before the data exists on any volume, and it is the authority the two verifications compare to.

## The data

`make-dataset.py` writes 326 files (about 9.7 MB) whose content is derived as
`sha256(name ‖ block_index)` repeated -- deterministic across Python versions and machines, unlike a
PRNG seeded by name. The sizes sit **on and beside** the boundaries this filesystem is most likely to
get wrong: 0, 1, 511, 3488/3489 (the inline area), 4095/4096/4097 (one block), 8191/8192/8193,
65535/65536/65537 (one 64 KiB request), 1 MiB, 4 MiB ± 1. `--big` adds a 12 MiB file, past the point
where an inode's own addresses run out and indirect nodes begin.

Names are awkward on purpose: the 255-byte limit, spaces (including a double space), Turkish and
Japanese, a leading dot, nested paths, and two names differing only by case. `many/` holds 300 small
files in one directory -- past one dentry block and through several name-hash buckets, which is where a
hash bug shows up as a lost or duplicated entry.

## Verifying

```
verify.py --manifest <tree>/manifest.sha256 --dir <tree>          # a tree, host side
verify.py --manifest <tree>/manifest.sha256 --image vol.img       # an F2FS partition, via f2fsnt
```

Both re-derive every digest from the manifest; exit status is 0 only when every file is present, the
right size and the right digest, and there are no extra files.

## A host caveat that is part of the method

On 2026-10-28, while testing this harness, a 4 MiB file written by Python on this host was found with
**one flipped bit** (0xF4 -> 0xD4 at offset 3,679,533) that had not been there on an earlier read, with
no writer in between. It did not reproduce: six immediate rewrite passes were clean, and a fresh dataset
verified clean twice.

So the rule for this harness, and for anyone reading its results: **a single mismatch is a re-read, not a
verdict.** Verify twice before calling a volume corrupt, and record the environment if it persists. The
host itself runs F2FS (`/` and `/home` are both f2fs), which makes this both more interesting and a
reason to keep the host's own filesystem out of the trust path -- which the ISO source and the manifest
already do.

## Adversarial cases to run, and their status

| case | status |
|---|---|
| boundary sizes, many files, long/unicode names, deep paths, case-differing names | dataset built; **guest run owed** |
| copy in, clean shutdown, reboot, copy off, verify both ends | **owed** |
| 12 MiB file (indirect nodes) | built behind `--big`; owed |
| delete and recreate every file, then verify | owed |
| truncate to a shorter size, then verify the prefix | owed |
| rename every file, then verify | owed (the rename path is served and guest-tested separately) |
| hard link every file, then verify both names | owed (link path served, guest-tested) |
| fill the volume until ENOSPC, then verify what was written | owed |
| **power loss mid-write** (kill QEMU), then check what recovery leaves | owed |

## Running the same round against LiberNT

LiberNT publishes **no bootable image** -- its GitHub releases are payload packages (an FFmpeg codec
set, Mesa/LLVMpipe), not an OS ISO -- so the round against it starts with building it.  Measured on
2026-10-28 on this host (GCC 13, i386, debug):

* `sdk/include/xdk/iotypes.h` does not compile: a **flexible array member inside a union**
  (`STORAGE_QUERY_DEPENDENT_VOLUME_LEV1_ENTRY Levv1Depends[]`).  GNU C rejects it; MSVC accepts it, which
  is why the tree built for them.  `[1]` is the fix.
* with that fixed, `-Werror` (debug builds only, `sdk/cmake/gcc.cmake`) meets a warning GCC 13 added --
  `-Wold-style-declaration` in `psdk/ks.h` -- so the build stops with warnings-as-errors.
* and **this host is flaky under load**: GCC 13 took an internal compiler error on
  `dll/cpl/sysdm/virtmem.c`, which compiled fine on an immediate single-object retry.  The build is
  therefore run as a retry loop rather than a single `ninja`; the same machine has produced a
  one-off bit flip in a written file and a transient rustc SIGSEGV, so a retry is the method, not a
  workaround for something suspicious.

Both source fixes are **local to the checkout** and are not an upstream proposal.  They are worth
reporting to LiberNT, because a GCC build of their own tree hits them.

Once `bootcd.iso` exists, the round is the same three volumes, the same probe and the same verifier.
The extra steps are: copy `f2fs.sys` in, `sc create f2fs type= filesystem start= boot`, and see whether
LiberNT's mount path behaves like ReactOS's.  The driver's 17 `ntoskrnl` imports were already checked
against **LiberNT's own `ntoskrnl.spec`** (`SeAccessCheck@40`, the `Se*SubjectContext` pair,
`IoGetFileObjectGenericMapping`), so the link side is de-risked; loading it is what has never happened.

## What exists, and what is owed

* `make-dataset.py` -- **done**, with `--self-test` (determinism plus manifest agreement).
* `verify.py` -- **done**, both sources, tested against a clean tree and a deliberately corrupted one.
* the ISO and volume builder, the guest probe (copy in / copy off), and the runner that sequences
  boot, shutdown, reboot and both verifications -- **owed**, and that is the next piece.
