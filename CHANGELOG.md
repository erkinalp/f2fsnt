# Changelog

Notable changes to `f2fsnt`, an F2FS implementation for Windows NT / ReactOS written from scratch in Rust.

The format is [Keep a Changelog 1.1.0](https://keepachangelog.com/en/1.1.0/) and the project follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).  Version 1.0.0 is the first release and 1.0.1
supersedes it before either was published, so no compatibility promise predates them.

Entries are grouped by capability, not by commit.  Every claim here is either recorded with its
measurement in [`STATUS.md`](STATUS.md) or backed by a commit that `git log` shows; the test totals are
from the gate run made for this release (`scripts/gate.sh`, which prints
`TOTAL=465 HOST=44 WINVOL=6 CLI=40 NT=158`: 202 in `f2fs-core`, 44 in `f2fs-host`, 6 in `f2fs-winvol`,
40 in `f2fs-cli`, 15 in `f2fs-install`, 158 in `f2fs-nt`).  What the release deliberately does **not**
claim is in [`RELEASE.md`](RELEASE.md) and the "Limits worth knowing" section of `STATUS.md`.

## [1.0.1] - 2026-10-31

**1.0.0 was tagged and never released.**  The medium built from it booted and the live session then could not
load the `uf2fs.dll` it shipped: the provider statically imported NT 6 entry points that ReactOS 0.4.16 does
not export, and the loader refused the image before any of its code ran --

```
(ntdll/ldr/ldrpe.c:1034) Failed to snap kernel32.dll!CompareStringOrdinal for uf2fs.dll
```

-- with the wizard showing an **"Entry Point Not Found"** MessageBox.  The imports were
`kernel32.dll!CompareStringOrdinal` (and twelve more NT 6 entry points), `ws2_32.dll!GetHostNameW`,
`api-ms-win-core-synch-l1-2-0.dll` (the wait/wake pair) and `bcryptprimitives.dll!ProcessPrng`.  Nothing was
pushed, so `v1.0.0` stays where it is and this release supersedes it.

`f2fs.sys` is built from **unchanged source** -- the defective artefact was the provider, not the driver -- and
both images still pass the same `check-driver-image.py` check with the same 47 `ntoskrnl` imports.  The driver's
*file* hash does move, because Cargo feeds the package version into Rust's `-C metadata`: the i686 image here is
`c391a89f…`, not 1.0.0's `ea9d6fa2…`.  That is measured rather than asserted -- rebuilding this tree with the
workspace version set back to 1.0.0 reproduces `ea9d6fa2…` byte for byte -- and the medium's boot evidence was
obtained with that 1.0.0 build.

### Added

- **`user-mode/reactos-0.4.16/`** -- the provider variant for a ReactOS 0.4.16 medium, built from this tree:
  the same `uf2fs.dll` with its import descriptors renamed in place (`kernel32.dll` and `KERNEL32.dll` ->
  `k32f2fs.dll`, `ws2_32.dll` -> `wf2fs.dll`, `api-ms-win-core-synch-l1-2-0.dll` and `bcryptprimitives.dll` ->
  `f2fsshim.dll`), plus the three shims: `k32f2fs.dll` (109 forwarders to `KERNEL32` and implementations of the
  13 NT 6 entry points), `wf2fs.dll` (25 forwarders to `WS2_32` and `GetHostNameW`) and `f2fsshim.dll`
  (`WaitOnAddress`/`WakeByAddressSingle`/`WakeByAddressAll` over an address-keyed event table, and
  `ProcessPrng` over advapi32's `SystemFunction036`).  A `README.md` in that directory says where the four files
  go (`system32/`), why they exist, and that NT 6+ systems keep the plain provider.
- **`scripts/pe-check-provider.py`** -- the check that makes this class of defect impossible to re-ship.  It
  parses the PE import **and** export directories of the artefacts: the 0.4.16 variant may import none of
  `kernel32.dll`, `ws2_32.dll`, `bcryptprimitives.dll` or `api-ms-win-core-*`, and every function it imports
  from a shim must be exported by that shim.  `--plain` asserts the other direction: the NT 6+ provider must
  still import the real DLLs, so the plain build cannot be silently replaced by the renamed one.
- **`docs/reactos-0.4.16-uf2fs.md`** -- the same explanation as a document, with the build commands.

### Changed

- **`scripts/release.sh` builds and checks both provider variants**: the plain DLL for NT 6+, the renamed DLL
  and its three shims for ReactOS 0.4.16, and it fails the release if either provider check fails.  The plain
  DLL is not replaced or renamed.
- The workspace version is `1.0.1` in `Cargo.toml` and both lockfiles; `f2fsnt version` and
  `f2format --version` print `1.0.1`.
- `RELEASE.md` and `README.md` describe the two variants and the new directory.

### Fixed

- **The ReactOS 0.4.16 provider now loads.**  The rename is the mechanism the measurement medium used
  (`docs/vm-evidence.md`, "the provider now LOADS and RUNS on the image"), not a new one; what is new is that
  the release builds it, ships it beside the plain DLL, and machine-checks the import and export tables before
  the tarball is written.

## [1.0.0] - 2026-10-31

First release: a complete F2FS format implementation with reader and writer, an NT kernel driver that
serves a real volume on ReactOS, an installer path that ends with a disk that boots the F2FS root by
itself, and the boot-stage F2FS reader contributed to FreeLoader.

### Added

- **Core on-disk format, read and write** (`f2fs-core`, `no_std` + `alloc`, zero dependencies,
  `forbid(unsafe_code)`): superblock, checkpoint (including both NAT and SIT journals), NAT, SIT, SSA,
  direct / single-indirect / double-indirect node addressing, inodes, dentries with case-folded lookup,
  inline and block-mapped file data, symlinks and special-file decoding, and F2FS's own checksum and
  bitmap conventions.  The writer formats, creates, mkdirs, writes, appends sparsely, truncates,
  unlinks, rmdirs, renames (including across directories), writes extended attributes and POSIX ACLs,
  and commits checkpoints.  Every image it produces is re-read by `fsck.f2fs` with no repair requested,
  and the same fields are decoded independently by `dump.f2fs` in the oracle suite.
- **Volume envelope enforced where the reference tools put it**: a 64 MiB minimum (below it the
  formatter refuses rather than emitting a volume `sload.f2fs` rejects), a 16 TiB ceiling (F2FS's own
  4-byte block address) checked in 64-bit arithmetic, acceptance verified from 64 MiB to 16 GiB where
  the geometry is identical to `mkfs.f2fs`, and a per-file address space of 3.938 TiB that `read`,
  `write`, `truncate` and `unlink` all share.
- **A formatter** (`f2format`, and the `f2fs-core` formatter below it): capacity-derived NAT/SSA
  sizing, derived checkpoint version bitmaps, and the ability to open and write a volume made by
  `mkfs.f2fs` by replaying the checkpoint journals that tool leaves behind.
- **The NT kernel driver** (`f2fs.sys`, `crates/f2fs-nt`): 17 documented major functions with 16
  handlers installed — 14 `Implemented`, 2 `Delegating`, 1 `Scaffold` — and a test that asserts the
  documented state and the installed handlers correspond in **both** directions, so neither can drift
  ahead of the other.  `IRP` and `IO_STACK_LOCATION` are measured byte arrays whose sizes, alignments
  and field offsets come from compiling the WDK-compatible headers, with a test per number.  The
  driver loads on ReactOS, registers with `IoRegisterFileSystem`, mounts a real `mkfs.f2fs` image,
  enumerates directories through `IRP_MN_QUERY_DIRECTORY` (patterns, `FindFirstFile`/`FindNextFile`,
  the caller's single-entry flag, and `FileName = NULL` meaning "no filter"), reads and writes file
  data, deletes by name, reports free space from `FileFsFullSizeInformation`, and checkpoints the
  volume at shutdown.
- **Cache manager, sections and locks**: `CcInitializeCacheMap` on every handle of a file with
  content (with the four cache callbacks taking the header's paging resource), cached reads through
  `CcCopyRead`, a whole-file purge after a raw write so the cache cannot serve a page older than the
  volume, the flush chain (`CcFlushCache` then the commit) on cleanup, write-through and shutdown, and
  a live-stream registry the shutdown flush walks.  Both data sections and **image sections**
  (`SEC_IMAGE`) are measured: a copied PE maps and its view starts with `MZ`.  `IRP_MJ_LOCK_CONTROL`
  reaches `FsRtlProcessFileLock` with one `FILE_LOCK` per inode, and a guest stage proves an
  independent process is refused `ERROR_LOCK_VIOLATION` over a locked range and allowed after unlock.
- **ACLs, extended attributes and security requests**: a DACL set writes `system.posix_acl_access`
  in F2FS's own format *and* stores the descriptor under `trusted.f2fsnt.security_descriptor`, with
  every ACE naming a renamed owner or group rewritten so a descriptor never references a trustee it
  does not declare.  `IRP_MJ_QUERY_SECURITY` / `IRP_MJ_SET_SECURITY` ask the kernel through
  `SeAccessCheck` with the mask the request names.  The volume deliberately does **not** advertise
  `FILE_PERSISTENT_ACLS`, and a test asserts its absence, because enforcement outside those two majors
  is not implemented.
- **The installer** (`f2fsnt install`, `f2fs-install`): a payload-shaped install that lays out,
  formats, populates and verifies a bootable volume without touching a device, with the layout
  planning tested separately from the writer.
- **`f2fsnt stage-boot`**: writes the MBR, a FAT16 boot partition with the loader files and a
  generated `freeldr.ini`, a merged VBR, and the F2FS partition onto a disk image, then **reads
  everything back** and names any wrong field.  Thirteen host tests hold its rules (translated BPB
  geometry, hidden sectors, the merge shape, `rosload.exe` as second stage), and
  `scripts/one-disk-boot-fixture.sh` wraps it.
- **`f2fsnt alias`**: adds a hard link, which is how a case-sensitive F2FS tree is given the
  `SYSTEM`/`system` pair the loader and the kernel each ask for.
- **The F2FS-capable FreeLoader contribution** (`contrib/freeldr-f2fs/`): the boot-stage reader in C,
  submitted as LiberNT/LiberNT PR #103, with a host harness that cross-checks it against the CLI on
  the same volume (63 checks, 21 files byte-compared), a relocation model with a negative control, a
  two-reader cross-layer case test in the gate, and harness journeys 09, 10, 11, 12, 13, 14, 15 and 17
  all passing (10 passed, 0 pending) when rebuilt from the contribution branch.  This is the piece that
  lets FreeLoader read a `\ReactOS` tree from F2FS.
- **Phase E, measured end to end** — a ReactOS live medium installs **into an F2FS root** and the disk
  it leaves behind **boots that root by itself**:
  - **E1, the live install**: the driver loads in the live session from the hive's `Services\f2fs`
    entry (`Start=1`, `Type=2`, `Group = "Boot File System"`), the wizard formats the destination with
    F2FS through `uf2fs.dll`'s fmifs provider, mounts it, copies the system (1,230–1,232 creates;
    `system32` 830 entries) and shuts the volume down cleanly.  The driver-side work this needed here:
    `FSCTL_LOCK_VOLUME` / `UNLOCK_VOLUME` / `DISMOUNT_VOLUME` now succeed, and a security **query**
    with a SACL-bearing mask no longer fails with `STATUS_PRIVILEGE_NOT_HELD` — it retries with
    `ACCESS_SYSTEM_SECURITY` struck, as FAT and NTFS do, instead of refusing.
  - **E2, transactions**: a write-back session publishes when it reaches its budget — 4 MiB of
    appended blocks or half the main area, whichever is smaller — consulted only *between* requests, so
    a request is the transactional unit.  Measured by killing the guest mid-copy: the published tree
    (830 entries under `system32`) survives with `fsck.f2fs` clean, where the same abort used to leave
    an empty root.
  - **E3, bootloader staging**: the boot chain lives on a 16 MiB FAT16 partition whose BPB carries the
    geometry the BIOS actually uses for CHS calls (`16/63` below about 504 MiB, `255/63` above), with
    `dosmbr.bin` written before the partition table, the VBR merged as `[0,3)` + `[0x3E,512)` over the
    partition's own BPB, hidden sectors set to the partition start, and `Options=FASTDETECT` because
    the kernel's tokens are bare.  One disk boots the F2FS root with nothing attached.
  - **E4, unattended seeds**: `BootPartitionSize = <MiB>` in `[Unattend]` makes the installer create
    the FAT boot partition *and* the F2FS root on a bare disk, mark the FAT one active, format it,
    stage the chain and install — one unattended run, no host step.  Measured: 1,230 files installed,
    clean shutdown, and a disk that boots with no medium attached (4,207 serial lines, `ARC Paths: …
    partition(2) \ReactOS\`, `f2fs.sys registered`, `Session 0 is ready to go`) and shows a ReactOS
    desktop.

### Changed

- The workspace version is `1.0.0`, and every crate now takes it from `[workspace.package]`
  (`f2fs-install` used to hardcode its own), so `f2fsnt version` and `f2format --version` cannot
  disagree with the manifests.
- `scripts/gate.sh` is the arbiter for this release as it was for every commit: per-crate counts and a
  total, clippy, both Windows cross-checks, the oracle differential against `fsck.f2fs`, the boot-stage
  reader, the cross-layer case test, and both driver images.
- Tree hygiene: the early-recon `dump_sit` / `dump_ssa` notes, two empty redirection accidents (`9`,
  `block_count`), a leftover QEMU monitor socket and a QEMU error log are no longer in the tree;
  `*.sock`, `qemu-*.out` and a local `dist/` are ignored so the same leftovers cannot come back.

### Fixed

- The wizard-side defects that Phase E had to clear are fixed in the LiberNT/DoorsOS setup tree, not in
  this repository: the disk page drawing its list before the partitions existed, the formatter name
  (`FAT`, not `FAT16`), `SetActivePartition` returning before it wrote the flag,
  `FindSupportedSystemPartition` preferring the install partition on a same-disk split, the FAT BPB
  carrying the surface geometry, and the MBR CHS triples carrying it too.  Each is recorded with its
  measurement in `STATUS.md` and `docs/vm-evidence.md` ("Substage E4"); `f2fsnt stage-boot` implements
  the same rules on the host side so they can be checked without a VM.
- Driver defects found and fixed over the bring-up rounds are recorded one by one in `STATUS.md`
  ("What was broken, and what is left"), each with the guest failure that found it and the measurement
  that closed it.  Nothing was reverted for this release.

[1.0.0]: https://github.com/erkinalp/f2fsnt/releases/tag/v1.0.0
