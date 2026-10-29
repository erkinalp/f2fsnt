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

## 5. Current blockers (measured, not guessed)

* The rebuilt wizard's disk list shows **no rows** and Next stays disabled, although
  `NtQuerySystemInformation(SystemDeviceInformation)` reports one disk, `\Device\Harddisk0\Partition0` opens, and
  the geometry/SCSI/MBR reads succeed.
* The live session **cannot load a driver**: `OpenSCManagerW` fails with `ERROR_PATH_NOT_FOUND` (no SCM) and
  `NtLoadDriver` answers `0x61` for every image path tried.  So a volume formatted as F2FS cannot be mounted to
  receive the installation; that needs a live-hive `Services\f2fs` entry (boot-time load) or an offline writer.

The boot half is already proven (Phase D): a GUI-installed tree copied onto an F2FS volume boots to a user
session.
