# f2fsnt

**Where it stands today: [STATUS.md](STATUS.md)** -- what works, what does not, and the evidence for each.


An F2FS filesystem for Windows NT and ReactOS, written from scratch in
idiomatic Rust against the Linux reference implementation.

See `docs/vm-evidence.md` for the runtime transcript that backs the driver claims, `docs/nt-integration.md` for the driver, partition/volume and
ReactOS-`\WINDOWS` design, and `docs/verification.md` for what is verified and
what is not.  Licensing and attribution: see `NOTICE`.

## Crates

| Crate | Role |
| --- | --- |
| `f2fs-core` | the port itself: format, checksums, NAT/SIT/SSA, nodes, inodes, directories, file data. `no_std` + `alloc`, zero dependencies, `forbid(unsafe_code)`. |
| `f2fs-host` | host block devices: image files and raw volumes. |
| `f2fs-cli` | `f2fsnt` inspection tooling, and `f2format` for formatting. |
| `f2fs-nt` | the NT kernel driver: the dispatch table, the volume probe, the IRP device, and the layers that fill NT's information classes.  Compiles only for Windows targets; see the status below. |

## Verify it yourself

```sh
oracle/build-image.sh                              # mkfs.f2fs + sload.f2fs
CARGO_INCREMENTAL=0 cargo test -j 2 -p f2fs-core   # see the note below
CARGO_INCREMENTAL=0 cargo test -j 2 -p f2fs-host --test oracle
cargo clippy --workspace --all-targets             # the workspace denies these lints
cargo check --release -p f2fs-nt --target x86_64-pc-windows-msvc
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
linker segfaulting under memory pressure.  If `cargo test --workspace` hits the
compiler, run the crates individually as above -- that is what the numbers in the
status below were measured with.

## Status

**The core is complete for what it claims.**  Format, checksums, superblock,
checkpoint, NAT, SIT, SSA, nodes, inodes, dentries and file data, with both a
reader and a writer.  The writer formats, creates files and directories, unlinks,
rmdirs, renames (including across directories), truncates, writes extended
attributes and POSIX ACLs, and addresses files up to about 3.96 GiB through the
double-indirect node.  Every one of those operations is checked by `fsck.f2fs`
accepting the volume without repair, and by `dump.f2fs` decoding the result
independently.

**The NT side is not yet a working driver, and the table says exactly how far
it has got.**  What exists and is tested on Linux: the volume window, the status
mapping, the information classes, the query buffer protocol, the directory-record
chain, the volume-information facts, and the class dispatch -- generated from
ReactOS's headers rather than transcribed.

The `IRP` and `IO_STACK_LOCATION` structures are **measured, not remembered**:
`crates/f2fs-nt/src/irp.rs` holds them as byte arrays whose sizes, alignments and
field offsets were printed by mingw-w64's compiler against the WDK-compatible
`ddk/ntddk.h`, and a test asserts every number.  They are byte arrays with
accessors rather than `#[repr(C)]` field lists because the headers align
individual members -- `QueryFile.FileInformationClass` sits at 16, not 12 -- and
Rust aligns a whole structure rather than a member.

That made the handlers writable.  A volume can now be **mounted**: the
`IRP_MN_MOUNT_VOLUME` handler probes the offered device with the same recogniser the
oracle suite exercises, creates a volume device whose extension holds the volume's
state, and links it into the VPB the I/O manager already created.  Volume state and
per-file state give `IRP_MJ_CREATE` the two contexts it needs, and create now
unpacks the disposition the I/O manager packs into the top byte of
`Parameters.Create.Options`, validates it against ReactOS's own rules, resolves the
name, decides with the six-by-three disposition table, carries the action out
through `f2fs-core`'s writer, and fills the handle's context.  The two query majors
answer from the tested class dispatch, and `IRP_MN_VERIFY_VOLUME` compares the
superblock's UUID.

`majors.rs` calls **three majors `Implemented`** and file-system control
`Delegating`; the states and the installed handlers are checked against each other in
both directions, so neither can drift ahead of the other.

The behaviour lives in `perform.rs`, which contains no IRPs and is tested on a Linux
host against a volume formatted in memory: creating files and directories, replacing
a file, refusing to replace a directory, resolving names, and noticing a different
volume.

`IRP_MN_QUERY_DIRECTORY` lists a directory through the tested record builder and
buffer protocol, with the scan position kept on the **handle** -- without which a
caller's enumeration restarts and never ends.

What still does not exist: the data path (read, write, set-information, close and
the rest), and the attribute, share-access and security handling a real create
performs.  **Nothing has run on Windows** -- the driver is compile-verified in
release and no further.

**Nothing here has run on Windows.**  The NT crate is compile-verified against
`x86_64-pc-windows-msvc` **in release**, which is the only profile in which a
driver-shaped crate is meaningful: it is built with `panic = "abort"`, as
kernel-mode code must be, and cannot unwind.

`docs/verification.md` is the register: every claim above is either backed by a
test named there or listed as a boundary.
