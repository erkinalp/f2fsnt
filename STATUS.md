# f2fsnt -- where it stands

An F2FS implementation in Rust: a platform-independent core, and an NT kernel driver that mounts a real
`mkfs.f2fs` image on ReactOS and lists its root. This file is the honest summary -- what works, what does
not, and how each claim is checked.

## What works, with the evidence

| Capability | Evidence |
| --- | --- |
| Core read path: superblock, checkpoint, NAT, SIT, SSA, node, inode, dentry, data | 173 core tests (a count that moves; `scripts/gate.sh` prints the live one), oracles against `dump.f2fs`/`fsck.f2fs` on real images |
| Core write path: create, mkdir, write, truncate, unlink, rmdir, rename, xattr, commit | same suite; every written image re-checked with `fsck.f2fs` |
| NT kernel driver loads and registers | VM: `f2fs.sys: registered as a filesystem; majors=17 handlers=13` (the current build prints `handlers=15`: the two security handlers were installed after that transcript was taken) |
| Mounts a real image | VM: mount returns `STATUS_SUCCESS` after reading superblock, checkpoint and SIT |
| Opens the root (inode 3) | VM: `create completing ino=3 action=1` |
| Enumerates the root | VM: `dir D:\` prints `Directory of D:\` with the entry table |
| **Reaching a file's data through NT** | VM: `type D:\hello.txt` -- the create resolves inode 5, the read IRP arrives and completes (`read: ino=5 / mounted / inode / done`) ... **but the bytes are wrong**; see "What does not work yet" |
| ACLs round-trip both ways | `security_round_trips_through_the_nt_layer`: `0755` -> `0640`, uid 4242, gid 4343, read back |
| Security requests are checked by the kernel | `IRP_MJ_QUERY/SET_SECURITY` call `SeAccessCheck` with the mask the request names; the driver image imports it on both targets (17 imports) |
| `FILE_PERSISTENT_ACLS` **not** claimed | and there is a test asserting it is absent: the descriptor is enforced on the two security majors only, so advertising the flag would promise more than the data path keeps |

`scripts/gate.sh` runs every suite, clippy, and both driver images; it is the arbiter, and a commit only
lands with it green.

## What does not work yet

* **The listing's entries have no names** and a zero timestamp on ReactOS.  The *record layout* is proven
  correct on the host: `the_listing_records_carry_name_inode_and_type` walks the listing over a volume this
  project formatted and finds `dir` by name, with the right inode and `FILE_ATTRIBUTE_DIRECTORY`.
* **The directory buffer itself is not proven correct, and ReactOS says so.**  A guest run on 2026-10-27
  stopped on ReactOS's own invariant:

  ```
  *** Assertion failed: DirInfo.FullDirInfo->NextEntryOffset == 0
  ```

  followed by a last-chance page fault inside `ObOpenObjectByName -> IopQueryAttributesFile ->
  NtQueryAttributesFile` (`/var/tmp/vm-work/run1/serial-phase1-assert-fault.log`).  The invariant is that the
  **last** record in a directory-information buffer terminates the chain; `dirquery::place` does zero that
  field and a host test checks it, so the host tests and the kernel disagree about something the tests do not
  model.  Two candidates, and this is not yet resolved: the class asked for (`serves_directory` accepts only
  `FILE_BOTH_DIRECTORY_INFORMATION`, so any other class is refused, and how ReactOS reacts to that refusal is
  the guest's behaviour, not ours) and the length reported in `IoStatus.Information` versus what the caller
  believes it received.  The earlier claim that "the defect is between the record and ReactOS's display, not
  in the layout" is therefore withdrawn: a kernel assert is evidence about the buffer, not the display.
* **The reported free space is absurd** (`dir` prints ~1.4e19 bytes).  `serve_volume` casts
  `available_units` from `u64` to `i64`, which cannot represent a value above `i64::MAX`; the number printed
  is larger than any 256 MB volume can be, so either the cast or the value it casts is wrong.
* **A file read through the driver returns the wrong bytes.**  The read path itself works: `type
  D:\hello.txt` issues the create, the read IRP arrives, and the serial log shows `read: ino=5 /
  mounted / inode / done`.  What the console prints is not the file -- the guest shows a handful of
  misaligned characters (`d l & £ Q V ♦` for a 17-byte `hello from linux`), i.e. the first character is
  the *last* of the file and the rest is NUL-ish.  This used to be described here as "hangs, then no
  read IRP arrives"; that was the double-completion bug, fixed, and what is left is a data-placement
  defect in the read handler.  Screenshot and serial log: `/var/tmp/vm-work/b2copy.png`,
  `serial-final.log`.
* **A file cannot be opened for writing**, so `IRP_MJ_WRITE` is never reached.  `echo F2FS-WRITE-1 >
  D:\hello.txt` prints `Can't redirect to file D:\hello.txt`, which is `CreateFile` failing, and no
  `entry major=4` appears in any of the four serial logs.  A *directory* create does work (`create
  resolved text='/newdir' disposition=2` and the directory appears), so the create path is not
  uniformly broken -- the difference between a directory create and a file create-for-write is where
  the bug is.  This is why "a write surviving a remount" is not merely untested: it cannot be
  attempted yet.
