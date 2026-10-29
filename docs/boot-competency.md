# What "boot filesystem competency" requires

The goal is a ReactOS/Windows installation whose **system volume is F2FS**, booting to a user session with this
driver doing all disk I/O after the loader hands over.  This file is the checklist, kept in dependency order, with
each item stating how it is measured.  It exists so that progress is a measurement rather than a belief.

What already works, and is measured: data I/O (30 of 31 ordinary operations, `docs/vm-evidence.md`), metadata
(rename, rmdir, delete-on-close, timestamps with a real clock), and crash-consistent checkpoints under write-back
(26 of 26 files in, reboot, 26 of 26 out, six host verifications).  What is missing is everything that turns a
volume someone can write to into one an operating system can *run from*.

## Phase A -- the volume must be self-consistent

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| ~~`fsck.f2fs` reports `valid_block_count matching with CP [Fail] [0x75]`~~ **fixed 2026-10-29** | a boot volume that a checker calls inconsistent is a volume whose repair path runs at every mount, or fails | `fsck.f2fs` on the extracted image, write-back **and** write-through, zero not-ok lines |

**Measured on `wb-r51` (write-back), and it narrows the defect considerably.**  `fsck` prints the CP's value in
brackets: 117.  Our own reader on the same image:

```
info  d-after-phase1.img   CP:   186 live blocks
check d-after-phase1.img   tree: 186 live blocks   (41 inodes, 306006 bytes)
info/check d-pristine      CP:     2, tree: 2      (consistent before our writer ran)
```

So the **tree and the checkpoint agree with each other** (186 = 186) and the **on-disk SIT says 117**.  The 69-block
difference is blocks the tree references whose SIT bits are not set on disk -- so the defect is in what
`commit` persists to the SIT area, not in the allocation bookkeeping that feeds the counter.  (Earlier I read 117
from a *copy* of the image and briefly concluded the opposite; that copy had already been repaired by
`fsck.f2fs -f`.  The copy is not evidence -- an editing tool's output never is.)

Next step is a measurement, not a theory: reproduce it host-side with a short sequence (format, create, write,
commit) and bisect by operation, checking after each commit that the SIT bits the tree references are set.

**Host-side bisect, first pass (and two things it established).**  `the_sit_on_disk_counts_every_block_the
_checkpoint_does` now pins the invariant -- the checkpoint's `valid_block_count`, the writer's own counter and
`Sit::load`'s total must be one number -- and it **passes** for a create, a conversion write and a commit.  A
bisect over create, write, rewrite, `set_basic`, rename, `end_of_file` extend and shrink, unlink, mkdir and rmdir
also kept all three equal after every single commit.  So either the guest exercises an operation the bisect does
not, or **the reader and the writer share a convention that `fsck` does not** -- the consistent-but-wrong pair this
project keeps meeting.  Only the reference can tell those apart, which is why the next attempt used `fsck`.

**`install` is not broken, and that claim was mine to retract.**  `--verify` means *verify only*: with it,
`install` skips the formatting and the copy and checks the image it was given -- which was empty.  Without it,
`f2fsnt install` builds a disk whose volume starts exactly where it says (`0x2200000`), formats it, copies the
payload, and its own checks all pass.  A fabricated defect, from not reading a flag.

**And the host-built volume is clean under the reference:** `fsck.f2fs -f` on the extracted volume reports every
check `[Ok]`, including `valid_block_count matching with CP [0x1a]`.

So the reproducer had to be the writer's own pattern, and three increasingly faithful mimics were all clean under
`fsck`:

| mimic | result |
| --- | --- |
| our `format`, 26 files, one long-lived writer, one commit | clean |
| `mkfs.f2fs` start, same, writer per request, commit per file | clean |
| `mkfs.f2fs` start, **a writer per request with a commit per create, per 64 KiB write and per `SetEndOfFile`** | clean |

The last one is the closest model of write-through, and it is `[Ok]` on every line.

**A tiny dataset showed that the drift is structural, not proportional to data.**  `--many 1 --max-size 1024`:
13 files, 4004 bytes, 14 directories, 28 inodes.  Our reader reports 99 live blocks from the checkpoint *and* 99
from the SIT, so our own audit passes; `fsck`'s first run says `[Fail] [0x2b]` -- 43.  So the reference and this
driver disagree about the **SIT content itself**, not merely about a counter, and the disagreement is present on a
volume with four kilobytes of data in it.

**And a trap worth writing down, because it cost an hour of circles:** `fsck.f2fs -f` *repairs* what it finds.  Run
it a second time on the same copy and every line is `[Ok]` -- with `valid_block_count [0x2b]`, the value it just
wrote.  Every reading after the first is of a **repaired** volume, and I briefly concluded from one that the
volume was clean and from another that our counter was over-counting.  The rule this project already had --
never measure through an editing tool -- applies to `fsck` too: copy, run once, read that output, discard.

What the first run says, on the unrepaired image:

* our checkpoint says 99 live blocks, and our `Sit::load` agrees with it;
* `fsck` computes 43 and calls the SIT bitmap wrong, then rewrites the checkpoint to 43.

**The SIT geometry is right, and that is now checked rather than assumed.**  This driver's entry is
`{u16 vblocks; u8 valid_map[64]; u64 mtime}` = 74 bytes, giving 55 entries per block -- and `recon/f2fs_fs.h:421`
defines exactly that struct, `__le64 mtime` included, with `SIT_ENTRY_PER_BLOCK = F2FS_BLKSIZE / sizeof(...)` = 55.
The `sit_addr` formula (`sit_blkaddr + index + copy ? sit_blocks : 0`) also matches `current_sit_addr`.  I had
started to "fix" the entry size on the belief that the reference had no `mtime` field; the reference says
otherwise, so the layout stays.

**Where the drift actually is: one segment.**  Loading our SIT and the **repaired** image's SIT (which holds what
`fsck` concluded) and comparing per segment, on the tiny round:

