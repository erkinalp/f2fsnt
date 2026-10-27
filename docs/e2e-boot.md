# The end-to-end boot test: FreeLoader reads a payload off a volume

This is the harness that answers one question with the machine instead of with reasoning:
**does FreeLoader, booted by the BIOS from the boot partition, actually read a file from the
second partition and transfer control to it?** In Phase 2 the second partition is f2fs, and the
same chain is the acceptance test for `contrib/freeldr-f2fs/`.

It is deliberately not part of `scripts/gate.sh`: a boot test needs QEMU and a few seconds of
wall clock, so it runs on demand, by name, and each journey builds its own disk image.

```mermaid
flowchart LR
    A["BIOS (SeaBIOS)<br/>LBA 0"] --> B["MBR<br/>dosmbr.S, assembled here"]
    B -->|"reads the active partition's<br/>first 4 sectors to 0:7C00<br/>DL = 0x80"| C["VBR<br/>fat.S, assembled here"]
    C -->|"reads FREELDR.SYS<br/>into 0000:F800"| D["FREELDR.SYS<br/>stage 1"]
    D -->|"mounts the boot FAT volume,<br/>loads and calls ROSLOAD.EXE"| E["ROSLOAD.EXE<br/>stage 2, the boot manager"]
    E -->|"reads freeldr.ini,<br/>then opens BootSectorFile on<br/>partition(2)"| F["payload partition<br/>FAT today, f2fs in Phase 2"]
    F -->|"512 bytes to 0:7C00,<br/>0xAA55 check, jump"| G["PAYLOAD.BIN<br/>prints E2E:PAYLOAD:ALIVE"]
```

The payload is the only component that can print the pass marker, and its bytes exist only on
the second partition, so a green run cannot be produced by loader progress messages alone.

## Running it

```sh
# one-time (and after changing the FreeLoader source or the toolchain):
scripts/e2e/f2fs-boot.sh prepare

scripts/e2e/f2fs-boot.sh list                    # journeys, risk, phase, pending reasons
scripts/e2e/f2fs-boot.sh run 01-fat-payload-probe
scripts/e2e/f2fs-boot.sh all                     # every implemented journey + a pending summary

# options
--keep          keep the disk image on success (it is always kept on failure)
--dry-run       build and assemble the image, do not boot it
--verbose       print the freeldr.ini and the exact QEMU command
--timeout N     override the journey's hard timeout
--accel kvm|tcg force an accelerator (default: kvm when /dev/kvm is usable, else tcg)
--boot-files D  use a FreeLoader build from directory D instead of the reference extraction
--payload-image F  payload for journeys 09/10 from another workstream (else one is generated)
--freeldr-image IMG, --libernt-src DIR, --image-offset BYTES
                where to take the reference FreeLoader and the boot-sector sources from
```

Exit codes: `0` pass, `1` fail (with the serial log, image and QEMU command printed),
`2` usage/configuration problem, `77` journey declared pending.

`E2E_CACHE` relocates the cache and run directory (default `<repo>/target/e2e`, gitignored).
Everything else is fixed: same partition geometry, same MBR/VBR bytes, same volume serial and
timestamps, so **two runs of the same journey produce byte-identical images** (verified: two
consecutive runs of journey 01 gave `sha256 1028ac70…8e5f8d` for both).

### What must be on the host

`qemu-system-x86_64` (10.2 here), `python3` (3.11+ for `diskimg.py`), `nasm` (the probe
payload), `gcc`/`ld`/`objcopy` (the boot sectors), and — only if you want the reference
FreeLoader extracted rather than supplied — an image that carries it (`/var/tmp/libernt/ReactOS.img`
by default). `mkfs.f2fs`/`sload.f2fs` are needed by Phase 2 journeys only.

There is **no mtools on this host and no root**, which is why `scripts/e2e/diskimg.py` exists:
it writes FAT16/FAT32 volumes and MBRs from nothing but the standard library. Its `self-test`
covers the FAT16 and FAT32 round trips, subdirectories, cluster geometry, determinism and the
partition-table encoding; every image it writes in the harness is additionally read back with
its own reader before booting, and its output was cross-checked against `7z` as an independent
FAT reader (both agree: file system, cluster size, file name, size).

## The disk the harness builds

| piece | value | why |
|---|---|---|
| sector size | 512 B | what both the boot code and QEMU's IDE assume |
| partition 1 | LBA 2048, 16 MiB, type 0x06, **active** | FAT16, holds `FREELDR.SYS`, `ROSLOAD.EXE`, `FREELDR.INI` |
| partition 2 | LBA 34816, size per journey, type 0x06 (FAT) or 0x83 (f2fs) | the payload volume |
| MBR | `dosmbr.S`, assembled from the LiberNT tree at 0x7C00 | finds the active partition, reads 4 sectors to 0:7C00, jumps with DL |
| VBR | `fat.S`, assembled from the LiberNT tree at 0x7C00 | FAT12/16 loader for FREELDR.SYS |

