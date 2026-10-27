# What is left, and in what order

The driver is the hard part and it is not finished; everything below it is userland, and most of it is
much smaller than it looks from the outside.  This is the dependency order, with what each piece is
verified *against* -- because every part of this project has been checked against a reference tool,
and a piece without a reference oracle is a piece that will be wrong in a way nobody notices.

## 1. The driver: what is actually left

*Corrected 2026-10-27 (twice: the i386 codegen was ungated until then).  This table previously listed four things as **missing** that had been implemented for
some time -- `Writer::write_at`, and the write, set-information, cleanup, flush and security handlers.  The
plan was the last thing anyone read and the first thing to go out of date, which is the worst possible order.*

| | state | verified by |
| --- | --- | --- |
| `Writer::write_at` | **present** (`mutate.rs:1548`) | the installer's populate writes real files, and `--verify` compares the whole tree against the source |
| `IRP_MJ_WRITE` (`dispatch.rs:558`), `SET_INFORMATION` (`:497`) | **implemented**; moving to write-back (below) | the ops-layer tests in `majors.rs` (5) |
| `IRP_MJ_CLEANUP` (`:416`), `FLUSH_BUFFERS` (`:465`) | **implemented** | ops-layer tests |
| `IRP_MJ_QUERY/SET_SECURITY` (`:709`, `:648`) | **implemented** | `acl.rs`/`ntsec.rs` round-trip tests |
| i386 vs x86-64 codegen | **both checked** | `scripts/gate.sh` compiles `f2fs-nt` for `i686-pc-windows-gnu` (the ReactOS i386 configuration) and `x86_64-pc-windows-msvc` |

One thing worth knowing about the flush: **`write` commits per call** (`perform.rs:476`), so a write is
durable without waiting for a flush, and `IRP_MJ_FLUSH_BUFFERS` only pushes the device's own write cache out
(`perform.rs:566`).  That satisfies the durability requirement, but it is a different design from the one this
document originally asked for ("a flush must be a `Writer::commit`"), and the cost is a checkpoint per write
-- correct and slow, where a write-back design would be fast and complicated.  Recording it as a choice
rather than letting the next reader assume a bug.

### Write-back: the decision, and why it is a refactor rather than a flag

Chosen over commit-per-write (2026-10-27).  `perform::write` today opens a `Writer`, writes, and commits
(`perform.rs:474-476`), so every `IRP_MJ_WRITE` costs a checkpoint.  Correct, and slow in a way that will
show up the moment anything copies a tree through the driver.

It cannot be fixed by deleting the `commit()`.  A `Writer` reads the checkpoint when it opens, and F2FS
appends to log segments: a second `Writer` opened later has no idea the first one's log entries exist, and
would checkpoint a state that silently omits them.  So the writer has to **outlive a single IRP** and be owned
by the volume:

* `VolumeContext` (in `context.rs`) holds `Writer<'static>` alongside the mount.  `'static` is legitimate here
  because the driver's `BlockDevice` is a wrapper over `real_device: *mut c_void` (`mount.rs:64`) with no
  borrow of its own -- the lifetime is the `&'d dyn BlockDevice` parameter, not the data.
* `perform::write` takes `&mut` on it under the existing `gate::enter()`, which already serialises every
  request on the volume.  No new locking.
* `perform::flush` commits, then pushes the device cache out (`perform.rs:566`) -- the order matters: the
  checkpoint has to be durable before the cache is flushed, or the flush acknowledges blocks the checkpoint
  does not reference.
* `IRP_MJ_CLEANUP` commits when the last handle closes, and unmount commits as it already does.
* Everything still opens the volume read-only on a dirty volume, so the write-back state never outlives a
  mount.

### Write-back, attempts 2 and 3: each one found a prerequisite

**Attempt 2** (after `Writer::view()` landed): wire the view into `perform::read` and let `write` keep the
writer across IRPs.  It compiles, and four tests fail -- `read_back` cannot find what was just written.

