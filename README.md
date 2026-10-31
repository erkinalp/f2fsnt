# f2fsnt

**Where it stands today: [STATUS.md](STATUS.md)** -- what works, what does not, and the evidence for each.


An F2FS filesystem for Windows NT and ReactOS, written from scratch in
idiomatic Rust against the Linux reference implementation.

See `docs/vm-evidence.md` for the runtime transcript that backs the driver claims, `docs/windows11-bringup.md`
for the checklist to get the driver loaded on Windows at all (it has never been), `docs/rosautotest-plan.md`
for which of LiberNT's existing file tests can be pointed at this driver, `docs/nt-integration.md` for the driver, partition/volume and
ReactOS-`\WINDOWS` design, and `docs/verification.md` for what is verified and
what is not.  Licensing and attribution: see `NOTICE`.

## Crates

| Crate | Role |
| --- | --- |
| `f2fs-core` | the port itself: format, checksums, NAT/SIT/SSA, nodes, inodes, directories, file data. `no_std` + `alloc`, zero dependencies, `forbid(unsafe_code)`. |
| `f2fs-host` | host block devices: image files and raw volumes. |
| `f2fs-cli` | `f2fsnt` inspection tooling, and `f2format` for formatting. |
| `f2fs-nt` | the NT kernel driver: the dispatch table, the volume probe, the IRP device, and the layers that fill NT's information classes.  Compiles only for Windows targets. |
| `nt-shim/` | **not a workspace member** — its own workspace, because the main one carries the driver's kernel link flags for the same target.  The user-mode `uf2fs.dll` that `fmifs.dll` loads, with no checking logic of its own: it calls `f2fs-cli`'s. |

`contrib/freeldr-f2fs/` is the boot-stage F2FS reader for FreeLoader (BIOS installs), submitted as
`LiberNT/LiberNT` PR #103; `docs/freeldr-f2fs.md` is its design, `contrib/freeldr-f2fs/*/README.md` the
evidence, and `scripts/e2e/` the QEMU harness that boots real volumes to prove it.

## Verify it yourself

```sh
./scripts/gate.sh          # the arbiter: every suite, clippy, both Windows cross-checks, the
                           # oracle cross-check, and the differential harness against fsck.f2fs
```

It prints per-crate counts and a total rather than a bare pass, because an earlier version summed
"test result: ok" lines and silently lost a suite — once hiding a failure, once dropping a suite
entirely.  Individual pieces, if you want to watch one:

```sh
oracle/build-image.sh                              # mkfs.f2fs + sload.f2fs
CARGO_INCREMENTAL=0 cargo test -j 2 -p f2fs-core   # the oracle suite (SKIPs, loudly, without tools)
cargo clippy --workspace --all-targets
```

The oracle suite compares every superblock and checkpoint field against
`dump.f2fs`, compares every path, type, size, symlink target and byte of a 27 MB
fixture tree against an image built by the official f2fs-tools, and requires
`fsck.f2fs` to accept every volume this writer produces without repairing
anything.  It **skips** -- printing SKIP -- rather than passing when the images
or the tools are absent.

Two environment notes, because both cost real time to rediscover:
`CARGO_INCREMENTAL=0` is required (`cargo test` otherwise aborts *inside rustc*
on some paths, and the abort reads like a compile failure), and `-j 2` avoids the
linker segfaulting under memory pressure.  The i386 driver image is built and checked by
`scripts/build-driver.sh i686` rather than by the gate: it needs nightly and `-Z build-std`, because
the prebuilt `core` carries `panic=unwind` and the unwinder lives in a user-mode DLL.

The end-to-end boot harness is documented in `docs/e2e-boot.md` and needs a FreeLoader build:

```sh
scripts/e2e/f2fs-boot.sh all --boot-files <dir with FREELDR.SYS and ROSLOAD.EXE>
```

It will tell you if that build is older than the driver sources, because judging a stale build is how
it once reported two false failures.

## Release build

`scripts/release.sh` produces the release tree and tarball, and it will not produce one whose gate did not
pass:

```sh
./scripts/release.sh                    # -> /media/BNG/relbuild/dist/f2fsnt-<version>{,.tar.gz}
OUT=/some/where ./scripts/release.sh    # a different output root
```

It reads the version from `Cargo.toml`, runs `scripts/gate.sh`, builds the host CLI, both kernel images
through `scripts/build-driver.sh`, and both provider variants (plus the three shims) from `nt-shim/` and
`scripts/phase-e/`, then lays them out as

```
f2fsnt-<version>/
  bin/f2fsnt
  bin/f2format
  driver-i686/f2fs.sys
  driver-x86_64/f2fs.sys
  user-mode/uf2fs.dll                        (the NT 6+ provider)
  user-mode/reactos-0.4.16/uf2fs.dll         (the ReactOS 0.4.16 provider, import names renamed)
  user-mode/reactos-0.4.16/k32f2fs.dll
  user-mode/reactos-0.4.16/wf2fs.dll
  user-mode/reactos-0.4.16/f2fsshim.dll
  user-mode/reactos-0.4.16/README.md
  docs/  README.md  STATUS.md  CHANGELOG.md  RELEASE.md  LICENSE  NOTICE
  SHA256SUMS  MANIFEST.txt
```

