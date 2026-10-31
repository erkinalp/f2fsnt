# Phase E3: bootloader staging

Phase E ended with two measured halves and one gap between them:

* the GUI installer **writes a complete ReactOS system onto an F2FS volume** and flushes it cleanly
  (`docs/vm-evidence.md`, "the install COMPLETES");
* that volume **boots to a user session** when the loader is started from the medium (83,417 serial lines,
  `Session 0 is ready`, `csrss.exe` from `/ReactOS/system32`).

The gap is that the disk does not carry its own boot chain yet.  That is expected and planned for: f2fs's
loader code is far more complex than FAT's, so the boot chain lives on a **small FAT partition** and the system
root lives on the F2FS volume.  E3 is the staging: get the chain onto the disk, from our own build outputs,
reproducibly.

## Scope

In scope: the MBR and VBR installation, the boot files on the FAT partition, the `freeldr.ini` that points at
the F2FS system root, and the path that produces that layout (a host tool first, the setup afterwards).

Out of scope: an F2FS VBR.  FreeLoader can *read* f2fs (`boot/freeldr/freeldr/lib/fs/f2fs.c`, measured in
`docs/vm-evidence.md` "the loader reads a ReactOS root from F2FS"), but the first-stage sector that loads
`freeldr.sys` stays FAT.  That is the design, not a limitation to remove in E3.

## The evidence E3 starts from

All of this is measured; none of it needs re-deriving.

| fact | where it came from |
| --- | --- |
| FAT16 VBRs use CHS derived from the **BPB geometry**, and the BPB must match the BIOS (63 sectors/track, 16 heads on this QEMU) | `mkfs.vfat` defaults (32/2) gave `Ldr not found`; `-g 16/63` made the same image boot |
| the working Phase-D fixture's layout is `reserved 4, FATs 2, FAT size 127, 512 root entries, 1 sector/cluster, hidden 2048` | `boot_fat.fat`'s BPB, compared field by field with ours |
| the boot sector must **merge into** the partition's BPB, never replace it | `InstallBootCodeToFile`/`InstallFatBootCode`, `base/setup/lib/fsutil.c:452-486`: the new sector takes `OemName..BootCodeAndData` from the **original** sector |
| `dosmbr.bin` is a whole sector and must be written **before** `fdisk`, which preserves bytes 0..439 and fills the table | a `dosmbr.bin` written after `fdisk` produced an empty partition table |
| our `freeldr.sys` **does** start from the FAT VBR | it ran and showed "Unable to load second stage loader. Press any key" |
| the second stage is `rosload.exe`, looked up as `<boot path>\rosload.exe` then `<boot path>\loader\rosload.exe` | `boot/freeldr/freeldr/freeldr.c:LoadRosload` |
| the setup copies `\loader\freeldr.sys` and `\loader\rosload.exe` to the **system root** | `base/setup/lib/bootsup.c:848,860` |
| the setup locks and **dismounts** the volume before installing boot code | `base/setup/lib/bootsup.c:InstallBootCodeToDisk` (needs `FSCTL_LOCK_VOLUME` and `FSCTL_DISMOUNT_VOLUME`, which this driver now answers with success -- commit `657b4c5`) |
| the live medium was missing `AppPatch\drvmain.sdb`, which the loader reads | `f2fs.c` trace: `lookup of '\ReactOS\AppPatch\drvmain.sdb' failed`; the file is now on the medium and a fresh install carries it (ino 41) |
| `rosload.exe` differs between builds: ours 326,923 B, the Phase-D fixture 384,435 B | file sizes; only ours is built from the current tree |

## Design

### Layout

Decided for E3: **one disk**, a 16 MiB FAT boot partition first and the F2FS system root second.

```
one disk (1.5 GiB)
+------------------------------------------------+
| MBR: dosmbr.bin                                |
| p1  FAT16, 16 MiB, active, at sector 2048      |
|       \freeldr.sys   \rosload.exe              |
|       \freeldr.ini   VBR: fat.bin + p1's BPB    |
| p2  F2FS, type 0x83                            |
|       \ReactOS  (the tree the installer wrote) |
+------------------------------------------------+
```

