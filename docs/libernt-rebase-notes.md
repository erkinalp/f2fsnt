# What the F2FS rebase kept, changed, and dropped

The `f2fs-boot` line was rebased onto `libernt/master` (`5953d68d3b`) on 2026-11-26.  Upstream is a hard fork
with a rewritten boot path and kernel, so this was not a mechanical replay: 14 of the 26 commits were
replayed (some adapted), and 12 were dropped.  This file records every decision, because a silently dropped
commit is a missing bug fix.

## Replayed

| commit | note |
| --- | --- |
| `474c56ce42` sdk/fslib: volume-shrink contract declarations | clean |
| `e530c64bbe` sdk/fslib: uuid declarations | clean |
| `ba28dd1836` build: GCC 13+ host | clean |
| `e212c98ffe` sdk/fslib: FAT16 BPB geometry | clean |
| `3c939b1412` setup/lib: format F2FS through its provider DLL | clean |
| `1081b41fc9` setup/lib: keep a hive the file copy placed | clean |
| `0816c313bb` setup/lib: active flag and MBR CHS triples | clean (the MBR path matters for a BIOS/CSM install; EFI installs do not use it) |
| `d8917b9753` setup: BootPartitionSize seed | conflict in `diskpage.c`, resolved to the seed logic |
| `47274ff6f0` setup/libernt: Format press plans the system FS | kept our addition (upstream has no equivalent) |
| `e857e9bfbb` setup/libernt: install volume gets the install FS on GPT | clean |
| `d15969aa4a` setup: strip measurement scaffolding | conflicts resolved: upstream's no-room guard and `0xFF` SCSI address kept; our NDEBUG/trace gate kept for `diskpage.c`; upstream's FAT32-only bootcode dispatcher kept |
| `841ddfda3e` bootdata: register f2fs.sys as a boot-start FS | **path-adapted**: `boot/bootdata/hivesys.inf` -> `image/data/hivesys.inf` |
| `a56e22346e` comctl32: no division by a zero text metric | clean |
| `65f33f6d2b` setup/boot: the F2FS install path | **split and adapted**, see below |

The integration commit was split: `base/setup/{lib,libernt}`, `base/system/{autochk,diskpart,format}`,
`dll/win32/mshtml` and `drivers/network/ndis` were kept; `boot/*` and `ntoskrnl/{cc,io}` were dropped.  Its
`bootsup.c` hunk that changed the EFI boot manager path to the FreeLoader UEFI loader was dropped (the fork
has its own boot manager at `\EFI\LiberNT\Boot\bootmgfw.efi`), while the partition-identity fallback was
re-implemented against upstream's rewritten `GetBcdPartitionElement`: when
`IOCTL_DISK_GET_PARTITION_INFO_EX` fails (a freshly formatted F2FS partition answers
`STATUS_INVALID_DEVICE_REQUEST`) the drive-layout entry by partition number is used instead of failing the
boot-configuration step.

## Dropped

| commit | why |
| --- | --- |
| `a86a8d4709` [FREELDR] Linux relocation copy | `boot/freeldr` no longer exists; the fork's `bootloader/` is a different codebase |
| `922823b3f0` [FREELDR] relocation stub dialect | same |
| `0090210b45` [FREELDR] F2FS boot-stage driver | same; the replacement is the `bootloader/lib/f2fs.c` port in this branch |
| `fc41c6de15` [FREELDR] ACPI boot node (0.4.16 HAL) | same |
| `859a9f5ce6` [FREELDR] ACPI boot node (target HAL) | same |
| `5b2daeca2a` setup/lib: disk without the SCSI IOCTL | the measurement scaffolding it carried is temporary, and upstream independently fixed both traps (no-room guard, `IOCTL_DISK_GET_LENGTH_INFO`); `srwcompat.c` would duplicate NT 10 ntdll exports |
| `43345c4f1f` setup/libernt: wizard for the NT 5.2 ABI | `selftest_stub.c`, `iconcompat.c`, `NO_DWM` and `NO_TASKKDIALOG` exist only to build for the pre-fork ABI |
| `7c824bc6cd` bootdata: list f2fs.sys/uf2fs.dll | upstream's `txtsetup.sif` has no `[SourceDisksFiles]`; the file list is the image tree (`image/data/txtsetup_sourcedisksfiles.ods` is the planning sheet) |
| `2050bf23a8` bootdata: empty `[HiveInfs.Fresh]` | upstream renamed it `[HiveInfs.Install]`, which exists |
| `ae2e52c877` bootdata: multiprocessor HAL in preinstall.ini | `preinstall.ini` is gone upstream; the HAL is chosen by the image build |
| `aaa5956fd6` boot: F2FS medium assembly script | it grafts a FreeLoader UEFI loader into an ESP; the fork's loader builds its own medium |
| `5d7c4fbfc5`-adjacent hunk of the integration commit | `ntoskrnl/cc` and `ntoskrnl/io` were rewritten; the Cc/IO fixes have no place as-is |

