# Morning report — 2026-11-12

Overnight work on the F2FS driver and the LiberNT installation. Every claim below has a measurement
behind it; the artefacts are named so they can be re-checked.

## 1. The installed-boot "FreeLoader hang" was `MISMATCHED_HAL` (0x79)

**Symptom as recorded on 2026-11-10:** the installed GPT disk left the screen on the TianoCore logo with
QEMU at ~100 % CPU and no serial line, and it was filed as a FreeLoader UEFI hang.

**What it actually was.** The kernel prints a bugcheck to COM1 once the boot options name the serial
channel. With `DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS` appended to the installed `freeldr.ini` (on the
same `Options=` line), the disk printed within seconds:

```
*** Fatal System Error: 0x00000079
                       (0x00000002,0x00000000,0x00000002,0x00000000)
Backtrace: #00 ntoskrnl.exe+0xa1bc5  #01 hal.dll+0x9238d  #02 ntoskrnl.exe+0x43ca22 ...
```

`0x79` is `MISMATCHED_HAL`, raised at `hal/halx86/generic/halinit.c:121` as
`KeBugCheckEx(MISMATCHED_HAL, 2, Prcb->BuildType, HalpBuildType, 0)`: the kernel's build type was **0**
(free multiprocessor `ntkrnlmp.exe`) and the HAL's was **2** (`PRCB_BUILD_UNIPROCESSOR`, the free
uniprocessor `hal.dll`). The check fires before any video mode is set, so the last frame is the firmware
logo — which is what made it look like a loader hang.

**Root cause.** The medium's own root `freeldr.ini` names the HAL (`/HAL=halmacpi.dll`), but the template
the setup copies to the installed volume, `boot/bootdata/preinstall.ini`, named only the kernel, so
FreeLoader chose a HAL by machine type and picked the uniprocessor one.

**Fix** — LiberNT commit `ae2e52c877`:

```ini
Options=/KERNEL=ntkrnlmp.exe /HAL=halmacpi.dll /FASTDETECT /KDWATCHDOG=0
```

**Proof, end to end.** The medium's 343-byte `loader/freeldr.ini` extent was patched in place (a xorriso
remaster changed the ISO layout enough that the medium's UEFI bootmgr could no longer find
`\EFI\LiberNT\Boot\winload.efi`), then a fresh install on a 1.5 GB GPT disk was made from it. The
installed ESP's `freeldr.ini` carries the HAL line, and the disk boots with no medium:

| point | observation | screenshot |
| --- | --- | --- |
| FreeLoader | `f2fs: mounted device 0, root ino 3`, "Loading boot drivers..." | `b1.png` |
| kernel | no `0x79`; the boot splash paints | — |
| winlogon | "Loading your personal settings" | `b2.png` |
| first boot | "Installing devices 0 %" → 2 % | `b3.png`, `b5.png` |

## 2. Further filesystem fixes (all with green tests)

| fix | test | evidence |
| --- | --- | --- |
| Free-space facts were read once at mount; every commit and every query now refreshes them from the live writer (memory only, so legal above `PASSIVE_LEVEL`) | `a_write_moves_the_free_space_a_volume_query_answers` — asserted against the checkpoint's own `free_segment_count` | without the fix the test reads 11264 against 8192 |
| `SectorsPerAllocationUnit`/`BytesPerSector` came from `8`/`512` constants; they now come from the superblock's validated `log_sectors_per_block`/`log_sectorsize` | geometry assertions in `the_volume_facts_come_from_the_superblock` | the product is 4096 either way; the two reported fields were wrong on any non-512-sector volume |
| `FSCTL_DISMOUNT_VOLUME` was acknowledged without writing anything; it now publishes the session and writes the clean checkpoint | `a_dismount_leaves_a_clean_checkpoint` | without the fix the checkpoint is still dirty |

Gate: **TOTAL=505** (HOST=46 WINVOL=6 CLI=41 NT=186), clippy 0, DRIVER IMAGE OK.

## 3. What is still open

**Correction, 2026-11-12 evening:** the device install was not stuck.  With the host idle -- no competing
KVM guests, no 93-99 % full root filesystem -- the same untouched installer volume completed it and reached
a desktop with its taskbar (`o4.png`).  A gate watchdog showed no sustained gate hold during the phase (four
sub-second waits at t = 16-18 s, none later), so the deadlock the symptom suggested did not exist.  What the
investigation did find is that the shipping driver printed a line per request to COM1 while
`request-trace` exists to keep those out of a release build; that is now behind the feature, and a blocked
gate names its holder after one second (commit `21248b5`).  The text below is the earlier, wrong reading,
kept because it is what the measurements of the time showed.

The first boot now reaches the device-install page and stops: 0 %, then 2 %, ~108 % CPU, thirty minutes,
and it repeats identically on a second boot (`q2.png`). A trace-instrumented boot (driver rebuilt with
`request-trace`, volume rebuilt with `sload.f2fs`) shows winlogon loading `user32.dll` (ino 1463) and
`win32k.sys` (ino 1490), then raising its **own** `0xC000021A` hard error after opening `imm32.dll` and
`nfs41_np.dll`. Every filesystem request before it completed (`read: done` is the trace's last line), so
this is the session-manager layer, not a request the driver left pending. Next step there is a debug build
of winlogon/newdev to see which device-install step blocks, not more FSD tracing.

The kernel's boot-log/crash-dump paths also send `FSCTL_GET_RETRIEVAL_POINTERS` (0x90073), which the driver
answers `STATUS_INVALID_DEVICE_REQUEST`; that is the dump writer reacting, not a cause.

## 4. Artefacts and commits

* LiberNT: `ae2e52c877` (`boot/bootdata/preinstall.ini`).
* f2fsnt: `8181f14` (free space live), `7bb9a40`, `31f232c` (dismount writes the clean checkpoint),
  `1a8f0de`, `eab156b` (docs).
* `/var/tmp/inst3/installed.img` — the fresh HAL-fixed install; `/var/tmp/usit-medium-hal2.iso` — the
  patched medium; `/var/tmp/inst3/*.png` and `*.log` — screenshots and serial logs.
* Build tree trap: `/var/tmp/libernt-src` is ~1,970 files behind `/home/erkinalp/libernt-src`, so rebuilding
  `bootcd` from it loses the F2FS setup integration (the wizard then offers NTFS). Build from the home tree
  or sync first.
