# Phase E: building the F2FS-capable ReactOS live medium

This is the recipe the current artefacts were produced with, in the order that works, with the reason each step
exists.  Everything here was measured on the 0.4.16 BootCD tree; the results live in `docs/vm-evidence.md`.

## 1. What goes into the medium

| file on the medium | purpose |
|---|---|
| `reactos/system32/drivers/f2fs.sys`, `i386/system32/drivers/f2fs.sys` | the driver, so a live session can load it and setup can copy it into an installed system |
| `reactos/system32/uf2fs.dll`, `i386/system32/uf2fs.dll` | the fmifs provider (`Format`/`Chkdsk` in the `PULIB_*` shapes) that gives the installer an F2FS formatter |
| `i386/txtsetup.sif` | two added lines tell setup where those files belong: `f2fs.sys = 1,,,,,,x,4,,,,1,4` (boot driver, `system32\drivers`) and `uf2fs.dll = 1,,,,,,,2,,,,1,2` (`system32`) |
| `i386/reactos.cab` | the setup cabinet; it must contain both files or setup cannot copy them into the target |

`f2fs.sys` is `target/i686-pc-windows-gnu/release/f2fs.sys`.  `uf2fs.dll` is built from `nt-shim/`:

```sh
cd nt-shim
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/path/to/writable-target \
    cargo build --target i686-pc-windows-gnu --release -j1
# -> /path/to/writable-target/i686-pc-windows-gnu/release/uf2fs.dll
```

The cabinet is rebuilt with `gcab` (7-Zip can read but not create cabinets):

```sh
7z x -y -o<extracted> <iso-tree>/i386/reactos.cab
cp f2fs.sys uf2fs.dll <extracted>/
cd <extracted> && gcab -c -z -n -C . /path/to/reactos.cab ./*
```

## 2. Mastering the ISO -- the part that silently breaks the boot

```sh
LC_ALL=C genisoimage -quiet -iso-level 4 -allow-lowercase -no-iso-translate \
    -b loader/isoboot.bin -no-emul-boot -boot-load-size 4 -V ReactOS \
    -o ros-f2fs-medium.iso <iso-tree>
```

* `LC_ALL=C` is mandatory: under `tr_TR.UTF-8` every `I`/`i` in an ISO9660 name becomes `_`
  (`FREELDR._N_` for `freeldr.ini`, `_386` for `i386`), and the image will not boot.
* `-iso-level 4 -allow-lowercase -no-iso-translate` reproduces the original medium's namespace exactly
  (`/freeldr.ini`, `/i386`, `/reactos/system32/config/system` with no version number and no trailing dot).
  Remastering with `xorriso -indev/-outdev` instead re-writes the names uppercase and versioned, and the kernel
  then fails with **"Could not load SYSTEM_ALT hive"**.

## 3. Which binary is the installer

On the BootCD, `reactos/system32/setup.exe` is a 30 KB launcher and the root `setup.exe` is the multi-language
"install / explore the CD" application.  The **wizard is `i386/reactos.exe`**, and it finds its installation
source with `GetSourcePaths()` (`base/setup/lib/setuplib.c:363`) -- the directory its own image lives in.  A
patched installer therefore has to be placed at `i386/reactos.exe`; replacing `reactos/system32/setup.exe`
makes the wizard complain that it cannot find `txtsetup.sif`.

## 4. Building the patched wizard (LiberNT tree)

`base/setup/libernt` is the wizard's source.  Built against the NT 5.2 ABI it needs six fixes, all present in the
tree with the reason in a comment:

1. local `SHRINK_VOLUME_INFORMATION` / `FSCTL_SHRINK_VOLUME` (`sdk/lib/fslib/volresize/volresize.c`) -- the
   headers hide them behind `_WIN32_WINNT >= VISTA`;
2. `#include <winnls.h>` plus a fallback `LOCALE_SKEYBOARDSTOINSTALL` (94) in `langpage.c` / `libernt.c`;
3. `#include <winsock2.h>` before `netiodef.h` in `sdk/lib/uuid/npi_moduleid.c` (`u_short`);
4. no `dwmapi` import (`REACTOS_SETUP_NO_DWM`, `frame.c`) -- the live image has no `dwmapi.dll`;
5. `TaskDialogIndirect` replaced by a MessageBox fallback (`REACTOS_SETUP_NO_TASKKDIALOG`, `frame.c`) -- comctl32
   ordinal 345 does not exist on the target;
6. `LoadIconWithScaleDown` replaced by a `LoadImage` helper (`iconcompat.c`) -- comctl32 ordinal 381 likewise.

`base/setup/libernt/selftest_stub.c` stands in for `selftest.c`, which probes Vista-only firmware APIs.

```sh
cd <libernt-build-tree>          # configured for i386, NT 5.2 ABI
ninja base/setup/libernt/libernt.exe
```

F2FS registration lives in `diskpage.c`: `PlanSystemVolumeFormat()` plans the system/install volume with
`LIBERNT_DEFAULT_SYSTEM_FS` (a build definition) or `LIBERNT_SYSTEM_FS` (an environment variable), and every place
that used to hardcode `L"FAT32"`/`L"NTFS"` for the system volume now goes through it.  The name reaches fmifs,
which loads the provider from `system32` -- `uf2fs.dll`.