## Still to do

* The F2FS boot-stage reader has to exist for the *new* loader: `bootloader/lib/f2fs.c` against the
  `bootloader/lib/{fs,exfat,ntfs}.c` interface, registered in `bootloader/lib/fs.c`.
* The formatter/provider halves (`uf2fs.dll`) are unchanged from the f2fsnt release and still have to be
  grafted into the medium build.

## The Clang build tree (2026-11-29)

The fork is a Clang build (RosBE LLVM), but the tree on this host only had a GCC detour: `ninja bootcd`
stopped on GCC-only errors (flexible array members inside unions in `sdk/include/psdk/{wmistr,clusapi,
mmreg,vfw}.h`, then a GCC ICE in `dll/win32/powrprof/powrprof.c`).  A Clang tree now exists and completes:

```
output-Clang-amd64-release     # configured 2026-11-29, built by `ninja bootcd` -> LiberNT.iso (489 MiB)
```

Toolchain and environment (the maintainer's llvm-mingw, not a RosBE bootstrap install):

```
/home/erkinalp/.local/opt/rosbe/llvm -> /media/BNG/relbuild/toolchain/llvm-mingw-20261020-ucrt-ubuntu-22.04-x86_64
REACTOS_CLANG_LLVM_MINGW_ROOT=/media/BNG/relbuild/toolchain/llvm-mingw-20261020-ucrt-ubuntu-22.04-x86_64
REACTOS_LLVM_SOURCE=$HOME/scratch/llvm21-reactos    # llvm-project 21.1.8 overlay (see below)
```

`configure.sh --clang --release --no-feeds-update -DENABLE_CCACHE=0` plus the host-tools compiler pin:

```
-DCMAKE_HOST_TOOLS_EXTRA_ARGS=-DCMAKE_C_COMPILER:FILEPATH=/usr/bin/gcc-14;-DCMAKE_CXX_COMPILER:FILEPATH=/usr/bin/g++-14
```

The host's default `g++` (15.2) ICEs on `sdk/lib/fslib/ntfslib_new/src/filerecord/write/{move,filedata}.cpp`
and `gcc-14` was needed for the host tools; both compile with that pin.  The feeds are not checked out, so
`dxc`, `mesa`, `vulkan-1` and FFmpeg are absent from the build (the medium still boots).

### Build fixes the Clang tree needed

* `base/applications/cmdutils/CMakeLists.txt` — `ba28dd1836` disabled glmark2 for a GCC 13 libstdc++
  conflict; the WoW64/emulator target lists name `glmark2`, so on a Clang build it has to exist.  The
  include is now GCC-host-only.
* `base/setup/lib/CMakeLists.txt` — `fsutil.c` formats F2FS through `usit.dll`, so `setuplib` now imports
  `kernel32` (LoadLibraryW, GetProcAddress, GetLastError, SetEnvironmentVariableW).  GCC pulled those in
  implicitly; Clang's explicit import list did not.
* `sdk/include/libernt/wil/wil/wistd_type_traits.h` — WIL's vendored type traits declared a class template
  `__decay`, which shadows the Clang builtin that libc++ 21 uses; every kernel-mode C++ TU that includes WIL
  then failed in `<type_traits>`.  Renamed to `__wi_decay_impl` (helper is local to the header).
* `sdk/tools/cxx-runtime/build-cxx-runtime.py` runs with an LLVM 21 source tree while the toolchain is Clang
  23.1.4, so the runtime inputs need two local adjustments (kept out of the tree, in
  `$HOME/scratch/llvm21-reactos`, a symlink farm with a real `libunwind/` copy):
  - `libunwind/src/Unwind-seh.cpp` returns `4 /* ExceptionExecuteHandler */`; ReactOS's
    `EXCEPTION_DISPOSITION` has four members, so the returns are cast to the enum type;
  - LLVM 21's libc++ installs `libc++experimental.a` that its `cxx cxxabi unwind` build never makes; build
    the `cxx_experimental` target first (`cmake --build <arch>-cxx-build --target cxx_experimental`).

### The F2FS graft

`image/data/CMakeLists.txt` takes two cache variables so the out-of-tree binaries ride in the installed-image
tree of the medium, next to the boot-start service that `image/data/hivesys.inf` already registers:

```
-DF2FSNT_F2FS_SYS:PATH=/home/erkinalp/f2fsnt/target/x86_64-pc-windows-gnu/release/f2fs.sys
-DF2FSNT_USIT_DLL:PATH=/media/BNG/relbuild/nt-shim-target-x64/x86_64-pc-windows-gnu/release/usit.dll
```

Both land as `reactos/system32/{drivers/f2fs.sys,usit.dll}`, which the image list maps to
`Windows/system32/...` in the ISO.  Measured on the produced medium (`7z l LiberNT.iso`):

| entry | bytes |
| --- | --- |
| `Windows/system32/drivers/f2fs.sys` | 871694 |
| `Windows/system32/usit.dll` | 1791904 |

Booted under OVMF (`OVMF_CODE_4M.fd`, 2.5 GiB, `-cpu max`, `usb-tablet`, `-display none`) the medium reaches
the live desktop; the watermark reads `f2fs-rebase.65f33f6.amd64.clang.2219-291126`, i.e. this tree.
Driving the `Install LiberNT` wizard still needs working pointer input (QMP `input-send-event` clicks select
the icon but do not open it — the same input plumbing that blocked the earlier GUI runs).

## Taking the F2FS install through (2026-11-30)

The medium boots, the wizard runs, and the F2FS code path is exercised end to end under OVMF
(`-M pc -m 3072 -cpu max -smp 2`, `OVMF_CODE_4M.fd`, `usb-tablet`, `-display none`, QMP for input).
Two guest-side defects were found; one is fixed in this tree.

### 1. `KeQuerySystemTime` was not exported on amd64 (fixed)

`f2fs.sys` (built out of tree, classic API) imports `KeQuerySystemTime`.  `ntos/ntoskrnl.spec` exported it
only for win32 and riscv64 — the amd64 header makes it a shared-page read, so nothing in-tree needed the
symbol.  Result on the guest: the service never reached RUNNING, no FSD claimed the volume, no drive letter,
and the wizard's file-copy step failed with `0xC0000001` while the freshly formatted F2FS volume sat
unmounted (fsck of the partition on the host: clean, root inode only).

Measured before the fix: `sc query f2fs` → `STATE 1 STOPPED`, `WIN32_EXIT_CODE 1077`;
`sc start f2fs` → 127 (procedure not found).  Import/export diff against `ntos/ntoskrnl.exe` named exactly
one missing symbol.

Fix: the spec entry now exports the function on every architecture (ntoskrnl exports it on amd64 too).
After the rebuild: `sc query f2fs` → `STATE 4 RUNNING`.

### 2. The formatter cannot open a volume the FSD has seen (open)

With the driver running, the wizard's format step fails:

```
Setup could not format \Device\HarddiskVolume3 as F2FS.
format: cannot open \Device\HarddiskVolume3: unsupported: the device is smaller than one block
```

The same medium with the driver *not* loaded formats the partition correctly (fsck-valid F2FS in the
first run), and then fails later because nothing can mount it.  So the two states are:
no FSD → format works, copy fails; FSD loaded → copy would work, format fails.

Cause: `usit.dll` opens the volume by its volume device name (`\Device\HarddiskVolumeN`, with a
`\\?\GLOBALROOT\...` fallback) and sizes it through the volume object.  Once an FSD is registered, that
open no longer yields a raw, sized device, so the provider falls back to a path that reports a length of
zero and gives up.

Fix direction: hand the formatter the partition device (`\Device\Harddisk<N>\Partition<M>`) instead of the
volume devnode.  Setup already knows both numbers for the selected target
(`PARTENTRY::DiskEntry->DiskNumber`, `PARTENTRY::PartitionNumber`), but `FormatFileSystem_UStr` in
`base/setup/lib/fsutil.c` only receives the drive root, and the provider ABI (`PULIB_FORMAT`) takes that
one string.  Either the caller passes the partition path or the provider maps volume → disk extents first.