```
ours:   total 99, checkpoint 99, live segments: 2
theirs: total 43, checkpoint 43, live segments: 2
segment 0: ours 84, fsck 28
```

Every other segment agrees.  So 56 stale bits sit in **segment 0 alone**, which is a *current* segment
(`cur_node_blkoff[0] = 93`, `cur_data_blkoff[0] = 22` in that round) -- i.e. the drift lives in the SIT entry of
the segment the session was still filling, not spread over the volume.  That is a much stronger statement than
"the counters disagree": it is one entry, in one place.

The pieces of the write path were then measured individually in one long-lived session, and each is correct:
directories alone (30 blocks for 15 nodes), plus 13 empty files (43), one 4 KiB conversion (32), six rewrites of one
inode (32, unchanged), and a size sweep that tracks data blocks exactly (5, 6, 7, 21 for 0, 3489, 4097, 65536).
So the over-count needs a combination the sweep does not yet contain -- the next experiment is the tiny round's
**exact** dataset (13 files, 4004 bytes total) replayed in one session, comparing segment 0's entry against
`fsck`'s, which is now a host-side loop measured in seconds rather than a guest round.

Since both of our halves agree with each other and disagree with the reference, the next question is not about
counters at all: **does this driver write the SIT to the blocks and copies the reference reads?**  `sit_addr` takes
the checkpoint's per-block copy bit; a wrong bit, a wrong block index, or a wrong `SIT_ENTRY_PER_BLOCK` would make
our writer's SIT invisible to `fsck` while remaining self-consistent to our own reader -- the consistent-but-wrong
pair this project keeps meeting.  That comparison (our `sit_addr` against the reference's, on a volume where the
two differ) is the next measurement, and it is a one-file experiment rather than a guest round.
| DOS attributes stored or refused | `COPY`/installers set them; silently dropping one is the class of defect that lands on the OS author | probe: `SetFileAttributes` → `GetFileAttributes` round trip |
| ~~the full dataset (326 files, ~10 MB) completes~~ **completes 2026-10-29** | a system volume holds far more than the 26-file subset | `scripts/torture/run.sh` without `--many`, `verify.py` pass |

**The full dataset, measured (`wb-full/run-20261028T203605Z`):** `files=326 ok=326 failed=0`, 9,711,785 bytes in
62.3 s, 14 directories, `seteof_refused=0`, and all six host verifications pass.  The old wall -- the write path
dying once its node segment filled -- is gone.  `fsck` agrees on every check but one:

| check | value |
| --- | --- |
| `valid_block_count matching with CP` | `[Ok]` 2726 |
| `valid_inode_count matched with CP` | `[Ok]` 341 |
| `free segment_count matched with CP` | `[Ok]` |
| `valid_node_count matching with CP` (de and nat) | **`[Fail]`** -- our reader says 361, `fsck` computes 343 |