The BPB's **hidden-sectors field is the partition's start LBA**, not zero. This is not
cosmetic: FreeLoader's boot sectors compute their absolute LBA reads as `sector + hidden`, so a
volume that lies about where it starts makes the loader read the MBR gap and jump into zeros.
That single field cost more debugging time than anything else in this harness.

## Journeys

| # | risk | phase | what it proves | state |
|---|---|---|---|---|
| 01 | HIGH | 1 | FreeLoader reads a file from partition 2 and jumps to it (payload prints its own marker on COM1) | **green** (≈1.8 s) |
| 02 | MEDIUM | 1 | the harness goes red when the payload never runs, and only after the loader demonstrably reached the payload volume | **green** (≈8 s, it waits out its own short deadline) |
| 09 | HIGH | 2 | a **whole file** read from f2fs (768 KiB, 128 KiB chunks) is entered and its content checksums correct | **green**, with a f2fs-capable `--boot-files` |
| 10 | HIGH | 2 | a >11.56 MiB payload from f2fs (indirect node levels) is loaded and reached | **green** — the loader was fixed: `BootLinuxKernel` now copies its copy loop into a page above `max(src,dst)+size` before relocating, so the destination (fixed at 0x100000 by the protocol) can no longer be reached through its own code. Verified at 13.6 MiB and 24 MiB |
| 11 | HIGH | 2 | a config naming `\payload.bin` boots a volume holding `PAYLOAD.BIN` | **green** — `case-folded "payload.bin" to "PAYLOAD.BIN" in \ (exact match not present)`, then the payload's checksum OK, so the fold found the right file |
| 12 | HIGH | 2 | a volume with an unsupported feature bit is **refused by name**, and does not hang | **green** — a populated, otherwise-bootable volume with `F2FS_FEATURE_VERITY` set is refused: `f2fs: unsupported feature bits 0x00000400: this loader cannot read this volume ...`. The payload never runs. This journey found two real bugs: the reader ignored the feature word entirely, and the glue read its diagnostic *after* freeing the volume, printing freed memory |
| 13 | MEDIUM | 2 | a bare `mkfs.f2fs` volume (nothing but the formatter touched it) mounts and diagnoses | **green** — the reader reports `mounted ... root ino 3` on a volume whose root inode exists only in the checkpoint's NAT journal, then reports `f2fs: not found: \PAYLOAD.BIN (no case-insensitive match either)` as an **err:** line, so a release loader prints it too |
| 14 | HIGH | 2 | a crashed (dirty) volume still boots | **green** — both checkpoint packs get `CP_UMOUNT_FLAG` cleared and their checksums recomputed, and the payload still runs with its checksum OK. Confirmed independently: `f2fsnt repair` reports `was_dirty=true` for the fixture, so the reader demonstrably needs none of what a dirty flag records |
| 15 | LOW | 2 | a payload under `\BOOT`, named `\boot\payload.bin` | **green** — per-component fold and a real directory descent (installer-produced volume). The reader reports only the file's fold and folds the parent silently; the boot itself is the parent's evidence. **Inline data is covered by journey 17**, not here |
| 17 | MEDIUM | 2 | a 512-byte payload stored **inline in the inode** boots | **green** — `BootType=BootSector` reads exactly 512 bytes from `\SECT.BIN` on f2fs, so the reader serves the content out of the inode's `i_addr` area rather than a data block. Requires the installer to create small files with their content (`populate`), which it now does, and the populate test asserts the file really is inline |

Pending is a **tracked gap, not a skip**: each pending journey file names the exact blocker in
`JOURNEY_PENDING_REASON`, `list` prints it, `all` prints it and counts it, and the run exits 77.
None of them is silently green.

### The two f2fs journeys, and the loader limit that used to be between them

Both use the same shape: FAT16 boot partition with a two-stage FreeLoader, `BootType=Linux` with
`Kernel=\PAYLOAD.BIN` and `BootPath=multi(0)disk(0)rdisk(0)partition(2)`, and partition 2 is a
volume built by `mkfs.f2fs` + `sload.f2fs` (`e2e_build_f2fs_volume` checks the superblock magic
before handing it over).

`BootType=Linux` is used because it is the only boot type in this tree that reads a **whole file**
(`BootSectorFile` reads exactly 512 bytes).  Two payloads are involved, and the reason they are
different sizes is not performance:

* **journey 09 -- 768 KiB, green.** The generated probe (`payloads/linux-probe.py`) prints
  `E2E:F2FS:PAYLOAD:ALIVE`, then checksums every dword of the image it was handed *folded with its
  own address*, and prints `E2E:F2FS:PAYLOAD:CHECKSUM:OK sum=0x…`.  The address folding matters: a
  plain sum is blind to blocks trading places, which is exactly the reader bug this must catch.
  Passing this journey means FreeLoader resolved `\PAYLOAD.BIN` on the f2fs volume, read the whole
  file in 128 KiB chunks, entered it, and the bytes were correct.
* **journey 10 -- 13 MiB (>12 120 064, the first size that walks `i_nid[2]`), green.** The reader was
  never the problem here, and the way that was established is worth keeping: the **red** run's serial log
  contained all 104 `F2FS: read 131072 bytes` lines, so the whole image had already been read before
  anything failed.  What failed was the loader.  `MmAllocateMemoryAtAddress(13 MiB, 0x100000)` fails, the
  fallback places the image at **0x245000**, and relocating it down to 0x100000 copied *through*
  **rosload.exe at 0x200000** and through the loader's own heap, so the code doing the copy destroyed
  itself -- exception 0D with `EIP` inside rosload, captured in `screen.ppm`, and bisected at 128 KiB (an
  image ending at 0x200000 is entered, one ending at 0x220000 is not).  The fix moves the copy loop into a
  page above `max(src,dst)+size` before relocating, so the loop can never be inside the range it writes; it
  travels in the same PR as the reader, and this journey is the proof of it.  Also verified at 13.6 MiB and
  24 MiB, i.e. well past the 12 MiB boundary that makes the point.

Neither journey is a skip: with no `--boot-files` both report `PENDING` (77) with the reason.  With a build
that carries the driver **and** the relocation fix, both go green -- re-verified 2026-10-27 by rebuilding
`freeldr.sys`/`rosload.exe` from the PR branch and running the whole suite: **10 passed, 0 pending,
0 failed**.  Trap 16 below is what a *stale* build does to that count, and it is not obvious enough to
leave to memory.

Building the volume has one non-obvious constraint, measured: **64 MiB is too small for a
>11.56 MiB payload.** `mkfs.f2fs` reserves segments for overprovision and `sload.f2fs` then fails
with `[ASSERT] reserve_new_block: Can't find free block`, even with `-o 0`.  96 MiB works with
mkfs defaults (128 MiB also does), which is why journey 10 uses `PART2_SECTORS=196608`.

### Writing a journey

A journey is one sourced shell file in `scripts/e2e/journeys/`, and the harness owns everything
else. It may set:

| variable | meaning |
|---|---|
| `JOURNEY_TITLE`, `JOURNEY_RISK`, `JOURNEY_PHASE` | what `list` and the summary show |
| `JOURNEY_TIMEOUT` | hard timeout in seconds (the only time-based bound) |
| `JOURNEY_PAYLOAD_PART` | `fat` (type 0x06) or `f2fs` (type 0x83) for partition 2 |
| `JOURNEY_PART2_SECTORS` | payload partition size, in 512-byte sectors |
| `JOURNEY_EXPECT` | markers that must all appear (hard) |
| `JOURNEY_EXPECT_SOFT` | markers recorded but never fatal (TRACE-dependent) |
| `JOURNEY_DONE` | marker that ends the run early (default: last of `JOURNEY_EXPECT`) |
| `JOURNEY_FORBID` | markers that fail the run as soon as they appear |
| `JOURNEY_EXPECT_FAILURE` | a serial signature: the journey passes only if the harness *fails* with it |
| `JOURNEY_EXPECT_HARNESS_FAILURE` | 1 = pass iff the loader reached the payload stage, the payload never ran, and the harness failed |
| `JOURNEY_MUST_NOT_APPEAR` | for the two failure modes: content that must not have run |
| `JOURNEY_IGNORE_GLOBAL_FORBID` | 1 = do not treat the always-fatal loader messages as fatal |
| `journey_build WORKDIR` | must write `$WORKDIR/freeldr.ini` and `$WORKDIR/payload.img` |
| `journey_prereq` | optional; prints a reason and returns non-zero when the journey cannot run (missing artifacts, a build without f2fs). The harness then reports `PENDING` + that reason and exits 77 |

Two rules, both learned by breaking them:

* **Build shared fixtures through a harness helper, never a private copy of the path.**
  `e2e_probe_payload` exists because journey 02 kept its own idea of where the probe binary
  lived, passed on its own, and failed inside `all` once journey 01 moved it.