## 5. How the two blockers closed (measured)

Both items that stood here were closed after this document was written, and each closing has a measurement
behind it -- a blocker removed without one is just an edited paragraph.

**The disk list.**  The page showed no rows while the disk APIs were fine:
`NtQuerySystemInformation(SystemDeviceInformation)` reported one disk, `\Device\Harddisk0\Partition0`
opened, and the geometry/SCSI/MBR reads succeeded -- so it was a regression in that revision's list view,
not in disk enumeration.  The same page also had an ordering defect that the unattended path hit: it drew
its list before the partitions existed, so `SelectRegion` matched no row, the page never advanced and the
install stopped at **zero creates**.  The split now calls `RedrawDiskList` after it creates the pair
(`E4_UNATTEND_LAYOUT`), and the measured E4 run went on to install 1,230 files.

**The driver load.**  `0x00000061` was not a missing file: it is `STATUS_PRIVILEGE_NOT_HELD` with its
severity bits dropped, because `NtLoadDriver` requires `SeLoadDriverPrivilege` and the setup had never
enabled it.  With `AdjustTokenPrivileges(SeLoadDriverPrivilege)` in place the answer became the one that
mattered:

```
\SystemRoot\system32\drivers\f2fs.sys     -> 0xc000010e   STATUS_IMAGE_ALREADY_LOADED
\??\C:\reactos\system32\drivers\f2fs.sys  -> 0xc000011f
```

`STATUS_IMAGE_ALREADY_LOADED` means the kernel had **already loaded `f2fs.sys` at boot** from the hive's
`Services\f2fs` entry (`Start=1`, `Type=2`, `Group = "Boot File System"`, `ImagePath =
system32\drivers\f2fs.sys` -- the shape `ntfs.sys` uses), so the live session does not need a run-time
load at all.  `Device present: no` is expected at that point: `\Device\F2fsVolume<N>` is created by
`IRP_MN_MOUNT_VOLUME`, which only runs when a volume is claimed.

**With both closed, Phase E measured end to end.**  A live medium carrying `f2fs.sys` and `uf2fs.dll`
formats the destination with F2FS through the provider, mounts it (`f2fs.sys: root open: mounted`), copies
the whole system (1,230-1,232 creates; `system32` 830 entries), gets through the registry phase, and marks
the volume clean (`f2fs.sys: clean shutdown; volume marked clean`).  The disk that install leaves behind
then reboots **with no medium attached** and reaches a user session (`ARC Paths: ... partition(2)
\ReactOS\`, `f2fs.sys registered`, `Session 0 is ready to go`); `STATUS.md`'s Phase E section and
`docs/vm-evidence.md` hold the transcripts and the numbers.

The boot half was already proven in Phase D (a GUI-installed tree copied onto an F2FS volume boots to a
user session); Phase E is the same property produced by the installer instead of by hand.

## 6. Unattended seeds: `BootPartitionSize`

An unattended seed can now describe the whole layout, including the boot partition, on a disk that carries
nothing but MBR code.  The key is read from `[Unattend]`:

| key | unit | meaning |
| --- | --- | --- |
| `BootPartitionSize` | MiB | size of the FAT boot partition the installer creates **ahead of** the install partition |

When it is present the installer creates two partitions, not one: the FAT boot partition first, the F2FS
system root second.  It formats the FAT one with the name `FAT` (not `FAT16`: fmifs maps `FAT` and `FAT32`
onto the MBR types and rejects anything else), marks it **active** in the MBR, and records it as the
*system* partition -- which is what puts the boot chain there while the system root stays on F2FS.  With a
16 MiB partition that is FAT16 and the MBR type is `0x04`.  When the key is absent the installer seeds
**16 MiB / FAT16 (`0x04`)** for the same case, so a bare disk still gets a bootable partition rather than
an unbootable system volume.

A complete seed is one paragraph of an unattend file; this is the one the E4 measurement used:

```ini
[Unattend]
DestinationDiskNumber = 0
DestinationPartitionNumber = 2
AutoPartition = 1
BootPartitionSize = 16          ; MiB, FAT, created ahead of the install partition
```

On a disk with nothing but MBR code, one run of that seed produced a 16 MiB FAT16 partition at sector 2048
(`p1 start=2048 size=32728 type=04 bootable`) and the F2FS root at sector 34776 (`p2 start=34776
size=3110940 type=83`); it staged `freeldr.sys` (our build), `rosload.exe`, a generated `freeldr.ini`
with `SystemPath=...partition(2)\ReactOS`, `BOOTSECT.OLD` and `mbr.old` on the first, and installed 1,230
files into the second before `f2fs.sys: clean shutdown; volume marked clean`.  That disk then boots with no
medium attached.  The trace lines to look for are
`E4_UNATTEND_LAYOUT: boot partition 0 (16 MiB, FAT, active), install partition 0` and
`E3_SYSPART_TRACE: install partition 2 on disk 0, system partition 1 on disk 0`.

Two limits of this key, both measured rather than assumed: the **wizard** parses it, so it needs a medium
built from the LiberNT tree (section 4 above) -- it is not a key this repository's tools read; and the FAT
partition it creates is booted by the **BIOS** chain only, with UEFI staging a separate increment.
