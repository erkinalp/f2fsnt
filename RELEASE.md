# f2fsnt 1.0.0 — release notes

Release date: 2026-10-31.  Licence: GPL-2.0-only (see `LICENSE` and `NOTICE`).

`f2fsnt` is an F2FS filesystem for Windows NT and ReactOS, written from scratch in Rust: a
platform-independent core, host tools, and a kernel driver.  This is the first release.  What follows is
what a user gets, how to check it, and what it does **not** do — the last part is deliberately longer
than the middle one.

## What ships

| path in `f2fsnt-1.0.0.tar.gz` | what it is |
| --- | --- |
| `bin/f2fsnt` | the host tool: `info`, `ls`, `cat`, `stat`, `xattr`, `check`, `repair`, `extract`, `install`, `corrupt`, `stage-boot`, `alias`, `version` |
| `bin/f2format` | the formatter (the same formatter the `f2fs-core` writer uses, without a volume open step) |
| `driver-i686/f2fs.sys` | the driver for 32-bit NT / ReactOS — the image the guest measurements were made with |
| `driver-x86_64/f2fs.sys` | the driver for 64-bit NT; links and passes the image checks, has never been loaded |
| `user-mode/uf2fs.dll` | the `fmifs` provider that gives ReactOS setup an F2FS `Format`/`Chkdsk` |
| `docs/` | the design and evidence documents, including `vm-evidence.md` (serial transcripts) |
| `STATUS.md` | the register: what works, what is broken, the measurement behind each claim |
| `CHANGELOG.md`, `RELEASE.md`, `README.md`, `LICENSE`, `NOTICE` | change history, these notes, the front page, licensing |
| `MANIFEST.txt`, `SHA256SUMS` | build provenance (version, commit, `git describe`, build time, rustc, targets, gate line, sizes) and checksums |

The tarball is a source-independent binary drop plus documentation.  It does **not** contain the
ReactOS/LiberNT medium: the patched setup wizard, the modified `hivesys.inf`, `txtsetup.sif` entries and
the remastered ISO are part of the LiberNT (DoorsOS) tree, not of this repository.
`docs/phase-e-medium.md` is the recipe for building that medium from these two artefacts.

## Targets built

| artefact | target | toolchain |
| --- | --- | --- |
| `bin/f2fsnt`, `bin/f2format` | `x86_64-unknown-linux-gnu` | stable rustc, `--release`, `lto = "thin"`, `codegen-units = 1`, `panic = "abort"` |
| `driver-i686/f2fs.sys` | `i686-pc-windows-gnu` | nightly rustc + `-Z build-std=core,alloc` with `compiler-builtins-mem` (the prebuilt `core` is `panic=unwind` and pulls a user-mode unwinder into a kernel image) |
| `driver-x86_64/f2fs.sys` | `x86_64-pc-windows-gnu` | the same |
| `user-mode/uf2fs.dll` | `i686-pc-windows-gnu` | stable rustc; a *user-mode* link, built from `nt-shim/` with its own workspace and its own linker wrapper |

Both driver images are checked by `scripts/check-driver-image.py`: native subsystem, `DriverEntry` as
the entry point, every import naming `ntoskrnl.exe`, no user-mode DLL anywhere in the import table, and
the `ntoskrnl` routines the crate declares all present.

## Rebuilding this release

```sh
./scripts/release.sh                     # → /media/BNG/relbuild/dist/f2fsnt-1.0.0{,.tar.gz}
OUT=/some/where ./scripts/release.sh     # a different output root
```

`scripts/release.sh` reads the version from `Cargo.toml`, runs the gate, builds both driver images and
`uf2fs.dll`, lays the tree out, and writes `SHA256SUMS`, `MANIFEST.txt` and the tarball.  It refuses to
publish a tarball whose gate did not pass.  `SKIP_GATE=1` exists for iterating on the packaging and is
not a release.

## Verifying it

```sh
./scripts/gate.sh
```

The gate is the arbiter and the same one the project has used for every commit.  It runs every test
suite and prints per-crate counts plus a total (a bare pass would hide a dropped suite), clippy, both
Windows cross-checks, the oracle cross-check against `f2fs-tools`, the differential `fsck.f2fs`
harness, the C boot-stage reader against the CLI on a real image, the two-reader cross-layer case test,
and it builds the x86-64 driver image and checks it.  The release for this artifact printed:

```
TOTAL=465 HOST=44 WINVOL=6 CLI=40 NT=158
GATE PASS
```

After unpacking, the binaries can be exercised without a VM:

```sh
./bin/f2fsnt version                       # f2fsnt 1.0.0
./bin/f2fsnt info <image>                  # superblock, layout, checkpoint
./bin/f2fsnt check <image>                 # read-only consistency audit
./bin/f2format --size=64M /tmp/new.img     # the minimum size the formatter accepts
```

`python3 scripts/check-driver-image.py driver-i686/f2fs.sys` is the image check the release build
already ran; it is worth re-running if a driver comes from anywhere else.

## Limits

Copied from [`STATUS.md`](STATUS.md), where each has the measurement behind it.  None of these is a
packaging detail; they are the state of the implementation.