* **Run `all` from a cold cache (`rm -rf target/e2e/payloads target/e2e/runs`) and run each
  journey alone.** `all` caught the above; a single-journey run could not.

### Journey 01 in detail (the Phase 1 deliverable)

The fixture is the reference FreeLoader — `FREELDR.SYS`, `ROSLOAD.EXE` and `FREELDR.INI`
extracted unmodified from the ESP of `/var/tmp/libernt/ReactOS.img` — plus a 512-byte
real-mode probe payload (`scripts/e2e/payloads/probe-sector.S`) on partition 2 and this
`freeldr.ini` on partition 1:

```ini
[FREELOADER]
DefaultOS=E2E
TimeOut=1
Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200
[Operating Systems]
E2E="E2E payload probe on partition 2"
[E2E]
BootType=BootSector
BootPath=multi(0)disk(0)rdisk(0)partition(2)
BootSectorFile=\PAYLOAD.BIN
```

Hard assertions: `E2E:PAYLOAD:ALIVE` and `E2E:PAYLOAD:END` (both exist only inside the payload
file on partition 2). Soft assertions, recorded but never fatal because a release build emits no
TRACE: `Loading second stage loader`, `FsRegisterDevice(…partition(2))`,
`BootPath=multi(0)disk(0)rdisk(0)partition(2)`, `OemName: E2EPAYLO` — the last one is the mount
probe dumping *that* volume's boot sector, i.e. direct evidence that partition 2 is the volume
being read.

The observed chain in the passing log (`target/e2e/runs/01-fat-payload-probe/serial.log`):

```
freeldr.c:102  trace: BootMain() called.
freeldr.c:50   trace: Loading second stage loader 'multi(0)disk(0)rdisk(0)partition(1)\rosload.exe'
fat.c:1666     trace: FatMount(0) success
bootmgr.c:259  trace: Argv[4]: 'BootPath=multi(0)disk(0)rdisk(0)partition(2)'
bootmgr.c:259  trace: Argv[5]: 'BootSectorFile=\PAYLOAD.BIN'
fat.c:236      trace: OemName: E2EPAYLO
fat.c:1666     trace: FatMount(0) success
E2E:PAYLOAD:ALIVE dl=0x80
E2E:PAYLOAD:END
```

`dl=0x80` is the payload's own report of the BIOS drive it was booted from, printed after
saving DL before the UART writes clobber DX (an earlier version of the probe printed `0xf8`,
the low byte of the UART port — see the traps below).

## Deterministic stopping, and what a red run looks like

* The stop condition is **log content**, polled every 50 ms; the only time-based bound is a hard
  timeout. The guest runs under `timeout --foreground -k 5`, so the limit is enforced by an
  independent process even if the polling loop is disturbed.
* On success the run stops the moment the payload's marker appears (journey 01 takes **~1.8 s**
  wall clock; the whole suite, `prepare` from a cold cache included, is **~10 s**).
* On failure the harness prints the reason, every expected marker that is missing, the **absolute
  path of the serial log**, the absolute path of the disk image, the QEMU command line, the last
  80 lines of the serial log and the last 20 lines of QEMU's own output.  It also photographs the
  **VGA console** (`screen.ppm` in the run directory, via the QEMU monitor) before stopping the
  guest, because FreeLoader's bugcheck and ASSERT text is drawn there and never reaches the
  serial port -- a run that "did nothing" on serial is usually one that died loudly on screen. The image is always kept
  on failure; on success it is deleted unless `--keep` is given.
* Every always-fatal loader message (`Unable to open`, `Invalid boot sector magic`,
  `Unable to load boot sector file`, `Error opening freeldr.ini`, …, see `GLOBAL_FORBID`) ends a
  run in about a second instead of burning the timeout. A journey that *wants* a failure clears
  the list with `JOURNEY_IGNORE_GLOBAL_FORBID=1`.
* Liveness is asked of `/proc/<pid>`, never of `kill -0` (see the traps). Waiting is never done
  with `wait` on a process that may still be alive.

Artifacts per journey live in `target/e2e/runs/<journey>/`: `serial.log`, `disk.img` (kept on
failure or with `--keep`), `boot.fat`, `payload.img`, `freeldr.ini.used`, `qemu.cmd`,
`qemu.out`, `result.env`.

## Environment limits and traps (each one cost a cycle)

1. **No mtools, no root.** `mcopy`/`mdir`/`mformat` are absent and loop-mounting needs root, so
   FAT handling is `scripts/e2e/diskimg.py`. It writes 8.3 names only and refuses a name it would
   have to mangle: a mangled name would look like a filesystem bug.