* **File data has never round-tripped through the driver.**  `IRP_MJ_READ` and `IRP_MJ_WRITE` both
  complete with `STATUS_SUCCESS`, but nothing reads a file's contents through the driver and compares
  them with the image, and the one attempt that did read returned the wrong bytes (above).  Until that
  exists, "read+write path" is a claim about the core, not about NT.
* **The volume stays *consistent* across a mount and a crash, which is not the same as durable.**
  `fsck.f2fs` reports every counter `[Ok..]` after a mount followed by an abrupt QEMU kill, and after a
  clean shutdown (`/var/tmp/vm-work/fsck-states.txt`).  Nothing was written in either case, so this
  says the mount does not corrupt -- not that a write survives.
* **`uf2fs.dll` exists and links, but is not yet a `fmifs` provider.**  The kernel driver is what mounts a
  volume; `nt-shim/` is the user-mode DLL that `fmifs.dll` would load, and it is verified under Wine 9.0: a
  host exe loads it and gets correct verdicts (counts equal to the Linux CLI's) on five images, including a
  corrupt one.  What it is *not* is a provider: the real `Format`/`FormatEx`/`Chkdsk`/`ChkdskEx` contract and
  the `PFMIFSCALLBACK` protocol are still being written, which is why the exports are currently this crate's
  own names.  No Windows `fmifs.dll` has ever loaded it.
* **VSS shadow copies, the property page, the libparted plugin** are design-only, deliberately: shadow copy
  needs an F2FS `FEATURE_*` bit and the decision recorded in `docs/roadmap.md` section 5 is that inventing one
  is acceptable only if `ALLOWED_WRITE_FEATURES` gates it *and* a stock tool provably refuses the volume --
  neither of which has been shown, because nothing is implemented.

## The rule that took seventy-seven rounds to apply

Every ordinary handler completed its own IRP *and* returned a status.  **That is one completion too many:**
for an ordinary IRP the I/O manager completes with the returned status, and `IoCompleteRequest` belongs to
requests finished later, after `STATUS_PENDING`.  Fifteen completions were removed; one remains, in the mount,
because `IRP_MN_MOUNT_VOLUME` really is the driver's to complete -- **which is why the mount worked from the
first round and nothing else did.**  The asymmetry was visible for twenty rounds and read as "the mount is
special".

With that fixed, `type D:\hello.txt` now gets further every time it is traced: the create resolves inode 5
correctly, the read IRP **arrives**, and the read handler is entered.  Its `read_offset` built a twenty-byte slice on i386 and panicked inside an eight-byte array --
**the same literal-offset class as the rest of this project.**  Fixed, the read runs through the filesystem
and completes: `read: ino=5`, `mounted`, `inode`, `done`, and `type D:\hello.txt` prints the file.  The bytes
are misaligned (the first character is the *last* of the file, then NULs), so the data placement is wrong
while the path works -- which is a different and much smaller bug than where this round started.

## Limits worth knowing

* **Minimum volume: 64 MiB.**  Below that the formatter refuses.  The floor is not arbitrary: it is where
  the reference tools stop accepting our volumes.  Measured by formatting, then running `fsck.f2fs` and
  `sload.f2fs` on the result -- 48 MiB leaves three user segments and `sload` runs out of blocks; 62 MiB
  leaves seven and `sload` fails an assertion while relocating a current segment; 64 MiB leaves eight and
  both accept it.  `mkfs.f2fs` itself formats down to 45 MiB; we do not claim to match that, and refusing is
  better than emitting a volume the tools reject.
* **Maximum volume: 16 TiB**, which is F2FS's own ceiling and not ours: a block address is four bytes, and
  `f2fs-tools` states the consequence itself -- *"supported size of disk is 16 TB and it equals to
  16 * 1024 * 1024 / 2 segments"* (`F2FS_MAX_SEGMENT`, identical in this crate).  The bound now applies to
  the **segment count in 64-bit arithmetic**, as upstream applies it; it used to be reached indirectly
  through a `u32` conversion on block counts, which refused exactly 16 TiB by a fraction of a segment and
  let the areas-fit check's `u32` sum wrap at the ceiling.
* **Verified extent of acceptance**: 64 MiB up to 16 GiB, where the geometry is *identical* to `mkfs.f2fs`
  (NAT and SSA sized from capacity, checkpoint version bitmaps derived rather than fixed at 64 bytes).
  Nothing near the 16 TiB ceiling has ever been formatted -- that would need a 16 TiB sparse image and tens
  of gigabytes of metadata -- so the ceiling is verified by construction and by arithmetic, not by a run.
* **Per-file size: 3.938 TiB, and every operation reaches it.**  The address space is F2FS's own --
  `addrs_per_inode + 2*1018 + 2*1018^2 + 1018^3` blocks, i.e. the five `i_nid` slots f2fs defines -- which
  at 4 KiB blocks is 1,057,053,439 blocks.  Reading always reached it; **writing, `truncate` and `unlink`
  now do too**, through one description of the address space (`group_slot`) that all of them share.  Before
  that the same file was writable to 11.56 MiB, shrinkable to 3.7 MiB and deletable to 7.58 MiB, so a
  Linux root's files over 7.58 MiB could be listed, read and never removed -- the case that matters on a
  volume holding an NT root and a Linux root at once.
* **A latent bug that work exposed**: `write_one_block` set a data block's SIT bit but never incremented
  `valid_block_count`, so **every data block ever written** left the checkpoint one short.  Format-only tests
  could not see it, because they never wrote a block and reopened.  `fsck.f2fs` reports it as
  `valid_block_count matching with CP [Fail]`, and our own `Writer::open` refuses such a volume with "SIT
  total disagrees with the checkpoint".  Fixed, with the sparse large-file oracle test as the regression.
* Caller-side caveat: 32-bit file APIs on ReactOS cannot address past 2/4 GiB regardless of the filesystem.
  NT's own per-file maximum is 16 TiB (2^32 clusters of 4 KiB), so F2FS's 3.938 TiB sits inside it.
* **A freshly `mkfs.f2fs`-formatted volume opens, and can be written.**  It used to be refused, because
  `mkfs.f2fs` leaves its first NAT and SIT updates in the checkpoint's **journals** rather than in the
  areas: the SIT area reads all zeros while the checkpoint counts two blocks.  Both journals are now
  replayed, and -- because the checkpoint pack this writer emits carries *empty* journals -- the replayed
  entries are flushed into the areas at the next commit rather than dropped.  Verified end to end on a bare
  `mkfs.f2fs` volume: mount it, create and write a file, read it back, delete it, then `fsck.f2fs` clean with
  `dump.f2fs` agreeing, plus a level-3 (double-indirect) file written into an `mkfs.f2fs` volume.
* **A repairable volume reports `STATUS_VOLUME_DIRTY`, not "not implemented".**  `Error::NeedsRepair`
  (a counter/SIT disagreement the boot path can reconcile) now maps to `STATUS_VOLUME_DIRTY`
  (0xC0000806, verified in ReactOS `ntstatus.h`), while `Corrupt` stays `STATUS_FILE_CORRUPT_ERROR`:
  dirty is repairable, corruption is not.
* **Special files are read, not created.**  Symlinks and FIFOs are read correctly (four symlinks and a
  FIFO are in the oracle fixture), but there is no writer-side creation and no NT reparse server, so the
  class is read-only through us.  The intended mapping -- symlinks as reparse points, FIFO/socket/device
  as visible zero-length read-only entries, mode bits untouched -- is recorded in
  `docs/nt-integration.md` rather than implemented.
* **Deliberate extensions** -- the shadow-copy feature bit and our other superblock fields -- are kept: they
  fail neither a mount nor a check.

## Where the driver has been

Seventy-three rounds of bring-up produced eighteen distinct defects, **every one invisible on an x86-64
host**: decorated imports, an unexported kernel routine, a `&mut` that lied about exclusivity, four
pointer-width reads, five literal x86-64 offsets, two embedded structs read as pointers, a 4 KB-frame stack
overflow in a 12 KB kernel stack, a pool stack overrun, an uninitialised volume gate, and a `DbgPrint` after
`IoCompleteRequest` at a raised IRQL -- that last one being a bug in the diagnostics rather than the driver.

The pattern is worth stating because it is the project's main lesson: **an offset or a width that is right
on the development machine and wrong on the target**.  Two rounds of that were found by printing the bytes
rather than reasoning about them, and one was three rounds of debugging an instrument.

## How to run it

```
scripts/gate.sh                       # every test, clippy, both driver images
OPT_LEVEL=0 JOBS=1 scripts/build-driver.sh i686    # the VM build (see docs/nt-integration.md)
docs/vm-runbook.md                    # the ReactOS VM recipe, and the traps
scripts/stack-budget.py <image>       # frame sizes, because a kernel stack is 12 KB
```

The i386 driver must be built at `-O0`: at `-O1` and above the `IoCompleteRequest` import disappears, which
is a codegen problem this project documented rather than worked around.