- **No Windows kernel has ever loaded the driver.**  ReactOS 0.4.16 is the only NT-family kernel it has
  run on.  Windows 11 has not loaded it, and no Windows bring-up has been attempted beyond compiling and
  linking for the Microsoft ABI; `docs/windows11-bringup.md` is the checklist, not a result.  A kernel
  that could not be booted here is not a passing test.
- **`uf2fs.dll` has never been loaded by a real `fmifs.dll`.**  It is an `fmifs` provider now
  (`ProcCount=2`, `Format` writing volumes both checkers accept, `Chkdsk` reporting 0/1/2), but the
  measured ABI is Wine's, no drive letter was ever formatted through it, no raw volume (`\\.\X:`) was
  passed to it, and the `PROGRESS`/`TEXTOUTPUT` payload conventions are our reading of the header
  rather than a measurement.
- **A mapped inode's block is leaked on ReactOS 0.4.16.**  `DataSectionObject` can still be non-null at
  the last close (measured `section: live-at-close=1`), so the block — section pointers, FCB header,
  resource — is kept rather than freed under the memory manager; the trace says
  `section: leaked-block`.  Image sections work; they are not reclaimed.
- **The cache manager's fast-io read/write entries return FALSE.**  They are published because the
  kernel asserts they exist for a cached handle, but the cache is served by the IRP path
  (`CcCopyRead`); only that path is measured.  Raw writes purge the whole file, because partial-range
  `CcPurgeCacheSection` is a no-op on 0.4.16.
- **FAT32 staging is not implemented.**  `stage-boot` writes a FAT16 boot partition, which is what boots.
  `fat32.bin` in FreeLoader is a boot sector *plus* backup sector plus FSInfo; only the first sector was
  ever merged, which is why that fixture never reached the loader.
- **UEFI staging is not implemented.**  The FreeLoader tree carries `arch/uefi` for i386, amd64, arm64
  and riscv64, but this build is `ARCH=i386 SARCH=pc` and nothing sets the UEFI target property, so no
  `.efi` is produced.  The boot chain here is BIOS: MBR → FAT16 VBR → `freeldr.sys` → `rosload.exe`.
- **Hard links and renames have no guest boot behind them.**  Both are host- and oracle-tested (a hard
  link reproduces the shape `sload.f2fs` writes and `fsck.f2fs` accepts it; a rename moves a dentry and
  refuses an unrequested replacement), but no guest has run `ren` or `move`.  ReactOS 0.4.16's Win32
  rename goes through `IO_OPEN_TARGET_DIRECTORY`, which the create path does not consume, so `MoveFile`
  does not work on an F2FS volume there — the same `ren` fails on the guest's own FAT volume, which is
  how that was shown to be the OS's path and not this driver's.
- **Two caller-supplied pointers are read without an exception frame.**  `SET_SECURITY` reads the
  descriptor pointer with no `SEH` guard, and a directory-name pointer is checked for null and alignment
  but not validity ("bounded, not confirmed").  The IRP arrives in the caller's context, so both work;
  an aligned-but-unmapped pointer would still fault in kernel mode.
- **Roll-forward recovery is not implemented**: an in-place dentry whose node id the surviving
  checkpoint no longer maps is not reconciled.  A third level of indirect nodes is refused with a clear
  error rather than approximated, which puts that ceiling at 4 GiB.
- **`repair` cannot settle a counters disagreement.**  `check` reports `Error::NeedsRepair` when the
  checkpoint's counters disagree with the SIT, and `repair` treats every error from `check` as "cannot be
  checked".  The core can reconcile it (`Writer::open_with(repair = true)`); the CLI match is the part
  that was not changed, because no fixture produces the disagreement and a fix without a fixture would be
  unverifiable.  `Chkdsk /f` refuses those volumes for the same reason.
- **ACLs are preserved, not enforced.**  Both representations are written (F2FS's own POSIX ACL xattr and
  the NT security descriptor under `trusted.f2fsnt.security_descriptor`), but the driver does not read
  the POSIX ACL to answer a query, and nothing enforces a descriptor on create/read/write.  That is why
  the volume does **not** advertise `FILE_PERSISTENT_ACLS`, and a test asserts the flag is absent.
- **Special files are read, not created.**  Symlinks and FIFOs are decoded (four symlinks and a FIFO are
  in the oracle fixture); there is no writer-side creation and no reparse server.
- **Every file created through the driver carries a fixed mtime fourteen days early.**  The driver uses
  the core's `CREATE_TIMESTAMP` reproducibility constant instead of the caller's clock; changing it
  changes every created-image hash in the test suite, so it is a migration, not a patch.
- **Volume envelope:** minimum 64 MiB (the formatter refuses below it), maximum 16 TiB by construction,
  and acceptance verified from 64 MiB to 16 GiB — nothing near the 16 TiB ceiling has ever been
  formatted.
- **Encryption is not in this release.**  The F2FS encryption context is parked in a stash, not merged.
- **VSS shadow copies, the property page and the libparted plugin are design-only.**  They are described
  in `docs/roadmap.md` and deliberately not implemented: inventing an F2FS feature bit needs a stock tool
  to provably refuse the volume, and that has not been shown.
