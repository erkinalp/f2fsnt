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
| boundary sizes, many files, long/unicode names, deep paths, case-differing names | **run** on a 53-file subset (247,377 bytes): every file verified byte-exact on both volumes.  The full 326-file set stops at a **driver defect** — see below |
| copy in, clean shutdown, reboot, copy off, verify both ends | **done** (`run.sh`; both ends pass `verify.py` twice, both `fsck.f2fs` state 105) |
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

### The round was run, and it stopped before the driver

Measured 2026-10-28 (evidence: the LiberNT section of `docs/vm-evidence.md`): **eight boots, no prompt**,
so the driver was never offered to LiberNT -- "not reached", not "failed".  The live medium bugchecks
after ~15 s with `0x0000001E` carrying `0x80000003`, which the debug-console path resolves to
`Assertion failed: Irp->Type == IO_TYPE_IRP` (`ntoskrnl/io/iomgr/irp.c:1609`), in LiberNT's own fastfat
completing an IRP from FreeLoader's 499 MB FAT32 RAM disk.  Three controls say it is not our disk: the
same bugcheck with the ISO alone; the same at 2 GB; and on the path where the kernel does run, it reaches
a desktop with the F2FS disk attached throughout, leaving the partition byte-identical.

Two routes to a prompt, both untried here:

1. **Compile the ASSERT out** -- a release build (`-DDBG=0`) drops it, and the RAM-disk bugcheck with it.
   Cheapest, but it needs a second full build tree (~10k ninja steps) and this host was at 92 % disk when
   the idea came up, so it waits for space.
2. **IA32 UEFI**, which is what LiberNT's own boot menu asks for ("BIOS boot is not maintained and may
   crash.  Use UEFI with CSM disabled").  The ISO ships only `/efi/boot/bootia32.efi`, and this host has
   only **X64** OVMF -- `qemu-efi-i386` is not in the repository -- so the recommended path is blocked on
   firmware that is not installed rather than on anything in this tree.

Once an image reaches a prompt, the round is the same three volumes, the same probe and the same verifier.
The extra steps are: copy `f2fs.sys` in, `sc create f2fs type= filesystem start= boot`, and see whether
LiberNT's mount path behaves like ReactOS's.  The driver's 17 `ntoskrnl` imports were already checked
against **LiberNT's own `ntoskrnl.spec`** (`SeAccessCheck@40`, the `Se*SubjectContext` pair,
`IoGetFileObjectGenericMapping`), so the link side is de-risked; loading it is what has never happened.

## What exists, and what is owed

* `make-dataset.py` -- **done**, with `--self-test` (determinism plus manifest agreement) and
  `--max-size` for a subset round.
* `verify.py` -- **done**, both sources.  Two defects of its own were found by this dataset and
  fixed: the `--image` audit split each `ls -R` line on the last space (so a name containing a space
  vanished from the audit) and counted directories as files (so every subdirectory came back
  `EXTRA`).
* `build-media.sh` -- **done**: ISO9660/Joliet source CD (with `index.txt`, the name authority,
  because ISO9660 cannot carry this dataset's names), plus two 256 MiB MBR disks formatted by
  `mkfs.f2fs`.
* `guest/torture.c` -- **done**: `in` / `out` / `probe`, 64 KiB and 4 KiB request paths, a
  per-file `FILE ok`/`FILE FAIL` line with its Win32 error, a machine-readable `SUMMARY`, and a
  per-run completion token the host can find in the raw system image.
* `run.sh` -- **done**: builds the driver from HEAD, builds the media, injects the driver and the
  probe into a fresh copy of the installed ReactOS disk, boots twice (copy in, clean shutdown,
  reboot, copy out), writes a per-run `README.md` and `hashes.txt`, and ends with `verify.py` twice
  and `fsck.f2fs -f` on each volume.
* the round's own evidence section, ready to paste into `docs/vm-evidence.md`:
  `vm-evidence-section.md`.

## What the round found (2026-10-28)

* **The write path cannot survive its current node segment filling.**  After ~255 write-through
  commits on an empty 255 MB volume the checkpoint publishes `cur_node_blkoff[0] == 512`
  (`blocks_per_seg`), every later request answers `STATUS_FILE_CORRUPT_ERROR`, and the volume is
  unopenable: `f2fsnt` says `ERROR_INVALID_CURSEG`, `fsck.f2fs` says `Checkpoint is polluted`.
  The full 326-file dataset is therefore out of reach until that is fixed; the completed round is a
  53-file subset and says so.
* **`SetEndOfFile` is refused on every file** (`STATUS_INVALID_PARAMETER`, win32=87) and the size
  query on the same handle answers the create-time snapshot (0).  The copies are still byte-exact
  because the write path sets `i_size`; the harness records the refusal as a warning, not a pass.
* **A 64 KiB read against a 65,535-byte file on the guest's CDFS source** fails with
  `ERROR_NOACCESS`; reads are now bounded by the source's own size.

## How to run it

```sh
# the whole round on the installed ReactOS image:
scripts/torture/run.sh --many 30 --max-size 65537

# the full dataset, once the write path can take it:
scripts/torture/run.sh
```

Artefacts land in `/var/tmp/torture-work/run-<UTC>/` (a generated `README.md` is the report, plus
`hashes.txt`); `TORTURE_WORK`, `TORTURE_REACTOS` and `TORTURE_MTOOLS` override the defaults.  The
runner never edits the installed image between the two boots: the startup script it installs once
picks the phase from a flag file the guest writes on its own system volume.  (An `if exist` probe of
the F2FS volume at boot, and an mcopy into the FAT image between boots, both preceded guest-side
kernel failures in testing; the flag-file design removes both.)