2. **The boot sectors must be linked at 0x7C00, not at 0.** They mix position-independent code
   with absolute 16-bit references (`ljmp16 1FE0, cont`). Linked at 0, `dosmbr.S` produces
   `jmp 1FE0:0022` instead of `jmp 1FE0:7C22` and the machine hangs with no message at all. The
   toolchain now asserts the encoded bytes (`ea 22 7c`) so this cannot come back silently.
3. **The BPB must tell the truth about where the volume starts** (see the table note above).
   Getting it wrong is silent: the read lands in the MBR gap, `0000:7E00` stays zeroed, and the
   CPU executes zeros.
4. **A multi-sector VBR does not live in the next sector.** FreeLoader's `fat32.S` is 1024 bytes,
   and its boot sector reads the helper from absolute LBA `hidden + 14` into `0000:7E00`. The
   reference ESP has exactly that helper at its partition-relative sector 14 (the two builds
   differ by one jump displacement).
5. **FreeLoader classifies a volume by cluster count, not by the BPB's FAT32 fields.**
   `fat.c:FatDetermineFatType()` says `<4085 FAT12`, `<65525 FAT16`, else FAT32. A 32 MiB
   "FAT32" volume has ~16300 clusters, so FreeLoader reads it with FAT16 field offsets and
   cannot follow a file past its first cluster. The boot partition is therefore **FAT16**
   (~32 000 clusters at one sector per cluster), where the VBR's view and `fat.c`'s view agree.
6. **The reference image is not as healthy as the brief suggested.** `/var/tmp/libernt/ReactOS.img`
   does boot its FreeLoader — its ESP carries `fat32.S` code over a `mkfs.fat` BPB — but
   FreeLoader then *fails to load `rosload.exe`* off that volume, for reason 5: the volume has
   4095 clusters, so it is mounted as FAT16. The serial log ends in a drive-geometry loop. It is
   a boot-sector reference, not a working stage-2 reference.
7. **`BootType=BootSector` + `BootSectorFile` reads exactly 512 bytes** (`miscboot.c`: one
   `ArcRead` of 512, then an `0xAA55` check). It is the right instrument for "read a file from
   another partition and jump", and the wrong one for a multi-megabyte payload — journey 10 needs
   the Linux boot protocol or the NT path.
8. **A missing payload file is invisible on the serial port.** FreeLoader reports it with a VGA
   message box and no TRACE, so journey 02 asserts "the loader reached the payload volume, the
   marker never appeared, and the harness failed" with a short deadline instead of grepping for
   an error string. The mirrored case (a volume nothing can mount) is *not* a good substitute
   either: this build's ext driver hangs while probing 16 MiB of 0xFF.
9. **`kill -0` is unreliable from this shell** — it was observed reporting "no such process" for
   a live background child (a `sleep 3`), which makes a poll loop report a phantom early exit and
   then block forever in `wait`. Use `/proc/<pid>`, and never `wait` a process that might live.
10. **`local SECONDS=0` freezes bash's timer.** The first version of the timeout never fired; the
    harness now uses an absolute `date +%s` deadline.
11. **QEMU's `-serial file:` does not rate-limit.** A guest that loops writing to port 0x3F8
    produced 216 KB of NUL bytes in a few seconds. If a serial log is suspiciously large and
    binary, the guest is executing garbage rather than the loader; `-monitor unix:…` plus
    `info registers` / `xp` is what identified both the wrong link base and the hidden-sector
    bug.
12. **A payload is entered with DF set and interrupts disabled.** FreeLoader's own string
    operations leave the direction flag set, so a payload that starts with `lodsb` walks its
    message string *backwards* (`cld` first).  Interrupts must also stay off: the loader does not
    guarantee the BIOS interrupt vectors are live after its 32-bit stage hands control back, so an
    `sti` can take the first timer tick into a stale handler.  Both shaped
    `payloads/linux-probe-setup.S`.
13. **`SetupSectors=1` in a Linux payload kills the boot before the kernel is read.** `linuxboot.c`
    issues `ArcRead(file, setup+512, SetupSectorSize - 512)`; with one setup sector that is a
    **zero-byte read**, which walks FreeLoader's FAT driver into
    `ASSERT(LengthInCluster <= BytesPerCluster && LengthInCluster > 0)` at `fat.c:1278` -- VGA
    assertion, nothing on serial.  Real bzImages have several setup sectors, so nobody sees it.
    The probe uses two.
14. **The two-stage build puts rosload.exe at 0x200000 and relocates the Linux image to 0x100000**,
    so any payload above 1 MiB overwrites the loader that is loading it (see the journey 10 note).
15. **`pkill -f qemu` is not used anywhere.** The runbook records that a `-f` pattern matching the
    launcher's own command line kills the job; the harness kills by exact pid and, as a fallback,
    by the run-specific `file=<image>` string only.
