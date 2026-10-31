# f2fsnt 1.0.1 — release notes

Release date: 2026-10-31.  Licence: GPL-2.0-only (see `LICENSE` and `NOTICE`).

`f2fsnt` is an F2FS filesystem for Windows NT and ReactOS, written from scratch in Rust: a
platform-independent core, host tools, and a kernel driver.  What follows is what a user gets, how to
check it, and what it does **not** do — the last part is deliberately longer than the middle one.

**1.0.1 exists because 1.0.0's provider could not load on the image it was built for.**  1.0.0 was tagged
and never released (nothing was pushed).  Its `uf2fs.dll` statically imported NT 6 entry points that
ReactOS 0.4.16 does not export, so the loader refused it — `Failed to snap kernel32.dll!CompareStringOrdinal`
— and the wizard showed "Entry Point Not Found".  This release ships a **ReactOS 0.4.16 variant** of the
provider, with its import descriptors renamed to three shims that ship beside it, and **keeps the plain
provider** for NT 6+ systems.  `f2fs.sys` is built from unchanged source -- the driver was not the defect --
though its file hash moves with the package version (1.0.1's i686 image is `c391a89f…`; 1.0.0's, the one the
medium booted, is `ea9d6fa2…`).  Rebuilding at either version reproduces that version's bytes exactly.

## What ships

| path in `f2fsnt-1.0.1.tar.gz` | what it is |
| --- | --- |
| `bin/f2fsnt` | the host tool: `info`, `ls`, `cat`, `stat`, `xattr`, `check`, `repair`, `extract`, `install`, `corrupt`, `stage-boot`, `alias`, `version` |
| `bin/f2format` | the formatter (the same formatter the `f2fs-core` writer uses, without a volume open step) |
| `driver-i686/f2fs.sys` | the driver for 32-bit NT / ReactOS — the image the guest measurements were made with |
| `driver-x86_64/f2fs.sys` | the driver for 64-bit NT; links and passes the image checks, has never been loaded |
| `user-mode/uf2fs.dll` | the `fmifs` provider for **NT 6+** — the plain build, which imports the real NT 6 DLLs and does not need the shims |
| `user-mode/reactos-0.4.16/` | the provider for a **ReactOS 0.4.16 medium**: `uf2fs.dll` with its import descriptors renamed, plus `k32f2fs.dll`, `wf2fs.dll`, `f2fsshim.dll` and a `README.md` saying where they go (all four DLLs into `system32/`) |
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
| `user-mode/reactos-0.4.16/uf2fs.dll` | `i686-pc-windows-gnu` | the same binary, with five import descriptors' names rewritten in place by `scripts/phase-e/pe-rename-imports.py` |
| `user-mode/reactos-0.4.16/{k32f2fs,wf2fs,f2fsshim}.dll` | `i686-pc-windows-gnu` | `i686-w64-mingw32-gcc -shared` against the `.def` files in `scripts/phase-e/` |

Both driver images are checked by `scripts/check-driver-image.py`: native subsystem, `DriverEntry` as
the entry point, every import naming `ntoskrnl.exe`, no user-mode DLL anywhere in the import table, and
the `ntoskrnl` routines the crate declares all present.

Both provider variants are checked by `scripts/pe-check-provider.py`, which parses the PE import and
export directories of the files that ship:

* the ReactOS 0.4.16 variant must import none of `kernel32.dll`, `ws2_32.dll`, `bcryptprimitives.dll` or
  `api-ms-win-core-*`, and every function it imports from a shim must be exported by that shim (the
  release prints the counts: 122 kernel32 names, 26 ws2 names, 3 apiset/bcrypt names, all covered);
* the plain variant must still import the real DLLs (`--plain`), so it cannot be silently replaced by the
  renamed one.

## Rebuilding this release

```sh
./scripts/release.sh                     # → /media/BNG/relbuild/dist/f2fsnt-1.0.1{,.tar.gz}
OUT=/some/where ./scripts/release.sh     # a different output root
```

`scripts/release.sh` reads the version from `Cargo.toml`, runs the gate, builds both driver images, both
provider variants and the three shims, checks the two providers, lays the tree out, and writes
`SHA256SUMS`, `MANIFEST.txt` and the tarball.  It refuses to publish a tarball whose gate did not pass or
whose provider check failed.  `SKIP_GATE=1` exists for iterating on the packaging and is not a release.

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
./bin/f2fsnt version                       # f2fsnt 1.0.1
./bin/f2fsnt info <image>                  # superblock, layout, checkpoint
./bin/f2fsnt check <image>                 # read-only consistency audit
./bin/f2format --size=64M /tmp/new.img     # the minimum size the formatter accepts
```

`python3 scripts/check-driver-image.py driver-i686/f2fs.sys` is the image check the release build
already ran; it is worth re-running if a driver comes from anywhere else.  The provider check is:

```sh
python3 scripts/pe-check-provider.py user-mode/uf2fs.dll --plain
python3 scripts/pe-check-provider.py user-mode/reactos-0.4.16/uf2fs.dll \
    --shim=k32f2fs.dll=user-mode/reactos-0.4.16/k32f2fs.dll \
    --shim=wf2fs.dll=user-mode/reactos-0.4.16/wf2fs.dll \
    --shim=f2fsshim.dll=user-mode/reactos-0.4.16/f2fsshim.dll
```

## Limits

Copied from [`STATUS.md`](STATUS.md), where each has the measurement behind it.  None of these is a
packaging detail; they are the state of the implementation.

- **No Windows kernel has ever loaded the driver.**  ReactOS 0.4.16 is the only NT-family kernel it has
  run on.  Windows 11 has not loaded it, and no Windows bring-up has been attempted beyond compiling and
  linking for the Microsoft ABI; `docs/windows11-bringup.md` is the checklist, not a result.  A kernel
  that could not be booted here is not a passing test.
- **The ReactOS 0.4.16 provider depends on four files beyond itself.**  The renamed `uf2fs.dll` is only
  loadable when `k32f2fs.dll`, `wf2fs.dll` and `f2fsshim.dll` are beside it in `system32/`; the plain
  `user-mode/uf2fs.dll` is the NT 6+ build and needs none of them.  The shims are the same mechanism the
  measurement medium used, not a portability layer, and `ProcessPrng` falls back to a PRNG (not a
  claimed CSPRNG) when advapi32's `SystemFunction036` is unavailable.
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
