# The LiberNT boot loader reads F2FS: end-to-end, measured 2026-11-29

The F2FS reader in `contrib/freeldr-f2fs/` was ported into the fork's in-house loader as
`bootloader/lib/f2fs.c` (LiberNT tree, GPL-3.0-or-later, derived from this reader's GPL-2.0-or-later).  This
records the test that runs the chain under OVMF and the two bugs the test caught.

## What was booted

UEFI (OVMF x64, `OVMF_CODE_4M.fd`) with one GPT disk whose GUIDs are the ones the loader's own BCD expects
(`image/bcd/CMakeLists.txt`, namespace `354fa6e5-5e45-49af-91bf-1fd2754e470a`):

| partition | sectors | GUID | contents |
| --- | --- | --- | --- |
| ESP, 64 MiB | 2048..133119 | `21c65713-0b7d-505e-8a19-9632c1786a40` | `\EFI\LiberNT\Boot\{bootmgfw.efi,BCD}`, `\EFI\BOOT\BOOTX64.EFI` |
| system, 512 MiB | 133120..1181695 | `b6c97b9b-d7c6-5a59-a6a3-33052b51da63` | **F2FS**, built with `mkfs.f2fs` and filled with `sload.f2fs` |

Disk GUID `74b22719-6cc5-595d-8aec-0bbb9e5f2138`; the BCD (`bootloader/image/BCD`, built by
`ninja bootloaderesp`) points the loader at `\Windows\system32\winload.efi` **on the system partition**, so
the first F2FS read happens in the boot manager itself.  The system partition was produced by:

```
mkfs.f2fs -f -l LIBERNT root.img
sload.f2fs -f staged-tree root.img
host-tools/bin/mkdiskimg -gpt -diskid 74b22719-… -o disk.img \
    -partition esp.fat  -start 2048   -guid c12a7328-f81f-11d2-ba4b-00a0c93ec93b -id 21c65713-… -name "EFI system partition" \
    -data      root.img -start 133120 -size 1048576 -guid ebd0a0a2-b9e5-4433-87c0-68b6b72699c7 -id b6c97b9b-… -name LiberNT
```

The staged tree holds the amd64 `ntoskrnl.exe`, `hal.dll`, `winload.efi`, `lfbbvid.dll`, `kdcom.dll`, the
NLS set and an arch-neutral `config/SYSTEM` — a minimal root, because the tree's own image build does not
complete on this host's GCC (see below).  QEMU: `-M pc -m 2048 -cpu max -smp 2`, OVMF 4M code+vars,
`-serial file:serial.log`, `-display none`.

## Result

`docs/evidence/2026-11-29/uefi-f2fs-boot-serial.log`:

```
LiberNT Boot Manager, firmware … UEFI 2.70
BCD store \EFI\LiberNT\Boot\BCD: 1 entries, 0 tools, timeout 3 s
  Entry 1: LiberNT (default)
f2fs: dev off=68157440 len=536870912 bs=512 mem=0 disk=0 part=2
f2fs: probe rc=0 blocks=131072 bps=512
f2fs: lookup \Windows\system32\winload.efi rc=0 size=946176

LiberNT OS Loader, firmware … UEFI 2.70
OS loader: system root \Windows\, options SOS DEBUG DEBUGPORT=COM1 …
f2fs: probe rc=0 blocks=131072 bps=512
OS loader: loading the SYSTEM hive
f2fs: lookup \Windows\system32\config\SYSTEM rc=0 size=1515520
OS loader: loading ntoskrnl.exe and hal.dll
f2fs: lookup \Windows\system32\ntoskrnl.exe rc=0 size=3641344
f2fs: lookup \Windows\system32\hal.dll rc=0 size=675840
f2fs: lookup \Windows\system32\lfbbvid.dll rc=0 size=1081344
f2fs: lookup \Windows\system32\kdcom.dll rc=0 size=36864
OS loader: loading the NLS files
f2fs: lookup \Windows\system32\c_1252.nls rc=0 size=66082
f2fs: lookup \Windows\system32\c_437.nls rc=0 size=66594
f2fs: lookup \Windows\system32\l_intl.nls rc=0 size=5564
OS loader: loading the boot drivers
The boot driver system32\drivers\acpi.sys could not be loaded.
…
[    0.000000] Registers: RIP=fffff8007c9c98de …
KdSendPacket: Got exception 0x80000003 …
```

The `f2fs:` lines came from temporary `DbgPrint` instrumentation and were removed afterwards; the final
clean build reproduces the same chain up to the kernel's first `[0.000000]` output.  The kernel stops at an
assertion because this minimal root has none of the boot-critical drivers the SYSTEM hive names
(`acpi.sys`, `pci.sys`, `partmgr.sys`, …) — that is past the boot chain, not a failure of the reader.

**Negative control** (`uefi-blank-partition-control.log`): the same disk with the system partition zeroed
gives `f2fs: probe rc=-2` and `\Windows\system32\winload.efi could not be read.` — so the successful run
really read the F2FS volume rather than falling back to another device.

## The two bugs the test caught

1. **The probe wiped its own device.**  `f2fs_probe()` began with `memset(vol, 0, sizeof(*vol))`, which the
   port had made destroy `vol->Device` right after it was set; every read then failed the `DkRead`
   preconditions with `BlockSize == 0`.  The port passes the device explicitly and re-installs it after the
   zeroing.
2. **Alignment made the reads fail in the OS loader.**  `DkRead` takes an aligned fast path and otherwise
   goes through a bounce buffer; a 4 KiB stack buffer from `winload` failed the read while the same read
   worked in `bootmgfw`.  All F2FS I/O now goes through one page-aligned 4 KiB buffer
   (`F2fsIo`, `read_bytes()`), independent of `DkRead`'s bounce path.

## What is still open

* A full boot to the desktop needs the tree's real system image.  `ninja bootcd` on this host fails in
  unrelated code (`sdk/include/psdk/wmistr.h:224`, `clusapi.h` — flexible array members inside unions that
  GCC 13 rejects, and a GCC internal compiler error in `dll/win32/powrprof/powrprof.c`), so the image was
  not built; the fork is built with clang.
* The kernel side still needs `f2fs.sys` in the image (and `usit.dll`, the formatter/checker provider, in
  the setup medium) for the running system to mount C: — the loader reading the volume is the prerequisite,
  not the whole story.  Both have an amd64 build: `target/x86_64-pc-windows-gnu/release/f2fs.sys`, and
  `nt-shim` builds `usit.dll` for `x86_64-pc-windows-gnu` in 5 s (measured 2026-11-29, 1,791,904 bytes), so
  a 64-bit medium can carry both; the release script only builds the i686 variant today.