16. **A `--boot-files` build can be older than the driver, and nothing else can tell.** `e2e_freeldr_has_f2fs`
    answers "does this loader contain the driver" — a build from two days earlier also contains `F2FS:`, so
    it passes, and the journeys then judge code that is no longer in the tree.  Measured 2026-10-27: against
    a **2026-10-25** loader, journeys **10 and 12 went red** (10 got as far as `calling BootLinuxKernel` and
    died in the old relocation; 12 *mounted* the volume and booted the payload that is supposed to be
    refused, because the build predates the feature-word check — `strings` confirms it contains **0**
    occurrences of `unsupported feature`, where the current source has one).  Both passed on a rebuild from
    the PR branch, so the run was a false failure, not a regression — but it read exactly like one.  The
    harness now compares the loader's mtime against the **commit** that last touched `contrib/freeldr-f2fs`
    (commit time survives a clone; a file mtime does not) and prints a warning, once per run and again in
    the summary, that a red journey there may be old code.  The general form of the lesson: *a test fixture
    that can be stale is a test fixture that will be stale*, and the harness has to say so rather than
    report a colour.

## What is *not* verified by this harness

* **The payloads are synthetic.** Eight journeys exercise the f2fs reader (09, 10, 11, 12, 13, 14, 15, 17),
  and what they establish is narrow and real: FreeLoader resolves a path on an f2fs volume, reads the whole
  file through the real ARC/`DEVVTBL` path, and enters it with the bytes intact — journey 10 at 13 MiB,
  which is past `i_addr`, past both direct node blocks and into the indirect level.  They do **not**
  establish that a real kernel boots from f2fs: every payload is a real-mode probe that prints and
  checksums itself (folded with its own load address, so two blocks trading places cannot pass), and none
  of them is `ntoskrnl.exe`, so "a kernel reaches its first output" remains unproven.
* **The volumes are made on the host, and never written.** Every fixture comes from `mkfs.f2fs` +
  `sload.f2fs` — journey 15 additionally from our own installer, which is that journey's point — so no
  journey reaches a volume that a Linux kernel has mounted and written, and, because the reader is read-only
  by construction, none of them writes anything.  A *dirty* volume **is** covered (journey 14 clears
  `CP_UMOUNT_FLAG` on both packs and recomputes their checksums, and the payload still boots), but a volume
  dirtied **by the loader itself** is not, because the loader cannot dirty one.
* **No real hardware.** Everything here is QEMU/SeaBIOS with KVM. The specific BIOS behaviour
  that shaped this harness (DL at VBR entry, `int 13h` LBA support) is SeaBIOS's, not a claim
  about a physical machine.
* **Which loader build is under test decides what can be asserted at all.** The suite runs against both a
  debug and a release FreeLoader, and the difference is a result rather than a detail: in release, `TRACE`,
  `ERR`, `WARN` and their level bits are compiled out (`debug.h` is one `#if DBG` block spanning its own
  lines), so a journey whose markers are TRACE lines cannot pass there however correct the driver is.  That
  is why journeys 12 and 13 were converted to the screen channel.  Counts for both builds are in "The
  release loader was silent" below; every count in this document is the last recorded run rather than a
  promise, and the harness prints its own.
* **gcc 14+ assembles `fat.S`/`fat32.S`/`dosmbr.S` without the ROS `native-obj2bin` step.**
  Byte-compatibility with what ROS's own build would produce is checked only where a reference
  exists: `dosmbr.bin` matches the reference MBR up to a redundant `ds:` prefix, and `fat32.bin`'s
  helper matches the reference's except one jump displacement.
* **No quarantine is in place** because no flake has been observed: journey 01 and 02 have each
  run green repeatedly, and the disk images are byte-identical across runs. If a journey ever
  flakes, the rule is a tracked reason in the journey file — never a bare skip.




### The upward relocation is unreachable in this loader (measured, not assumed)

I intended to force `reloc_up` with a crafted bzImage `pref_address` above the staging address.  That does
not work: **this loader never reads `pref_address`.**  `boot/freeldr/freeldr/linuxboot.c:284` chooses the
target as

```c
? (PVOID)LINUX_KERNEL_LOAD_ADDRESS /* == 0x100000 */   // LOAD_HIGH kernels
: (PVOID)0x10000);                                     // everything else
```

Both targets are *below* every possible staging address: the loader heap starts at 0x100000 and the staging
buffer is the first free run above rosload.exe (measured at 0x245000).  So `reloc_up` -- `target > source` --
cannot be reached through the boot flow at all, for either class of kernel.  The FIXME upstream carries on
that path is real, but it is dead code in this loader rather than a latent crash.