`freeldr.ini` on the FAT partition (the system root is the same disk's second partition):

```ini
[FREELOADER]
DefaultOS=ReactOS
TimeOut=3
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200

[Operating Systems]
ReactOS="ReactOS (F2FS system root)"

[ReactOS]
BootType=Windows2003
SystemPath=multi(0)disk(0)rdisk(0)partition(2)\ReactOS
Kernel=ntoskrnl.exe
Options=DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS
```

The FAT16 chain is documented to break above ~504 MiB of disk (`docs/vm-evidence.md`, Phase-D trap 2), and
every earlier single-disk attempt here failed -- but those attempts also had the wrong BPB geometry, so the
trap was never isolated.  **E3.4 therefore runs first in substance:** with the geometry taken from what the BIOS
reports for a 1.5 GiB disk, does the FAT partition boot?  If it does, the one-disk shape above is the product;
if it does not, the fallback is the Phase-D two-disk shape (small FAT boot disk, F2FS system disk), which is
measured working.

Artefacts: `freeldr.sys` and `rosload.exe` come from **our** build
(`libernt-build/boot/freeldr/freeldr/{freeldr.sys,rosload.exe}`); the Phase-D pair (339,968 / 384,435 bytes) is
kept as a documented fallback, not as the shipped configuration.

### Carriers, in the order E3 builds them

1. **`f2fsnt stage-boot` (host tool).** Deterministic, host-testable, no guest in the loop.  It does what
   `bootsup.c` does, byte for byte, without a running Windows: write the MBR code, make the FAT16 partition
   (geometry, hidden sectors), copy `freeldr.sys`, `rosload.exe` and `freeldr.ini`, merge the VBR code into the
   partition's BPB, then **read back** and verify each of those.
2. **Setup-side staging.** Teach the install plan to put the boot chain on the FAT partition (the setup's own
   `InstallBootManagerAndBootEntries` already does FAT: `bootsup.c:1962-1988`), so a GUI install produces a
   self-booting two-partition disk in one pass.  This is where the unattended keys and the system-partition
   choice come in.

Doing (1) first is deliberate: it turns every rule above into an assertion, and then (2) can be judged against
the same checks instead of against a screenshot.

### Invariants (all enforced by `stage-boot`, all unit-tested)

1. `dosmbr.bin` is written before the partition table, never after.
2. A VBR is merged as `[0,3)` and `[0x3E,512)` from the source over the existing sector; the BPB (`OemName`
   through `BootCodeAndData`) is the partition's own.
3. The FAT16 BPB carries `hidden = partition start sector` and the geometry the BIOS reports for that disk.
4. `freeldr.sys` and `rosload.exe` are the root entries the loader looks for, and `freeldr.ini` is the root
   entry it reads.
5. The `SystemPath` in `freeldr.ini` names the F2FS volume's partition number, and `Options=` carries the
   kernel's slash-free form while `[FREELOADER] Debug=` carries the loader's slashed form.
6. After writing, the tool reads the disk back: the partition table, the BPB, the directory entries, the VBR's
   first bytes and the MBR code -- and fails loudly on any mismatch.

## E3.4 measured first: the one-disk question

The decision above says one disk.  Before writing any tool, the question "does a FAT boot partition on a
1.5 GiB disk start the loader at all?" was put to the machine, because if the answer is no the tool would be
built for the wrong shape.

| fixture | result |
| --- | --- |
| 34 MiB disk, one 16 MiB FAT16 partition, our loader + ini | **the loader runs** (its own message appears on screen) |
| 1.5 GiB disk, one 16 MiB FAT16 partition at 2048, the same partition image | VBR runs, **`Ldr not found`** |
| 1.5 GiB disk, only a 32 MiB FAT16 partition | VBR runs, **`Ldr not found`** |
| 1.5 GiB disk, 64 MiB **FAT32** partition, `fat32.bin` merged at 0x5A (first sector only) | the VBR does not reach the loader at all (nothing after "Booting from Hard Disk...") -- `fat32.bin` is 1024 bytes: boot sector **and** backup, plus FSInfo |
| 1.5 GiB disk, 16 MiB FAT16 with the BPB geometry **255 heads / 63 sectors** | **it boots**: kernel banner, `ARC Paths: ... partition(2) \ReactOS\`, `f2fs.sys registered`, `Session 0 is ready to go` |

Surface geometry from the BIOS (`int 13h AH=48h`) is `16 heads / 63 sectors` on both disks, so the geometry
field looked right -- and the small disk's partition image, moved unchanged to the big disk, still failed.  The
variable was **disk size**, and the missing piece turned out to be the **translation**: above roughly 504 MiB
the BIOS translates CHS calls with 255 heads, so a BPB that says 16 heads makes the VBR's own CHS reads land on
the wrong sectors.  Setting the BPB geometry to `255 heads / 63 sectors per track` -- the geometry the BIOS
actually uses for those calls -- makes the *same* fixture boot:

```
(ntoskrnl/kd64/kdinit.c:95) ReactOS 0.4.16-x86 (Build 20260829-0.4.16-release-0-g822e864)
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(0)partition(2) \ReactOS\
f2fs.sys: registered as a filesystem; majors=17 handlers=16
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: 0xBF7F0000 0xAF079000, 2899 0xB1FD6E00
```

**So no two-disk stage is needed.**  The one-disk shape is what E3 builds, and the rule is:

> the FAT BPB's geometry must be the geometry the BIOS uses for its CHS calls -- `16/63` on a small disk,
> `255/63` above the translation threshold (~504 MiB).

The whole fixture is one command now: `scripts/one-disk-boot-fixture.sh <disk.img> <f2fs-partition.img>` writes the
MBR, the 16 MiB FAT16 partition with our `freeldr.sys` and `rosload.exe`, the merged VBR and the F2FS partition
(8 seconds, deterministic), and `scripts/fatput.py` is the mtools-free FAT16/FAT32 writer it uses.

This also answers E3.1: with the geometry right, **our own** `freeldr.sys` (269,312 B) and `rosload.exe`
(326,923 B) carry the boot -- the Phase-D pair is not needed.

## UEFI: what the tree has, and what our build ships

The DoorsOS tree **does** carry a UEFI FreeLoader: `boot/freeldr/freeldr/uefi.cmake` plus
`boot/freeldr/freeldr/arch/uefi/` with `i386`, `amd64`, `arm64` and `riscv64` back-ends (the loader's UEFI work,
copyright 2023 Justin Miller).  Our build ships **none of it**: the build is configured `ARCH=i386 SARCH=pc`, and
the UEFI loader is selected through a `BOOTLOADER_UEFI` target property
(`sdk/cmake/CMakeMacros.cmake:1079`), which no target in this configuration sets.  So a UEFI install is not a
matter of copying a file -- it needs the EFI loader built and its loader-block path validated against the
0.4.16-based kernel we boot.

The layout in this plan is already ESP-shaped: a FAT partition first, the system root behind it.  When UEFI
staging becomes its own increment, it reuses that partition and replaces the VBR with
`\EFI\BOOT\BOOTIA32.EFI`; nothing about the F2FS side changes.

## Work breakdown

| step | what it delivers | acceptance |
| --- | --- | --- |
| **E3.1** second stage isolated | **done**: our `freeldr.sys` + our `rosload.exe` boot the installed F2FS root | `Session 0 is ready` on the one-disk fixture |
| **E3.2** `f2fsnt stage-boot` | the host tool and its unit tests (merge ranges, ordering, geometry, readback) | `cargo test -p f2fs-cli` covers the rules; the tool stages the fixture disk reproducibly |
| **E3.3** disk boots by itself | `qemu -hda boot.img -hdb f2fs.img -boot c`, no CD attached | `Session 0 is ready` from the F2FS volume, in a log with the ARC path `rdisk(1)partition(1)` |
| **E3.4** one disk or two? | **done**: one disk, with the BPB geometry set to the BIOS's translated geometry | single-disk boot to a session; the two-disk shape is not needed |
| **E3.5** setup produces it | the install path stages the chain itself (system partition = FAT) | a fresh unattended install leaves a disk that boots with no host staging step |
| **E3.6** docs and limits | `docs/phase-e3-bootloader-staging.md` (this file) with the measured results; `docs/vm-runbook.md` trap list updated | the phase closes on the gate plus the serial evidence |

E3.1 and E3.2 are independent and can run in parallel; E3.3 needs both; E3.5 needs E3.3's configuration.

## Risks

* **Second stage mismatch.** The Phase-D `ROSLOAD.EXE` is from a different build than our `freeldr.sys`; using
  ours (`/home/erkinalp/libernt-build/boot/freeldr/freeldr/rosload.exe`) is the only configuration that can be
  reproducible, and E3.1 is exactly the measurement that says whether it works.
* **CHS vs LBA.** The VBR's own CHS math is the fragile part; every fixture in E3 must state the geometry it was
  built with, or a `Ldr not found` result means nothing.
* **Case.** f2fs is case sensitive; the loader asks for `System32\config\SYSTEM` while the cloned tree stores
  `system32` and `system`.  `f2fsnt rename` and `f2fsnt alias` exist for this; if E3.3 needs them, the install
  path has to produce the casing itself rather than rely on a host fix-up.

## What closes E3 -- and how it closed

Every line of the task list is measured.  The phase's answer, in one paragraph: the boot chain lives on a 16 MiB
FAT16 partition (f2fs's loader code is far more complex than FAT's, which is the design, not a gap), its BPB
carries the geometry the BIOS uses for CHS calls (`16/63` below ~504 MiB, `255/63` above), its boot sector is the
loader's code merged into the partition's own BPB, and the `freeldr.ini` beside it points
`SystemPath` at `partition(2)\ReactOS`.  `f2fsnt stage-boot` produces that disk from build outputs in eight
seconds and reads every part of it back; `scripts/one-disk-boot-fixture.sh` is a wrapper over it; and the
installer produces it on its own, so a single unattended GUI install ends with a disk that boots the F2FS root to
a user session with nothing attached.

Two limits stay on the record:

* **FAT32 staging is not done.**  `fat32.bin` is 1024 bytes -- boot sector *and* its backup -- plus an FSInfo
  sector, and this phase only ever merged the first sector, which is why the FAT32 fixture never reached the
  loader.  Nothing needs it: the 16 MiB FAT16 partition is what boots.
* **UEFI staging is a separate increment.**  The DoorsOS tree carries `arch/uefi` (i386, amd64, arm64, riscv64)
  but our build produces no `.efi` (`ARCH=i386 SARCH=pc`, no `BOOTLOADER_UEFI` target).  The partition layout here
  is already ESP-shaped, so that increment reuses it and replaces the VBR with `\EFI\BOOT\BOOTIA32.EFI`.

## What closes E3

A disk that was produced **from our own build outputs**, with **no CD attached**, boots into the ReactOS system
root that the GUI installer wrote to F2FS, and reaches a user session; the whole chain is reproducible by one
documented command, and the gate stays green.

## Task list

Kept here so the work cannot drift; each line is done only when its acceptance line is measured.

- [x] **E3.2.1** rules as pure functions in `f2fs-cli`: `geometry_for(disk_bytes)`, `merge_vbr(partition_sector,
      vbr)`, `write_mbr_code`, FAT16 root-entry placement for an 8.3 name.  *Acceptance:* the functions exist and
      are reachable from a test without touching a disk.
- [x] **E3.2.2** unit tests: geometry picks `16/63` below the translation threshold and `255/63` above it; the VBR
      merge keeps the partition's BPB byte for byte and takes `[0,3)` + `[0x3E,512)` from the source; the MBR
      write touches only the first 440 bytes; an 8.3 name is upper-cased and split correctly.  *Acceptance:*
      `cargo test -p f2fs-cli` covers all four, and each test fails if its rule is inverted.
- [x] **E3.2.3** `f2fsnt stage-boot <disk.img> --f2fs=<part.img> --freeldr=<f> --rosload=<r> --ini=<i>`: writes the
      MBR code, the 16 MiB FAT16 partition, the three boot files, the merged VBR and the F2FS partition.
      *Acceptance:* one command turns a bare disk image plus a system partition into the fixture that boots.
- [x] **E3.2.4** read-back verification in the same command: partition table, BPB geometry and hidden sectors, the
      three directory entries, the VBR's first bytes, the MBR code.  *Acceptance:* a tampered field makes it exit
      non-zero and name the field.
- [x] **E3.2.5** CLI integration test: stage a scratch disk, verify clean, flip one byte, verify fails and names the
      field.  *Acceptance:* part of the normal test run, not a manual step.
- [x] **E3.2.6** `scripts/one-disk-boot-fixture.sh` becomes a thin wrapper over `f2fsnt stage-boot`; the duplicate
      logic is deleted.  *Acceptance:* the script and the tool produce byte-identical disks for the same inputs.
- [x] **E3.3** boot the staged disk twice, each in a fresh VM, no CD attached.  *Acceptance:* both serial logs reach
      `Session 0 is ready to go` and name `partition(2) \ReactOS\` as the system root.
- [x] **E3.5** the setup stages the chain itself: an unattended install leaves a disk that boots with no host step.
      *Acceptance:* one VM run installs, then that disk boots to a session with no fixture script in between.
- [x] **E3.6** close the phase: this document updated with the measured results, `docs/vm-runbook.md` traps updated,
      the FAT32 caveat (dual-sector VBR + FSInfo) and the UEFI increment recorded, gate green, commit local only.

### What E3.5 measured: the setup stages the chain itself

The install plan already treats the FAT partition as the **system** partition; what was missing was the kernel's
option syntax.  `bootsup.c` wrote `OsLoadOptions = L"/FASTDETECT"`, and `Options=` is parsed by the *kernel*,
whose tokens are bare -- the slash form is the loader's `[FREELOADER] Debug=` syntax.  With `FASTDETECT` (and,
on a debug build, the serial channel) the disk the setup staged boots by itself:

```
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(0)partition(2) \ReactOS\
f2fs.sys: registered as a filesystem; majors=17 handlers=16
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: 0xBF7F0000 0xAEFBE000, 28e9 0xB1FACE00
```

133,173 serial lines, no CD attached, no host staging step: one unattended GUI install, then that disk boots to a
user session from the F2FS root.

The wizard's own trace of the choice, from the same install:

```
E3_SYSPART_TRACE: install partition 2 on disk 0, system partition 1 on disk 0
```

and the boot partition it wrote: `freeldr.sys` (269,312 -- our build's loader), `rosload.exe`, `freeldr.ini` with
`SystemPath=multi(0)disk(0)rdisk(0)partition(2)\ReactOS`, `BOOTSECT.OLD` and `mbr.old` as the backups the setup
takes before replacing those sectors.

### What E3.2 and E3.3 measured

`f2fsnt stage-boot <disk.img> --f2fs=<partition.img> --loader-dir=<build/boot/freeldr>` writes the whole chain and
reads it back (`... holds`).  Thirteen host tests cover the rules: the geometry thresholds (16/63 up to 504 MiB,
255/63 above), the BPB-preserving VBR merge, the 440-byte MBR write, space-padded 8.3 names, the FAT chain the
files get, the partition entries and their CHS encoding, the ini's two debug forms, and an end-to-end staging
that a tampered hidden-sector field makes the checker name:

```
staged staged.img: MBR + FAT16 16 MiB at sector 2048 (geometry 255 heads/63 spt) + F2FS 1503 MiB at sector 34816
staged.img: holds
```

Two independent boots of that staged disk (no CD attached) both reach a session from the F2FS partition:

| run | serial lines | result |
| --- | --- | --- |
| E3.3 #1 | 97,643 | `ARC Paths: ... partition(2) \ReactOS\`, `Session 0 is ready to go` |
| E3.3 #2 | 101,081 | the same, independently |

`scripts/one-disk-boot-fixture.sh` is now a thin wrapper over the command; the Python FAT writer and the
hand-written ini that the first version used are deleted, because a second copy of the rules is how this phase
drifted the first time.

Standing constraints for every line above: measure on the guest or on the image, never claim from reasoning;
the gate must be green before each commit; commits stay local (nothing is pushed); docs carry the honest limits.
