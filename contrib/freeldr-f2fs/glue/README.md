# FreeLoader glue for the f2fs reader

This directory is the *whole* delta needed to make FreeLoader read an f2fs volume.  It turns the
portable reader in `contrib/freeldr-f2fs/f2fs_boot.c` into a FreeLoader `DEVVTBL`, registers it in
`fs.c`'s probe list, and nothing else.

```
glue/
  f2fs.c                      the DEVVTBL driver + f2fs_dev_read()  (deliverable)
  f2fs.h                      the two prototypes fs.c needs        (deliverable)
  freeldr-f2fs.patch          the complete tree change, as a patch  (deliverable)
  host-gcc13-fam-union.patch  a host-toolchain workaround, see below (not part of the glue)
  README.md                   this file
```

## What the glue does

| file in the LiberNT tree | what it is |
| --- | --- |
| `boot/freeldr/freeldr/lib/fs/f2fs.c` | the driver: `F2FsMount` probe, `Open`/`Read`/`Seek`/`GetFileInformation`/`Close`, `F2FsGetVolumeSize`, and the single callback the reader is written against, `f2fs_dev_read()` |
| `boot/freeldr/freeldr/include/fs/f2fs.h` | `F2FsMount()` / `F2FsGetVolumeSize()`, included from `freeldr.h` beside `fs/btrfs.h` |
| `boot/freeldr/freeldr/lib/fs/f2fs_boot.c/.h` | an **unmodified, byte-identical copy** of `contrib/freeldr-f2fs/f2fs_boot.c/.h` (sha256 `21e1c78c…8fa1ef`), so the reader stays a self-contained module and the same source still builds on Linux |
| `boot/freeldr/freeldr/lib/fs/fs.c` | `F2FsMount` in `FileSystems[]`, and a `"f2fs"` arm in `FsGetVolumeSize`'s service-name switch |
| `boot/freeldr/freeldr/CMakeLists.txt` | `lib/fs/f2fs.c` and `lib/fs/f2fs_boot.c` in `FREELDR_BOOTLIB_SOURCE` |

Design points that are not obvious:

* **The sector arithmetic lives in exactly one place.**  FreeLoader's disk driver rejects a byte
  position that is not a multiple of the sector size (`arch/i386/hwdisk.c: DiskSeek`), so
  `f2fs_dev_read()` serves an aligned offset with one `ArcRead` and an unaligned one a sector at a
  time through a static bounce buffer.  The reader only ever asks for offset 1024 and whole 4 KiB
  blocks, so the second path is there for correctness, not for today's call pattern.  No on-disk
  offset is written by hand anywhere in the glue; every one of them comes from the reader.
* **`BytesRead` may be NULL.**  `linuxboot.c` reads the whole kernel with `ArcRead(..., NULL)`;
  a driver that treats that as an error fails silently before a single byte is read.  (This was
  the first real bug here: the loader opened the payload, closed it, and nothing else happened.)
* **One `struct f2fs_volume` per mounted device, one `struct f2fs_inode` per open file**, both from
  FreeLoader's heap.  The inode is ~7.9 KiB and must not go on the stack: FreeLoader's protected
  mode stack is only 28 KiB (`STACKLOW 0x8000`..`STACKADDR 0xF000`), and the reader's own
  `f2fs_probe()` already uses 16.5 KiB of it (measured with `-fstack-usage`).
* **Nothing is written, and non-read opens are refused** with `EACCES`: the reader never writes and
  neither does the glue.
* **A mount prints a version and a named reason**, per the frozen-loader contract in
  `docs/freeldr-f2fs.md`: `F2FS: probe device N (reader 1)` before anything is trusted, and on
  failure `f2fs_diag()`'s own message (which component failed, how many entries the parent holds)
  rather than a new one.  A folded (case-insensitive) dentry match is a `WARN`, not an error.

## Build

The tree's own build, in a scratch checkout of `LiberNT/LiberNT` (`main-nt10`).  The tree's
`configure.sh` insists on a RosBE installation, which this host does not have, so the same CMake
invocation `configure.sh` ends with is used directly — system `i686-w64-mingw32-gcc`, which is what
`toolchain-gcc.cmake` defaults to on Linux:

Apply `host-gcc13-fam-union.patch` to the checkout **first** (`git apply host-gcc13-fam-union.patch`); see
the workaround subsection below for why.  Without it the build stops a few hundred objects in, and the stop
point moves with include order — on 2026-10-27 it was `sdk/lib/cmlib/cmheal.c.obj`, not the file recorded when
the patch was written.