Consequences, stated plainly:

* **The upward case cannot be covered by a boot journey.**  Not for lack of a clever payload: the arithmetic
  rules it out until the loader honours an address above its own staging buffer.
* The shared-stub change therefore *anticipates* that fix rather than repairing a live bug.  It is kept
  because it costs nothing and becomes load-bearing the day `pref_address` support lands -- but it is not
  evidence of a fixed crash, and it must not be described as one.
* A test that does exercise it has to run the stub **directly**, outside the boot flow.  That is now done:
  `contrib/freeldr-f2fs/reloc-model/stub_emu_test.py` takes the stub's own bytes out of the built object and
  executes them under `unicorn` (a venv -- pip refuses system-wide installs on this host), in both
  directions, with overlapping ranges and the edge sizes, stopping at the `call ebp` that hands off to real
  mode.  Seven checks, including that the **direction flag is clear** at that hand-off, which nothing reading
  the assembly would have caught.

  It can fail, which was verified rather than assumed: inverting the direction branch (`ja` -> `jb`, opcode
  confirmed `72` in the object) makes the overlapping-upward case report a wrong copy at offset 0, and
  restoring it returns to 7/7.  Getting that far required fixing the test twice over -- it first used a
  pattern with period 256 and an overlap shift of 0x1000 (16 periods), so a corrupted copy produced
  byte-identical output and the suite passed with the branch inverted.  An aperiodic pattern fixed it.  A
  test that cannot fail is not evidence, and this one was exactly that for one iteration.





### The screen is now an assertion channel, not just a photograph

`screentext.py` reads the VGA text buffer through the QEMU monitor and decodes it, so a journey can assert on
what the console says exactly -- the same characters the BIOS wrote, no recognition step.  Journeys declare
`JOURNEY_EXPECT_SCREEN` (and `JOURNEY_FORBID_SCREEN`), matched like the serial markers.

With that, journeys **12** (the refusal) and **13** (bare mkfs) assert on the console and run in *both* builds:

  debug  : 10 passed, 0 pending, 0 failed
  release:  9 passed, 1 pending, 0 failed     (02 is the negative control; see below)

Three things this cost, all recorded because each will bite again:

* `pmemsave` cannot be used: HMP parses a command's numeric arguments as expressions, so
  `pmemsave 0xb8000 4000 /home/...` is 4000 *divided by* the path and is refused as `invalid char 'h' in
  expression`.  `xp /4000b 0xb8000` is the working form.
* the monitor **echoes the command with readline escapes** (`0x\x1b[K\x1b[D...xp`), so any parser that takes
  "tokens starting with 0x" will hit half an escape sequence and raise.  Strip ANSI first, then accept only a
  whole `0xNN`.  This was the silent failure that made the first attempt look like "no output at all".
* 0xB8000 reads but does not write through the monitor: it is the VGA device's memory, not RAM, so a self-test
  that writes cells and reads them back gets an empty screen.  The self-test uses the firmware's own output as
  the fixture instead.

A release build also cannot print a journey's `done` regex, so those runs end by timeout; when every screen
marker is present the harness now treats that as having reached the state rather than as a failure.  Journey
02 stays pending in release on purpose: it asserts that the *harness* goes red, and leaving it dependent on
the channel it is testing would be circular.

### What changed once the driver spoke on the screen, and what it measures

The driver now prints one `printf` line at mount (`printf` is `TuiPrintf`, outside the `#if DBG` block) and
puts a **refusal** in a `UiMessageBox`.  Both changes exist because a release loader otherwise had no way to
say anything; the modal specifically because FreeLoader's own "Linux kernel not found" box is still legible
when nothing else is.

Against a **release** build the suite now reports **7 passed, 0 pending, 3 failed**:

```
passed : 01-fat-payload-probe 09-f2fs-whole-file-payload 10-f2fs-happy-big-payload 11-f2fs-mixed-case-config
         14-f2fs-crashed-volume 15-f2fs-subdir-inline-data 17-f2fs-inline-data-payload
failed : 02-harness-detects-a-dead-payload 12-f2fs-unsupported-feature 13-f2fs-bare-mkfs
```

That is up from **1 passed** (only the FAT probe), because the journeys' prerequisite used to grep `F2FS:` --
a TRACE string -- and honestly concluded a working release loader had no driver.  They now use
`e2e_freeldr_has_f2fs`, which accepts the mount line too.

The three failures are exactly the journeys whose markers are TRACE lines, and they are **not** evidence that
f2fs misbehaves in release: two of the three (`12`, `13`) put their diagnostic in a modal box that was verified
by *looking at the screen*, not by grepping.  Asserting on those needs a screen-level oracle (the harness can
screendump, but nothing yet reads the text), which is why they are counted as failures rather than quietly
excluded.