**The cause is not yet isolated, and my first guess was wrong in a useful way.**  I wrote here that the view
reads through the checkpoint's SIT, so log blocks would not be marked valid.  That is false: `F2fs` never
consults a SIT at all.  `Sit::load` appears only in `mutate.rs`, where the *writer* uses it; the read path walks
`i_addr` and reads the block directly.  So the missing-SIT theory cannot explain the failure, and the next
attempt should start from the actual behaviour rather than from it.

What is known: `mount_with_nat` re-reads the checkpoint and takes the caller's NAT, the NAT has the entry (the
`a_view_sees_a_write_that_a_fresh_mount_cannot` test proves `view()` works at the core level), and yet the
driver-level read does not see the data.  The difference between those two paths is the next thing to measure
-- the core test passes with the same writer and the same device, so the fault is in how `perform::read`
obtains or uses the view, not in the view itself.

What survives from the attempt: nothing in the driver (reverted to the last green commit), and the knowledge
that this is three core features deep rather than one driver change.  What already survives from the earlier
work: `Writer::view()` and `F2fs::mount_with_nat`, which attempt 4 will need unchanged.

### Write-back, attempt 1: the write path is the easy half

The first attempt did exactly what the design says -- one writer in the device extension, `write` stopping at
`write_at`, `flush` committing then flushing the device -- and **three tests failed immediately**, which is
what they were for:

```
perform::tests::writing_a_file_round_trips_and_extends          FAILED
perform::tests::setting_the_end_of_file_shrinks_and_extends     FAILED
perform::tests::a_write_survives_a_clean_shutdown               FAILED
```

The reason is not a bug in the change but a consequence of it: `perform::read` mounts a **fresh** `F2fs` from
the checkpoint on every call (`Mount::open`), so once writes stop being checkpointed, a read cannot see them.
Write-back is therefore not "stop committing" -- it is **read-your-own-writes**, and that means the read path
has to consult the same writer: `read` takes the state, not the context, and asks the live `F2fs` when one is
open.

That is the next step, and it is a bigger one than the write path alone: every read site (the query handlers,
the directory enumeration, the `read` the tests use) has to go through the state.  The change was reverted to
the last green commit rather than left half-applied, which is the rule this project follows for rewrites --
and the three ordering tests that caught it are now permanent.

Durability policy (the part left to me): NT's semantics are that a write is durable when
`FlushFileBuffers` returns, not when `WriteFile` does, so write-back is what the platform actually asks for.
The tests to write first, because they are the ones that fail loudly if the ordering is wrong: write, flush,
**remount**, read back; write, cleanup, remount, read back; and write, crash without a flush, remount, and
require the volume to be *consistent* (not necessarily to have the data).

What is genuinely unverified on the NT side is a **write recorded in the VM**: `vm-evidence.md` covers the
driver loading, registering and mounting a volume, not a write surviving a remount.  That is the next piece of
evidence to collect, and it needs no new code.

## 2. `uf2fs.dll`: the formatter *and* the checker

This is the shape NT actually uses, and it is worth stating because it is not obvious from outside:
**there is no separate formatter or checker program**.  `fmifs.dll` loads a provider DLL by name and
decides what it is by its exports --

```c
/* ReactOS dll/win32/fmifs/init.c */
if (GetProcAddress(hMod, "ChkdskEx"))   ...   /* a checker */
if (GetProcAddress(hMod, "FormatEx"))   ...   /* a formatter */
```

-- so **one `uf2fs.dll` exporting `FormatEx` and `ChkdskEx`** is the formatter, the checker, and the
thing `format`, `chkdsk` and Disk Management all reach.  That is one DLL, not three products.