Two provider variants ship on purpose: the plain `user-mode/uf2fs.dll` is the NT 6+ build and does not
depend on the shims, while the `reactos-0.4.16/` directory carries the same provider with its import
descriptors renamed plus the three shims that image needs.  `scripts/pe-check-provider.py` checks both (it
parses the PE import and export tables) and the release fails if either is wrong.

The tarball is written beside the tree.  `MANIFEST.txt` records the version, the commit and `git describe`, the
build date and timezone, the rustc version, the target list, the gate summary line and every artifact's
size.  The gate is where a release *starts* rather than ends: nothing is published from a run that did not
print `GATE PASS`, and the notes quote that run's totals.

What ships, which targets are built, how to verify the result, and -- more importantly -- what it
deliberately does not do: [RELEASE.md](RELEASE.md).

## Status

**The core is complete for what it claims.**  Format, checksums, superblock,
checkpoint, NAT, SIT, SSA, nodes, inodes, dentries and file data, with both a
reader and a writer.  The writer formats, creates files and directories, unlinks,
rmdirs, renames (including across directories), truncates, writes extended
attributes and POSIX ACLs, and addresses files up to about 3.96 GiB through the
double-indirect node.  Every one of those operations is checked by `fsck.f2fs`
accepting the volume without repair, and by `dump.f2fs` decoding the result
independently.

**The NT side is a working driver on ReactOS, and the table in [STATUS.md](STATUS.md) says exactly how
far.**  It loads, registers, mounts a real `mkfs.f2fs` image, lists directories (with `dir`, `FindFirstFile`
and pattern filters), reads and writes files -- a written file's bytes are read back by the host byte for
byte after a clean shutdown and a reboot -- deletes by name, keeps the file position across sequential reads
and seeks, reports a sane free-space figure, and answers security requests by asking the kernel.
`docs/vm-evidence.md` is the transcript, and it is a transcript rather than a summary on purpose.

What is *not* claimed: that it works on Windows.  ReactOS is the NT-family kernel it has run on, and no
Windows kernel has loaded it.  `STATUS.md` also lists what is fixed but not yet confirmed on a guest, and
what is open -- read it as the register, not this paragraph.

The `IRP` and `IO_STACK_LOCATION` structures are **measured, not remembered**:
`crates/f2fs-nt/src/irp.rs` holds them as byte arrays whose sizes, alignments and
field offsets were printed by mingw-w64's compiler against the WDK-compatible
`ddk/ntddk.h`, and a test asserts every number.  They are byte arrays with
accessors rather than `#[repr(C)]` field lists because the headers align
individual members -- `QueryFile.FileInformationClass` sits at 16, not 12 -- and
Rust aligns a whole structure rather than a member.

`majors.rs` documents **17 majors: 14 `Implemented`, 2 `Delegating`, 1 `Scaffold`**, with 16 handlers
installed; the documented states and the installed handlers are checked against each other in both
directions, so neither can drift ahead of the other.  A test asserts the volume does **not** advertise
`FILE_PERSISTENT_ACLS`, because the security descriptor is enforced on the two security majors only and
the flag is Windows' promise that it is enforced on files.

The behaviour lives in `perform.rs`, which contains no IRPs and is tested on a Linux host against a
volume formatted in memory: creating files and directories, replacing a file, refusing to replace a
directory, resolving names, noticing a different volume, and the two durability policies
(`WriteMode::WriteThrough`, the default, and `WriteMode::WriteBack`, which is implemented and tested but
not selectable -- see `docs/roadmap.md` for why that is deliberate).

`IRP_MN_QUERY_DIRECTORY` lists a directory through the tested record builder and
buffer protocol, with the scan position kept on the **handle** -- without which a
caller's enumeration restarts and never ends.

Both driver images link: x86-64 through the gate (47 `ntoskrnl` imports, `DRIVER IMAGE OK`), and i386
through `OPT_LEVEL=0 scripts/build-driver.sh i686` (1,270,471 bytes, `machine=0x14c`, `subsystem=1`, the
same 47 imports -- `-O0` because above `-O1` the optimiser drops `IoCompleteRequest`).  What remains unverified on the NT side is **a write surviving a remount**.

"Nothing has run on Windows" is still true, and it is the one sentence here that has survived every
revision: the driver runs on ReactOS, and the x86-64 image is also compile-verified and linked in release
for the Microsoft ABI -- the only profile in which a driver-shaped crate is meaningful, since it is built
with `panic = "abort"` as kernel-mode code must be and cannot unwind.  A kernel that no one here can boot
is not a passing test, whatever the linker says.

`docs/verification.md` is the register: every claim above is either backed by a
test named there or listed as a boundary.