```sh
cd /var/tmp/libernt-src
mkdir -p output-GCC-i386-debug && cd output-GCC-i386-debug
cmake -G Ninja \
      -DCMAKE_TOOLCHAIN_FILE:FILEPATH=/var/tmp/libernt-src/toolchain-gcc.cmake \
      -DARCH:STRING=i386 \
      -DCMAKE_BUILD_TYPE:STRING=Debug \
      -DENABLE_ROSTESTS=0 -DENABLE_ROSAPPS=0 \
      /var/tmp/libernt-src
ninja freeldr rosload
```

`Debug` matters: it sets `DBG=1`, and `lib/debug.c` is compiled with `DEBUG_CUSTOM`
(`DPRINT_DISK` + `DPRINT_FILESYSTEM` at full trace) and `DebugPort = RS232`, so the `F2FS:` lines
below appear on COM1.  A release build prints nothing and the proof would be invisible.

Products (`output-GCC-i386-debug/boot/freeldr/freeldr/`), as rebuilt on 2026-10-27 from the PR branch
(`8653e6938a4` driver + `e01cfaba08e` relocation fix):

```
freeldr.sys   340480 bytes  sha256 c02962a28a9b07ecb6c742d64f5ae3b0f01dcbddbb4594d9f0ec94180d81b717
rosload.exe   383536 bytes  sha256 1639923b792857570ac29dcf6d9c1b1dc72b7dba750bb2fd1027b17dd5b9dcd3
```

These hashes moved when the driver and the relocation fix landed, and they will move again.  They are here so
a build can be *identified*, not so it can be trusted on sight.  To decide whether a build is current, ask it
what it can do rather than comparing hashes from memory:

```sh
strings -a freeldr.sys | grep -c "unsupported feature"   # >=1: the feature-word refusal is present
strings -a freeldr.sys | grep -c "f2fs: mounted"         # >=1: the release-visible mount line is present
```

A build that answers **0** to the first ignores the feature word, so a volume that should be refused is
mounted and booted instead.  That is exactly the stale-build trap the harness now warns about
(`docs/e2e-boot.md`, trap 16); the pre-fix build's hashes were `2c7fd84d…` / `63156dea…`.

**Both stages come from the same build.**  This tree's `freeldr.sys` is a one-stage loader whose
only job is to chainload `rosload.exe` (`freeldr.c: LaunchSecondStageLoader`), and every
`BootType=` (including `Linux`) lives in `rosload.exe`.  The f2fs driver lives in `freeldr.sys`
and `rosload.exe` calls it through `rosload.spec`'s imports of the fs functions — so
`strings rosload.exe | grep f2fs` finding nothing is correct, not a missing driver.  A
`freeldr.sys` from one build with a `rosload.exe` from another will not work.

### Host toolchain workaround (not part of the glue)

`host-gcc13-fam-union.patch` changes two lines in `sdk/include/xdk/iotypes.h`:
`STORAGE_QUERY_DEPENDENT_VOLUME_{LEV1,LEV2}_ENTRY ...[]` inside a union becomes `...[1]`.  GCC
rejects a flexible array member in a union in every C dialect (tested `gnu89`/`gnu99`/`gnu11`/
`c99` with and without `-fms-extensions`), and the generated `sdk/include/ddk/ntifs.h` inherits that
union, so any object that pulls it in fails however far from FreeLoader it lives.  The struct is unused by
FreeLoader; if the tree is ever built with MSVC or clang the patch can be dropped.

The **stop point is not stable**, because it is whichever object first includes that header: when this
subsection was written it was `sdk/include/asm/genincdata.c` (`genincdata.c.obj`, reached through
`freeldr_common`), and on 2026-10-27 the same error appeared earlier at `sdk/lib/cmlib/cmheal.c.obj`.  If a
build fails on `flexible array member in union`, this patch is the answer regardless of which file it names.

## Boot it