**`FormatEx`** reuses `f2fs-core::format`, which already exists and is oracle-tested against
`mkfs.f2fs` and `dump.f2fs` on every run.  The interesting part is the **parameter set**, and it is
worth being exact because "cluster size" is the control a FAT or NTFS user looks for first and F2FS has
three different answers to the question behind it.

* **The allocation unit is not a parameter.**  F2FS allocates in 4 KiB blocks, and `mkfs.f2fs` has no
  option that changes it -- the flag list is label, UUID, overprovision, reserved, features, zoned,
  multi-device, and `-s`.  So the control is greyed out with that reason, not remapped to something
  that only looks equivalent.
* **The layout knob that *is* analogous is `-s`, "segments per section".**  A section is `-s` segments
  of 2 MiB, so raising it trades locality of allocation against flexibility -- the same trade a cluster
  size makes, in the units the filesystem actually has.  It should be offered **as itself**, labelled
  segments-per-section, with the resulting section size shown.  `f2fs-core` cannot set it today: the
  superblock has `segs_per_sec` and `format` hardcodes it to 1, which is a small gap to close.
* **The erase block enters as information and as a constraint, not as a setting.**  What the OS
  actually exposes is the **discard granularity** (`/sys/block/*/queue/discard_granularity`, 4096 on
  this machine) rather than a NAND erase size, and that is the closest honest proxy.  It needs no
  control because **2 MiB is a multiple of every sane erase size**, so a segment is erase-aligned by
  construction -- the dialog should *show* the relationship ("2 MiB segment = 512 x 4 KiB erase
  units") rather than offer to change it.  The one case where geometry genuinely constrains the
  format is a **zoned block device** (`mkfs.f2fs -m`), where the segment size must equal the zone
  size; that is where validation belongs.

So: greyed out with a reason, `-s` offered honestly, geometry reported and validated where it can
actually conflict.  Note also that the *kernel* rediscovers the discard geometry at mount time, so
none of this is a promise the on-disk format has to keep.

### What of `uf2fs.dll` is verifiable here (measured 2026-10-27)

A DLL **builds**: `i686-w64-mingw32-gcc -shared` produces a working 84 KB DLL from this tree, so the wrapper is
not blocked on a toolchain.  It is blocked on a **runner**: there is no `wine`, no `wine64` and no `wine-stable`
on this host, and installing one needs a package manager this session does not have.

So the position is: the **logic** is verifiable and is verified -- `f2fsnt fsck`, `f2fsnt repair` and the
differential harness all run natively -- and the **shim** that `fmifs.dll` would call is buildable but not
exercisable.  Per the objective's own rule ("only as far as is verifiable here"), the shim is not written yet.
When a runner exists, it is a thin export of two functions over the CLI's entry points, and the value of
writing it before then would be the appearance of a capability rather than the capability.

**`ChkdskEx`** is the piece that does not exist at all: `f2fs-core` refuses a corrupt volume on mount,
but there is no repair path.  The specification is `fsck.f2fs` itself -- its source is in `recon/fsck.c`
-- and the verification is **differential**: corrupt an image N ways, and require our verdict and
`fsck.f2fs`'s to agree on each.  That harness is the deliverable as much as the code is.

## 3. Partition manager integration

On NT this is the *same* DLL: Disk Management and `format` go through `fmifs`, so `uf2fs.dll` is what
makes F2FS appear as a formatable filesystem there.  On the Linux side it is a **libparted filesystem
plugin** (`PedFileSystemOps`: probe, create, check, label), which is a small C shim over the same
`f2fs-core` entry points -- and it must present the same parameter set, for the same reason.

## 4. Security and group policy

The mapping exists and is oracle-tested: `acl.rs`/`ntsec.rs` round-trip **NT security descriptors and
POSIX ACLs both ways**, which is the substance of "group policy" for a filesystem -- who may read,
write and delete, and inheritance of that.  What is missing is the *driver* half:
`IRP_MJ_QUERY_SECURITY`/`SET_SECURITY` using the kernel's `SeAccessCheck`, and only then can the volume
advertise `FILE_PERSISTENT_ACLS`.  It is deliberately *not* advertised today, because the attribute is
how an application discovers the capability.

**Remote** splits, and the split is worth naming: remote *policy*, management and auditing are ours;
remote *file access* is an RDBSS redirector, which is a different driver model and out of scope here.

## 5. Shadow copy over checkpoints

F2FS is a **log-structured** filesystem: a write never edits a block, it appends to a current segment
(`mutate.rs` says so in its own words, and its allocation is append-only).  That gives a snapshot
something btrfs has to implement and F2FS gets for free -- **the data blocks are already
copy-on-write**, because the old ones are never touched again.  A snapshot is therefore not a copy of
the volume; it is a **root, plus the promise that the things that root points at are not reclaimed.**

The **root** is the checkpoint, and the alternation problem is real but cheap to solve: a checkpoint is
two 4 KiB blocks, so the snapshot keeps its own copy of the pair rather than trying to pin one of the
filesystem's.  What is *not* cheap, and is the part that makes this a real design rather than a
pseudo-filesystem, is the metadata that F2FS **does** update in place:

* **the NAT is updated in place.** A node's block address is rewritten in its NAT block, so an old
  mapping is destroyed by the next write to it.  A snapshot needs a **shadow NAT**: copy-on-write of
  the NAT blocks the live tree changes, and nothing else.
* **the SIT is updated in place** for the same reason -- the valid-block bitmap of a segment is
  rewritten as blocks are added and invalidated -- so a snapshot needs a **shadow SIT**.
* **the SSA need not be shadowed**: it is written when a block is allocated and describes that block
  for a segment's lifetime, and a pinned segment is never reused.
* **the data segments must be pinned**: GC relocates live blocks out of a segment and then frees it,
  and that relocation destroys the snapshot's data.  Pinning is the whole safety property.

None of that is exotic: the NAT entry is four bytes and the SIT entry is a handful, so a shadow of only
the blocks the live tree touches is small -- which is the reason this is worth doing instead of the
full-copy provider an earlier version of this document proposed.  F2FS also already has the concept at
file granularity (`F2FS_IOC_SET_PIN_FILE`/`GET_PIN_FILE` in `linux/f2fs.h`), so pinned things being
exempt from relocation is native behaviour, not something invented here.

**The honest cost is compatibility, and it is the whole cost.**  A pinned segment looks *free* to any
other F2FS implementation: `fsck.f2fs` would "repair" it and the Linux kernel would reuse it, either
of which destroys the snapshot.  So this needs a **`FEATURE_*` bit**, and the rule that a volume with
it is only safe under a driver that understands it -- which is exactly the discipline
`ALLOWED_WRITE_FEATURES` already enforces, refusing to write a feature bit whose code does not exist.
An alternative that avoids the new bit is to hold the pinning outside the volume, but it has to be
durable across a crash, which puts it back on disk.

Verified the same way as everything else: mount the snapshot, and require `fsck.f2fs` and `dump.f2fs`
to agree with it -- for a shadow-copied volume, that is the difference between a snapshot and a
plausible-looking corruption.

## 6. Shell and tool UI

Explorer needs **no namespace extension**: with the driver mounted as a drive, Explorer works through
it, which is the whole point of writing an FSD.  What is worth adding is a **property page**
(`IShellPropSheetExt`) showing what is F2FS-specific -- segment and checkpoint state, atime mode,
feature flags -- and a `dumpe2fs`-style **viewer** built on `f2fs-core`, which is small because
`f2fs-host` can already open an image read-only.

## What is not planned

- **compression and encryption** (F2FS feature flags exist; the core does not implement them);
- **multi-device volumes** (a feature of the on-disk format this project does not claim);
- **remote file access** (an RDBSS redirector), as above;
- **a cluster size**, because F2FS does not have one.