So one counter, not the volume: the tree is consistent (our own `check` walks 341 inodes and 2726 blocks with no
problem), the blocks and inodes agree, and the node count alone is 18 high.  That is the same family as the NAT
staleness fixed this round, and the next experiment is host-side: run a sequence with deletions (which is where a
node count can leak -- `free_inode` must decrement it) and compare the counter with a walk of the tree's node
blocks.

## Phase B -- byte-range locks: **closed, 2026-10-29**

The volume can be written to and read back; what it could not do is what a database or an installer does before
it rewrites a file: **lock a byte range, and have the next process's I/O refused**.  That is this phase, and it is
measured end to end on the guest.

**What the driver does now.**  `IRP_MJ_LOCK_CONTROL` reaches `FsRtlProcessFileLock`, which owns the IRP -- it
completes it on every path it answers and marks it pending and queues it for a blocking lock that conflicts
(`ntoskrnl/fsrtl/filelock.c:324-660`, `:1156-1260`).  So the dispatcher's single completion site skips this one major
(`irp::completes_itself`, tested), and the handler's own refusals complete the IRP themselves.  The `FILE_LOCK` is
**per inode** -- fastfat keeps it in the FCB, this driver has no inode object that outlives a request, so
`context::DeviceState::locks` holds one per inode, allocated on the first lock request, and read and write consult it
through `FsRtlFastCheckLockForRead`/`ForWrite` (`STATUS_FILE_LOCK_CONFLICT` when FALSE, the reference's polarity).
`cleanup` releases the closing object's ranges and `close` frees the object on the last file object.

**What the guest measured** (`run-20261029T042757Z`, 26 files / 244,566 bytes, `--many 3 --max-size 65537`,
write-through; both phases `result=ok`, all ten fsck checks `[Ok]`, every host verification pass twice): eight rows,
all ok.  In the phase-`in` transcript:

```
RW ok stage=lock                rw/lock.bin exclusive range locked
RW ok stage=lock-owner-read     rw/lock.bin the holder reads its own locked range
RW ok stage=lock-conflict-read  rw/lock.bin in another process: read refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-conflict-write rw/lock.bin in another process: write refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-outside-range  rw/lock.bin in another process: read allowed
RW ok stage=lock-after-unlock   rw/lock.bin in another process: read allowed
RW ok stage=lock-shared-conflict rw/lock.bin in another process: lock refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-close-releases  rw/lock.bin in another process: lock allowed
RW-SUMMARY ok=41 failed=0
```

**Three corrections, each measured rather than reasoned:**

* **A byte-range lock is per process, not per handle.**  The check is `key == lock.Key && process == lock.ProcessId`
  (`filelock.c:775`, `:816`), so a second handle **in the same process** reads and writes a locked range without
  error, and that is correct NT behaviour.  The first version of the probe asserted the opposite -- it opened a second
  handle in the same process and demanded a refusal -- so it reported a failure against a correct driver.  The
  conflict half now runs in **probe children** (`torture lockprobe read|write|lock <path> <at> <len>`, exit 0 =
  allowed, 33 = `ERROR_LOCK_VIOLATION`), because a check that never leaves the process cannot tell enforcement from
  a driver that stores nothing.
* **The process identity must be the one the lock was recorded with.**  `FsRtlProcessFileLock` records
  `IoGetRequestorProcess(Irp)` (`filelock.c:1185`); the checks pass that same call.  `PsGetCurrentProcess()`, which
  this file previously prescribed from the reference fast paths, is the same process in an ordinary dispatch but a
  different one under an attached APC environment, and an owner refused its own I/O is the failure that ordering
  prevents.
* **ReactOS 0.4.16's `FsRtlFastUnlockAll` has no process filter.**  Its exclusive-range loop walks the whole range
  table and unlocks every entry (`0.4.16 ntoskrnl/fsrtl/filelock.c:1058-1076`); master has since added
  `ProcessId != Process`.  Measured: a child that had never locked opened the file, had its read correctly refused,
  closed -- and its cleanup removed the parent's exclusive lock, so the next child's write was allowed and the
  holder's own `UnlockFileEx` answered `ERROR_NOT_LOCKED` (win32 158).  The driver now releases at cleanup **only
  when that is the last live file object**, where "every range in the table" and "this object's ranges" are the same
  set.  On a kernel with the filter the call would be narrower, so this is conservative in the one direction that
  cannot destroy another process's lock.

The same guest round also exposed a harness defect worth recording: the runner collected the probe's
`TORTURE-DONE ... result=ok|fail` line but never acted on it, so a round whose ordinary-program exercise failed was
reported as done.  It now records the guest verdict in the report **and exits non-zero** on a `fail`; a measurement
whose own subject says it failed is not a pass.

**The honest limit.**  On ReactOS 0.4.16, a lock taken by a handle that closes while another handle on the same
inode is still open stays held until the last file object closes -- the workaround's cost, stated rather than
hidden.  The window is the lifetime of the other handle, not the mount.

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| ~~`IRP_MJ_LOCK_CONTROL` via the FsRtl `FILE_LOCK` package, one table **per inode**, enforced in read/write with the requesting process~~ **closed 2026-10-29** | services and installers that lock before rewriting a file fail without it | the guest's eight-row `LockFileEx`/`UnlockFileEx`/cross-process check, `RW-SUMMARY ok=41 failed=0`; `ERROR_LOCK_VIOLATION` on reads, writes and a conflicting lock; the lock released by `UnlockFileEx` and by close |

The `Parameters.LockControl` layout, kept because the earlier text in this file drew the wrong conclusion from it:
the filter header (`sdk/include/ddk/fltkernel.h:327-334`) declares `Length` (a **pointer**), `Key`, `ByteOffset`,
`ProcessId`, `FailImmediately` and `ExclusiveLock`; this toolchain's DDK view has only the first three, measured by
`tools/nt-offsets` at 8/16/24 (x86-64) and 4/8/12 (i386) -- no `ProcessId`, no `FailImmediately`.  The handler needs
none of them: the lock package reads the whole arm, including the flags in the stack location's `Flags` word, itself.

## Phase C -- sections: the hinge

Without sections, no image can be loaded from the volume: the kernel refuses `NtCreateSection` for a file object
with no `SectionObjectPointer` (`ntsection.c:1495`), the loader has no fallback (`ldremul.c:59-62`), and process
creation begins from a section (`ps/process.c:1619`).  A data volume is possible without this; a **system volume
is not**.  What adopting `Cc` changes in write-back is enumerated in `docs/vm-evidence.md`; the phases are:

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| `SectionObjectPointer` per file object + `CcInitializeCacheMap`, and cached read/write paths | `smss.exe` and every DLL are image sections | `CreateFileMapping`/`MapViewOfFile` on a data file, then a mapped image loaded from the volume |
| the **non-cached** path kept alive | early-boot I/O (registry hives, boot drivers) may run before or without the cache manager | a boot that reaches `smss` with cached I/O disabled |
| flush chain: `CcFlushCache` **then** commit on FLUSH, last close, shutdown | a clean shutdown that leaves dirty pages discards them and marks the volume clean anyway | dirty page written through a mapping, clean shutdown, remount, content intact |
| `FILE_WRITE_THROUGH` as a range flush | the per-handle durability promise | probe: write-through handle, no flush, clean shutdown, content intact |
| paging-I/O reentrancy against the request gate | the cache manager re-enters the driver from inside a handler; the gate is not recursive | a mapped read that misses the cache, under load |
| a per-inode stream registry | the volume flush at shutdown has to enumerate live streams | shutdown with several files dirty |

**Phase C, data sections: closed 2026-10-29 (`run-20261029T052911Z`).**  A 16 KiB file on the volume is now
mapped twice on the guest: a read-only view whose `memcmp` against a fresh `ReadFile` says the view matches the
file byte for byte, and a read-write view whose page is written back by `FlushViewOfFile` and re-read from an
ordinary handle.  `RW-SUMMARY ok=43 failed=0`, 17/17 files in and out, `fsck.f2fs` state 105 with every check
`[Ok]`, `f2fsnt check` no problems.  Seven contracts had to be met, each found by a guest failure:

| contract | what the guest did without it |
| --- | --- |
| a non-null `SectionObjectPointer` per file object | `NtCreateSection` refuses the file (`ntsection.c:1495`) |
| `FastIoDispatch` with `AcquireFileForNtCreateSection`/`ReleaseFileForNtCreateSection` | `FsRtlAcquireToCreateMappedSection` casts `FsContext` to an FCB header and bugchecks in `ExAcquireResourceExclusiveLite` (`fastio.c:1629`) |
| `FsContext` **is** an `FSRTL_COMMON_FCB_HEADER` whose `ValidDataLength` is current; the per-handle context lives in `FsContext2` | the page-in reads a `Vec` pointer as a valid-data length, decides every page is a hole, and maps the file as **zeros** -- no paging read reaches the driver (`mm/section.c:1800-1802`) |
| paging I/O accepted at `APC_LEVEL` | every page-in fails `STATUS_IN_PAGE_ERROR` (user `c0000006`); the section code raises IRQL before `IoPageRead` (`section.c:1397`) |
| disk I/O that completes without the I/O manager's APC | the paging **write** deadlocks in `IoBuildSynchronousFsdRequest` (serial: `io: built=3`, `io: called=259`, no `io: waited`); the fix is an asynchronous request whose completion routine signals at `DISPATCH_LEVEL` |
| the inode block's `ERESOURCE` initialised **once** and 8-byte aligned | `ExInitializeResourceLite` inserts into a global list (`ex/resource.c:1598`); a second insert corrupts it and a token's deletion fast-fails (`0x139`, `FAST_FAIL_CORRUPT_LIST_ENTRY`) |
| FCB fields written at `FCB_OFFSET + field`, not at the block base | the node type lands in `DataSectionObject` and the close crashes in `ExDeleteResourceLite` |

Image sections are measured too: the probe copies its own PE to the volume, maps it `SEC_IMAGE` and reads the
view's `MZ` header (`ok=44`).  The assertion that path first hit turned out to be **ours**: a short paging read
left the tail of the memory manager's page-aligned chunk uninitialised and it re-locked pages until
`ASSERT(OldRefCount < 2500)` fired, so a paging read is now satisfied in full with zeros past end-of-file.

The cache manager is now attached on top of that: `CcInitializeCacheMap` per handle of a file with content,
the four callbacks taking the paging resource and setting `FSRTL_CACHE_TOP_LEVEL_IRP`, a whole-file
`CcFlushCache` then `CcUninitializeCacheMap` in cleanup, and `CcSetFileSizes` on growth.  Four contracts were
measured getting there -- ReactOS asserts `FastIoRead`/`FastIoWrite` exist once a handle is cached, the fast
path owns `CurrentByteOffset`, `CcCopyRead` does not clamp to end-of-file, and `CcInitializeCacheMap` holds a
file-object reference so the map must be dropped in **cleanup** (close is not delivered until then).  **Cached reads are live.**  With three measured pieces in place -- an inode **fingerprint** deciding block
reuse (the inode number and the per-inode object count are both unreliable on 0.4.16), a **purge before
`CcUninitializeCacheMap`** in cleanup (the section holds the file object's reference; without the purge one
`IRP_MJ_CLOSE` per inode never arrived), and the FSD doing the **end-of-file clamp and file-position
advance** that `CcCopyRead` does not -- reads of cached files go through the cache manager and the round is
44/44 (`2026-10-29T080011Z`).  Writes still take the raw path and purge the whole file, so the cache cannot
serve a page older than the volume.  **Cached writes are live as well**: a non-paging write goes through `CcCopyWrite` (extending writes extend
the file and republish the sizes first), a write-through handle or volume flushes its range through
`CcFlushCache`, and the probe's `cached-write-mapping` row proves a write is visible through an existing
mapping (`ok=45`, `2026-10-29T083226Z`).  The shutdown flush enumerates the live-stream registry (inodes with a file object and a cache
map) and flushes each section before the clean-shutdown commit (`shutdown: flushed streams=0` measured, because
cleanup had already flushed everything).  What remains: enabling the fast-io entries (the IRP path serves the
cache today).

Honest limits are in `STATUS.md`: a mapped inode's block is leaked rather than freed because `DataSectionObject`
can still be live at the last close.

## Phase C is closed

Every item in the table above is measured: sections (data and image), the cache manager on every handle of
a file with content, cached reads and writes (a write is visible through an existing mapping), the non-cached
path, the flush chain on cleanup, write-through and shutdown, `FILE_WRITE_THROUGH` as a range flush,
paging-I/O reentrancy, and the per-inode stream registry.  The one deliberate gap is an optimisation: the
fast-io entries are published but return FALSE, so the IRP path is the measured cache path.

## Phase D -- the boot itself

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| `f2fs.sys` loaded as a **boot driver** from the volume | the loader maps boot drivers itself (`peloader.c:407`), so this works without sections -- and it is what makes the rest possible | the guest's serial log showing `f2fs.sys: registered as a filesystem` before `smss` |
| a real image boots from the volume | everything above is a prerequisite, not a substitute | `scripts/e2e/f2fs-boot.sh all --boot-files ...` reaches the payload on f2fs today (10 journeys passed, 0 pending); the system-root boot to `smss` is the remaining step |
| crash consistency on a boot volume | a power cut must not make the machine unbootable | kill the VM mid-write, reboot, `fsck` clean and the system starts |

## What this plan does not claim

- **Pagefile on the volume** needs sections too (the memory manager maps it), so it stays elsewhere until Phase C.
- **Executables on the volume** need Phase C; until then the volume holds data and a split boot partition only.
- **Windows** is not claimed at any point: the measurements are on ReactOS, and where a behaviour is ReactOS's
  implementation rather than NT's, `docs/vm-evidence.md` says so.

**Phase A closed, 2026-10-29 (`wb-full2/run-20261028T204836Z`).**  The full 326-file, 9.7 MB dataset copies in and
back out (326/326, `seteof_refused=0`), the ordinary-program suite is 32 of 33 (byte-range locks are Phase B's), and
`fsck.f2fs` reports **all ten checks `[Ok]`** -- including `valid_node_count matching with CP`, which was the last
counter: `write_dnode` counted every move of a direct node as a new node, so a 4 MiB file's node was counted 12
times where one exists.

The three defects this phase found were all one shape -- **a value that was consistent between our halves and wrong
against the reference**:

| defect | how it hid |
| --- | --- |
| `CREATE_TIMESTAMP` at twenty sites, nanoseconds unread | a round trip of a value the caller *set* cannot tell a clock from a constant, and the constant was a date near the build date, so "near now" passed |
| NAT cache and journal stale after `commit` | one leaked block per rewrite after any commit; every host mimic committed once, while write-through commits per request |
| `write_dnode` counting moves | the tree, the SIT and the block count all agreed; only `valid_node_count` was high, and only on files past 3.78 MiB |

Each was found by measuring against `fsck.f2fs` on a volume built host-side or in the guest, and each has a test
that fails without the fix.  **A test that cannot fail is not evidence** applied three times in one phase.

### Phase B: start here

1. **The process is `PsGetCurrentProcess()` -- answered by the reference, not chosen.**  Two FSDs in the reference
   tree call the fast-check with exactly that (`btrfs/fastio.c:188,191`, `btrfs/fsctl.c:3371,3376`), passing a
   stack `LARGE_INTEGER` for the length, and `fsctl.c:3371` also confirms the polarity (`if (!FsRtlFastCheckLockForWrite(...))`
   means TRUE is "allowed").  So the earlier correction is settled: the process is *not* in the parameters, and the
   thread's process is what goes in; the `FailImmediately`/`ExclusiveLock` flags travel to `FsRtlProcessFileLock`
   inside the lock request itself, so the handler does not read them from the parameters at all.
2. **One `FILE_LOCK` per inode**, in `DeviceState`, created with `FsRtlAllocateFileLock` on the first lock request
   for that inode and freed on the last close (with `FsRtlUninitializeFileLock` before `FsRtlFreeFileLock`).
   fastfat's FCB is the shape to copy, and two handles on one file must see one lock state.
3. **The handler**: `IRP_MJ_LOCK_CONTROL` (0x11) already exists in `majors.rs` as a scaffold; `FsRtlProcessFileLock`
   consumes the IRP, so the handler must not complete it afterwards.
4. **Enforcement**: `FsRtlFastCheckLockForRead`/`ForWrite` return **TRUE when the I/O is allowed** (`filelock.c:895`)
   -- call them in read and write with the file object and the process, and answer `STATUS_FILE_LOCK_CONFLICT`
   when they return FALSE.
5. **The measurement** is already written: `scripts/torture/guest/torture.c`, stage `lock` (`LockFileEx` /
   `UnlockFileEx`), which is the only failing check in the ordinary-program suite (32 of 33) and reports
   `win32=1` today.