The harness does everything else.  It needs `--boot-files` pointing at the directory holding the
two files above (it copies `FREELDR.SYS` and `ROSLOAD.EXE` into the FAT boot partition, and the
journey's `freeldr.ini` selects the f2fs partition for the payload):

```sh
cd /home/erkinalp/f2fsnt
scripts/e2e/f2fs-boot.sh prepare                 # boot sectors + toolchain, once
scripts/e2e/f2fs-boot.sh run 09-f2fs-whole-file-payload \
    --boot-files /var/tmp/libernt-src/output-GCC-i386-debug/boot/freeldr/freeldr
```

Result — the harness's own verdict, `kvm`, unmodified scripts:

```
[e2e] PASS 09-f2fs-whole-file-payload (FreeLoader reads a whole file from f2fs and enters it)
```

Disk shape and QEMU command (from `target/e2e/runs/09-f2fs-whole-file-payload/{qemu.cmd,serial.log}`):

```
p1 active type=0x06 start_lba=2048   count=32768   -> FAT16, FreeLoader + rosload + freeldr.ini
p2        type=0x83 start_lba=34816  count=131072  -> f2fs 64 MiB, /PAYLOAD.BIN (787968 bytes)

qemu-system-x86_64 -M pc -m 512 -smp 1 -accel kvm \
  -drive file=.../disk.img,format=raw,if=ide,index=0,media=disk \
  -boot c -display none -serial file:.../serial.log -monitor unix:.../monitor.sock,server=on,wait=off \
  -no-reboot -rtc base=utc
```

Serial log, verbatim (unrelated trace lines omitted):

```
(/boot/freeldr/freeldr/lib/fs/f2fs.c:419) trace: F2FS: probe device 0 (reader 1)
(/boot/freeldr/freeldr/lib/fs/f2fs.c:444) trace: F2FS: mounted device 0, reader 1: 16384 blocks of 4096, 512 blocks/seg, cp 512, nat 2560, main 4096, root ino 3
(/boot/freeldr/freeldr/lib/fs/f2fs.c:210) trace: F2FS: open '\PAYLOAD.BIN' (mode 0)
(/boot/freeldr/freeldr/lib/fs/f2fs.c:303) trace: F2FS: '\PAYLOAD.BIN' ino 4, size 787968, mode 0x81b4
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 512 bytes at 0x0
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 512 bytes at 0x200
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 512 bytes at 0x400
(/boot/freeldr/freeldr/lib/fs/f2fs.c:191) trace: F2FS: GetFileInformation(1) -> size 787968, pointer 0x600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0x600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0x20600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0x40600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0x60600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0x80600
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0xa0600
E2E:F2FS:PAYLOAD:ALIVE
E2E:F2FS:PAYLOAD:CHECKSUM:OK sum=0x49e68000
```

The last two lines are the payload's own: it was read from the f2fs volume, control reached it, and
a checksum that folds every dword of the image with its own address matched — so a reader that
returned the right first clusters and garbage later could not produce it.

## What does not work

**A payload larger than ~1 MiB cannot be entered, and the reason is the loader, not f2fs.**
Journey 10 (13.6 MB payload, 96 MiB volume) is red with this build:

```
F2FS: mounted device 0, reader 1: 24576 blocks of 4096, ...
F2FS: '\PAYLOAD.BIN' ino 4, size 13633024, mode 0x81b4
... 104 x "F2FS: read 131072 bytes" (the whole 13.6 MB, indirect node blocks included)
[e2e]   reason   : QEMU exited by itself (rc=137) before the completion marker; a triple fault or reboot shows up this way
[e2e]   missing  : /E2E:F2FS:PAYLOAD:ALIVE/ /E2E:F2FS:PAYLOAD:CHECKSUM:OK/
```

The read half is complete — the f2fs driver delivers all 13.6 MB.  The failure is in
`linuxboot.c`'s placement: `MmAllocateMemoryAtAddress(LinuxKernelSize, 0x100000)` fails, the image
lands at 0x245000, and `BootLinuxKernel()` relocates it down to `LINUX_KERNEL_LOAD_ADDRESS`
(0x100000) — straight through `rosload.exe`, which is loaded at 0x200000.  The code performing the
copy is destroyed while it runs.  Bisected by e2e-dev: an image ending at ≤1024 KiB is entered, one
ending at 1152 KiB is not.

It goes green when the loader reserves the second stage's image in its memory map (or places the
Linux image where it cannot overlap it).  That is a `boot/freeldr/freeldr` change and is *not* in
this patch; journey 09 exists so a loader placement limit is never mistaken for a reader bug.

Two smaller findings from the same work:

* A 64 MiB f2fs volume cannot hold a >11.56 MiB payload: `mkfs.f2fs`'s overprovision leaves too
  few segments and `sload.f2fs` dies with `[ASSERT] reserve_new_block: Can't find free block`
  (reproduced here, and independently by e2e-dev).  96 MiB works; journey 10 uses that.
* FreeLoader's CMake does not track `.inc` includes of the realmode assembler sources
  (`add_asm_files` lists only the `.S` files), so editing `arch/realmode/*.inc` needs a
  `touch arch/realmode/i386.S` or the rebuild silently does nothing.

## Verification done on the way here

* The fixture was checked *before* booting it: a host build of the same reader
  (`host_main.c`) read `/payload.bin` out of the volume and the FNV-1a of the bytes matched what
  the payload builder recorded — so a boot failure could not be blamed on a bad volume.
* The first boot opened the payload and never read it: `BytesRead == NULL` was rejected.  Fixed,
  and the fix is the `if (BytesRead)` guard in `F2FsRead`.
* A control run with the *same* payload and boot type but partition 2 as FAT16 failed in exactly
  the same place, which is what separated "my glue" from "the loader's payload entry" when the
  12 MiB case first failed.