Two defects that only the screenshots revealed, both fixed: the modal first rendered `f2fs: f2fs: unsupported
feature bits ...` because `diag` already carries the prefix, and the box is one line wide, so the trailing
advice is clipped (the bit pattern, which is the actionable part, is visible -- acceptable, and now known).
A third thing the screenshots showed: a modal makes the refusal **blocking**, so journey 12's "does not hang"
holds only because its `ERR` marker lets QEMU stop before the box appears -- in release that box waits for a
keypress.  That is the right behaviour for a user and a change to what the journey's name claims, so it is
recorded rather than papered over.

### The release loader was silent, and that is why the mount line exists

*Written in the past tense on purpose: this is the measurement that produced the `printf` mount line and the
refusal message box, and its numbers are the oldest in this document.  Reading it as a description of today
is exactly the mistake it exists to prevent.  Three different release measurements appear in this file; the
one that stands is quoted at the end of this section.*

A `CMAKE_BUILD_TYPE=Release` FreeLoader **does** build here.  The earlier failure
(`sdk/include/ndk/rtltypes.h:1412`, `expected specifier-qualifier-list before '('`) was build state, not
source: the exact command line re-run verbatim compiles cleanly, and resuming the build with `ninja` completes
it.  A syntax error cannot depend on `-O2`, which is what gave it away.

With a release binary in hand the marker question is answerable, and the answer was that **the loader is
silent**:

| | debug | release |
|---|---|---|
| `F2FS:` (the TRACE prefix) | 15 | **0** |
| `f2fs` (reader diagnostics) | 7 | 4 |
| `unsupported feature` | 1 | 1 |
| `case-folded` | yes | yes |

The reader's message *text* survives -- it is built by plain `snprintf` into `vol.diag`, not by a log
macro -- but nothing printed it.  `debug.h` is one `#if DBG ... #else ... #endif` spanning lines 41-132, so
`DbgPrint`, `ERR`, `WARN`, `TRACE` **and their level bits** are all compiled out.  The only channel outside
that block is `printf`, which `freeldr.h` maps to `TuiPrintf` -- the screen.

So in a release build a volume that f2fs **refused** produced no output at all, on any channel.  That is the
contract's "must never break silently" violated in the strongest available way, and it is the real content
of the mount-line question: not "add a friendly line", but "there is no way for this driver to tell a user
anything in a release loader".

What that did to the suite at the time, measured: journey **01 passed** (no f2fs involved) and the eight f2fs
journeys reported **pending**, because their prerequisite check grepped `F2FS:` -- a TRACE string -- and
honestly concluded the driver was absent.  Journey **02 failed**, because the negative control's markers were
TRACE lines too.  The suite correctly refused to pretend it had tested f2fs there.

**What was done about it.** Two changes, both in the glue and in the PR:

* `printf("f2fs: mounted device %lu, root ino %lu\n", ...)` at mount (`glue/f2fs.c:470`).  `printf` is
  `TuiPrintf`, so it lives outside the `#if DBG` block and works in release.
* `UiMessageBox("%s", diag)` on the refusal path (`glue/f2fs.c:457`).  A refusal is the one message a user
  cannot recover from without seeing it, and FreeLoader's own "Linux kernel not found" box stays legible
  when nothing else does.

The journeys' *prerequisite* had to change with it: grepping `F2FS:` was honest but answered the wrong
question, so `e2e_freeldr_has_f2fs` now also accepts the mount line.

Where that leaves the counts, quoted from "The screen is now an assertion channel" above: **debug 10 passed /
0 pending / 0 failed**, **release 9 passed / 1 pending / 0 failed**, journey 02 pending in release on purpose
(it asserts that the harness goes *red*, and making the negative control depend on the channel it is testing
would be circular).  Release went from **1 passed** here to **9**, and the intermediate **7 passed / 3 failed**
recorded in "What changed once the driver spoke on the screen" predates the screen-level oracle, which is what
converted journeys 12 and 13.

Both numbers were re-measured on 2026-10-27 by building **both** configurations from the PR branch and running
the whole suite against each -- `all` reports exactly those two lines.  The release binary was also asked
directly, because a count does not show *why* it can pass: `strings -a freeldr.sys | grep -c "F2FS:"` is
**0** (the TRACE channel really is compiled out) and `grep -c "f2fs: mounted"` is **1** (the `printf`
channel really is there).  That pair is the load-bearing measurement behind "9 in release", and it is cheap
enough for anyone doubting the number to repeat on any build.


