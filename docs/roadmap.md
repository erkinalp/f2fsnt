# What is left, and in what order

The driver is the hard part and it is not finished; everything below it is userland, and most of it is
much smaller than it looks from the outside.  This is the dependency order, with what each piece is
verified *against* -- because every part of this project has been checked against a reference tool,
and a piece without a reference oracle is a piece that will be wrong in a way nobody notices.

## 1. The driver: what is actually left

*Rewritten 2026-10-27 (evening).  The previous version described `perform::write` as committing per call and
called write-back a dead end; commit `97b185f` had already shipped both modes with six ordering tests.  It
also cited `Writer::write_at` at `mutate.rs:1548`, which is sixteen lines off.  A "what is left" list that
is behind the code is worse than no list, because readers take it as truth -- and this is the second time
this section has been corrected for the same reason, which is the lesson: the plan is the first thing to go
out of date.*

| | state | verified by |
| --- | --- | --- |
| `Writer::write_at` (`mutate.rs:1564`) | **present** | the installer's populate writes real files, and `--verify` compares the whole tree against the source |
| `IRP_MJ_WRITE` (`dispatch.rs:546`), `SET_INFORMATION` (`:482`) | **implemented** | ops-layer tests in `majors.rs`, and the ordering tests in `perform.rs` |
| write-back (`WriteMode::WriteBack`) | **implemented and tested; not selectable** (below) | six ordering tests in `perform.rs` |
| `IRP_MJ_CLEANUP` (`:405`), `FLUSH_BUFFERS` (`:425`) | **implemented** | ops-layer and ordering tests |
| `IRP_MJ_QUERY/SET_SECURITY` | **implemented, and the kernel is asked** -- `SeCaptureSubjectContext` + `SeAccessCheck`, fail-closed, both in the 17 imports | `acl.rs`/`ntsec.rs` round-trip tests, `majors`' verdict tests; the kernel's own answer is only exercisable on a guest, and `SET_SECURITY` still reads the caller's descriptor without an SEH frame (STATUS.md) |
| the file position (`FileObject::advance_position`, `SET_INFORMATION` position) | **implemented** -- reads and writes advance it, a caller can place it | `irp.rs`'s advance test; guest: `type` used to print a file forever with every read at offset 0 |
| the directory-query protocol (single-entry, the wildcard codes, continuations, filters) | **implemented** | `dir D:\` and `FindFirstFile` are confirmed on the guest; the flags are read from `IO_STACK_LOCATION.Flags` there, not from the struct field a first version used; the filter fix awaits its boot |
| i386 vs x86-64 codegen | **both checked** | `scripts/gate.sh` compiles `f2fs-nt` both ways |

### Write-back: implemented, tested, and not reachable

There are two durability policies in `context.rs`, and the driver always takes the first:

* `WriteMode::WriteThrough` -- **the default**.  Every `IRP_MJ_WRITE` ends in `Writer::commit`, so a write
  is durable when it returns, at the cost of a checkpoint per write.
* `WriteMode::WriteBack` -- the write stays in the log until `IRP_MJ_FLUSH_BUFFERS` (or cleanup, or
  unmount) commits it.  This is what NT's `FlushFileBuffers` contract actually asks for.

Both work.  The thing that made write-back possible is not in the write path at all: `perform::read` mounts
a **fresh** `F2fs` from the checkpoint, so a write that is not yet checkpointed is invisible to it.  That is
why the first attempt failed three tests and was reverted, and why the fix is `Writer::view()`
(`mutate.rs:1556`): reads go through the live writer when one is open, replaying its uncommitted NAT
entries (`Nat::extended`, `nat.rs:82`, which replays *both* journals).  `perform.rs:446` is the call site,
and it is the whole reason the two modes can coexist.

The six tests that hold this down, because a durability policy is exactly the thing that fails silently:

| test | what it pins |
| --- | --- |
| `a_write_back_write_is_visible_before_it_is_durable` | read-your-own-writes, before any commit |
| `a_write_back_write_survives_cleanup_and_a_remount` | cleanup commits, so close-then-remount sees it |
| `a_write_through_write_survives_without_a_flush` | the default needs no flush to be durable |
| `an_unflushed_write_back_write_is_absent_but_the_volume_mounts` | a lost write must not leave a volume that will not mount |
| `an_uncommitted_write_is_NOT_replayed_by_the_next_mount` | measured, not assumed: F2FS does **not** replay an uncommitted write on mount, which is what makes write-back safe-or-lost rather than self-healing |
| `flushing_reaches_the_volume` | the flush ordering -- checkpoint first, then the device cache |

**Write-back is missing more than a selector, and this paragraph used to say otherwise.**  It said "what is
missing is not code, it is a selector and a measurement".  The selector part is true -- `dispatch.rs`
builds the volume with `WriteMode::default()`, so `WriteBack` is unreachable in production, and that is
deliberate.  The "not code" part was wrong, and a guest paid for the correction: write-back keeps one
writer for the mount's lifetime, which is only safe while **every** mutating path shares it, and the create
path opens its own.  Two live writers each read the checkpoint at open, so whichever commits second
publishes a state that omits the other's log entries -- and the commit succeeds, which is what made it
silent.

Write-through had the same bug in its cached writer and it cost a volume on ReactOS 2026-10-28: the file's
bytes survived a reboot byte for byte while the checkpoint dropped the inodes the create path had made, and
a second session took the root inode.  Write-through is fixed by not caching at all (`ffe1241`); write-back
cannot be fixed that way, because there a request's entries are genuinely uncommitted when the next
arrives.

So write-back needs the single-writer refactor before it can be selected -- `perform::create`,
`set_end_of_file`, `remove`, `set_attributes` and `set_security` taking the device state's writer instead of
opening their own -- **and** then the measurement.  Until both exist, write-through is the default and
write-back is unreachable, and the reason is now a prerequisite rather than a preference.  `context.rs` and
the `IRP_MJ_CLEANUP` handler record the same constraint where the code is.

### What write-back actually requires (measured 2026-10-28)

The single-writer refactor is necessary and **not sufficient**, and the core says so about itself
(`mutate.rs:38-46`):

> *An operation cannot see what the same session has not yet committed. `read_inode` reads through the
> device, and NAT changes are buffered until `Writer::commit`... A kernel keeps the inode in its cache
> and has no such step, so this is an artifact of the writer's shape rather than of the format.*

So a shared writer alone would make reads **stale**, not just slower: a file written and then read
back within one session would answer from the last committed checkpoint.  Write-back is therefore a
**cache**, and the phases are:

1. **One writer in the volume context**, commit-per-request unchanged.  No behaviour change; it exists so
   the plumbing can be proven neutral before anything depends on it.
2. **Read-your-writes in the writer**: `inode`, `lookup` and `read_at` that consult pending state.  This
   is the piece the core explicitly does not have, and it is the real work.
3. **Lazy commits**: flush on `IRP_MJ_FLUSH_BUFFERS`, on the last handle closing, on `IRP_MJ_SHUTDOWN`, and
   on a dirty threshold -- with the threshold low enough that a power loss costs seconds, not a session.
4. **The widened crash window, named rather than assumed away.**  F2FS writes a dentry **in place**, so a
   crash between that write and the next commit leaves an entry naming a node id the surviving checkpoint
   does not map -- and roll-forward recovery, which exists to reconcile exactly that, is *not implemented*
   here.  Write-back widens that window from one request to the whole dirty interval.  Either roll-forward
   lands first, or the commit policy has to commit after any dentry-changing operation, which gives back
   most of the benefit for create/rename/delete and keeps it for plain writes.
5. **Measure**: the torture harness is the instrument, before and after, with `IRP_MJ_FLUSH_BUFFERS` and a
   clean shutdown in both runs.

### Phase 1, as far as it is mapped (2026-10-28)

Measured while starting it: the plumbing is **half there already**.  `context::DeviceState` holds
`writer: Option<Writer<'static>>`, `perform::write` already splits on `WriteMode`, and
`perform::flush` already commits the shared writer before flushing the device.  What blocks selection is
the sentence in `write`'s own comment: write-back is *"safe only while every mutating path shares this
writer, and the create path still opens its own"*.

The paths that still open their own writer, and their call order, are:

| function | state | note |
|---|---|---|
| `write` | **converted** | split on the mode from the start |
| `rename` | **converted** | one commit |
| `link` | **converted** | one commit |
| `set_end_of_file` | **converted** | its two phases share one writer |
| `remove` | **converted** | one commit |
| `create` | **converted** | its replace lookup goes through `view()` |
| `set_security` | **serialised** | commits the shared writer first, then uses its own |

Every mutating path now either shares the writer (`write`, `rename`, `link`, `set_end_of_file`, `remove`,
`create`) or publishes it first and takes its own (`set_security`), so two writers are never live at once --
the invariant whose violation `docs/vm-evidence.md` records.  `flush`, the last handle closing and shutdown
all commit the shared writer.

`WriteMode::WriteBack` is still **not selectable**: no production path sets it, and the driver reads no
registry values at all (`grep ZwOpenKey` finds nothing), so the wiring has to be built rather than found.
Three ways, in the order they seem right:

1. **A `Parameters` value** (`\Registry\Machine\System\CurrentControlSet\Services\f2fs\Parameters
   `WriteBack` = DWORD).  The conventional NT answer: `ZwOpenKey` + `ZwQueryValueKey` imports, an
   `AddReg` entry in `f2fs.inf` defaulting to 0, and the read at mount.  Roughly a page of code, and it
   keeps the current default untouched.
2. **An FSCTL**, which needs a client that knows about it -- not how a user would turn this on.
3. **Flipping the default** to `WriteBack`, which the durability split above makes defensible (metadata
   always durable, data lossy only between flush points, which is what NTFS does).  That is a behaviour
   change and should follow a measured round, not lead one.

The crash window is therefore decided and implemented: `Durability::Now` for every dentry change,
`Deferred` for plain data writes.

### First write-back round: the mode works and the data does not survive

`run-20261028T135455Z`, 26 files / 244,566 bytes, `--write-mode 1`:

* **the switch works** -- the guest's serial log carries `f2fs.sys: write mode=write-back (parameter=1)`, so
  the parameter is read and honoured.  That closes the question the `objattr24` size defect opened;
* **the round fails**: 25 of 26 entries mismatch, on D after the copy in, on D after the reboot and on E after
  the copy out, from `verify.py --image` twice each.  The dataset itself is not the problem -- the same tree
  verifies `OK: 26 files, 244,566 bytes, every digest matches` against its own manifest on the host, before any
  guest is involved;
* both copies reported completion and both shutdowns were clean, so this is not a truncated run: the files
  exist and their contents are wrong.

So write-back is selectable and **loses data**.

**Correction (2026-10-28, later): the "guest's own comparison passed" claim was wrong, twice over.**

First, I said the claim had no source log.  That was itself wrong: the logs exist as `guest-startup-in.log` and
`guest-startup-out.log` (lowercase; my `ls` looked for uppercase `guest-*.LOG`), and `guest-startup-out.log`
holds **26 `FILE ok` lines and no `FILE FAIL`**.

Second, and this is the real point: `FILE ok` is emitted (`guest/torture.c:724`) when the copy returned no error
**and the byte count matched the expected size** -- it never compares content.  So the guest was reporting
"sizes match", which is exactly the state the image is in: correct sizes, zero bytes.  The claim "the guest's own
comparison passed" therefore meant nothing about content, and the inference built on it -- "the write path is
fine, only publication is broken" -- is withdrawn.

What survives is what can be read directly: the sizes publish and the bytes are zero (`f2fsnt cat` on the image,
against the dataset), and the write-through control on the same dataset passes.  Those say write-back loses
payloads; they do not say which layer does it.

**And the probe has a hole worth closing**: a copy tool that verifies only byte counts cannot tell a correct copy
from a copy of zeros.  The round's verdict rests entirely on the host-side digests, which is fine -- they exist --
but the guest would have said "all ok" while losing every byte.

Reading the volume settles what "wrong contents" means, and it is narrower than publication:

    -rw-r--r--        4096 ino=11 links=1  /boundary/size-4096.bin     <- size right
    $ f2fsnt cat d-after-phase1.img /boundary/size-4096.bin | od       <- bytes zero
    00 00 00 00 00 00 00 00 ...         (source: a0 6e 46 90 67 db ab 67 ...)

**The inode is published and the data blocks are empty.**  So `commit` did run -- the sizes and the dentries
are there -- and the data itself never reached the device, or reached blocks the inode does not name.  The host
reproductions disagree with the guest in one visible way: a 16 KiB single `write` followed by `cleanup` under
write-back publishes correctly
(`a_deferred_large_write_survives_cleanup`), while the guest writes in **64 KiB chunks**
(`TORTURE.EXE in auto auto 65536 65536`), which is the case no test covers.

Three host reproductions now pass under write-back: one 16 KiB write, four 16 KiB writes at successive
offsets, and **the guest's own shape**, four 64 KiB writes (`several_deferred_writes_at_successive_offsets_survive_cleanup`,
renamed to say what it does). Each ends in `cleanup` and a remount, and each publishes byte-exact content.

So the driver's deferred-write path is not the failing thing at the level a host test can reach, and the guest
failure has to be explained by what the host does not model. The most valuable anomaly in the run is not the
digests: **`C:\STARTUP-IN.LOG` was empty** -- the copy-in tool produced no output at all, while the verifier
found 26 entries with correct sizes. A tool that never logged is a tool that may never have run, and files
whose sizes are right and whose bytes are zero are what a *create* leaves behind, not what a write leaves.

**The control settles it.** The same 26-file dataset with `--write-mode 0`:

    write mode=write-through (parameter present, not 1)
    verify-d-after1-1: OK: 26 files, 244566 bytes, every digest matches

So the harness is sound, the dataset is sound, the switch works in both directions, and **write-back really
loses every payload while keeping every size**.  The earlier rounds' conclusion survives its control.

The host cannot reproduce it, and that is now informative rather than frustrating:

| host reproduction | result |
|---|---|
| one 16 KiB write, cleanup, remount | passes |
| four 16 KiB writes, successive offsets | passes |
| four 64 KiB writes (the guest's chunk) | passes |
| **26 creates interleaved with 26 deferred writes** (the guest's shape) | passes |

Four shapes, including the exact chunk size and the exact interleaving, all publish byte-exact content through
`VecDevice`.  What the host does not model is the **device**: the guest goes through `IrpBlockDevice`, which
issues real read/write IRPs, while every host test uses an in-memory device that completes synchronously.

So the standing hypothesis is an **ordering or completion bug in the driver's device path** -- a data-block write
that is issued and not awaited, or awaited in the wrong order relative to the commit.  Write-through would hide
it: the commit-per-write cadence gives every write time to land, and write-back removes that slack.  That is
exactly the shape of a defect that passes 117 host tests and loses data on one guest run.

The next experiment is therefore on the guest, not here: a write-back run with a **single** large file (so
interleaving cannot be the explanation), checking whether its payload survives; and a counter of
`write_block` calls against blocks the inode names.

**A false reproduction, caught before it became a story.**  A fifth host test -- a file written, published by a
metadata commit in the middle of its life, then written again -- failed on the first run and looked like the
reproduction.  It was not: the assertion compared the whole 16 KiB buffer against the first *half*
(`&buf[..n]` against `&first[..]`, 16 KiB against 8 KiB), so it failed on a length mismatch, and the diff it
printed was 16 KiB of noise.  Written correctly -- size, bytes read, and the index of the first differing byte
-- it passes: `(16384, 16384, None)`.

That is worth recording because a test that fails for its own reason is worse than no test: it would have sent
the next round hunting a defect in the wrong layer with a reproduction that was never real.  The guest loss
remains real and unexplained, and the standing hypothesis (device path, 64 KiB chunks or unbuffered I/O) is
still what the guest run has to decide -- with one fewer host shape to try.

**And one guest run was destroyed by its own author.**  A write-back run with the 12 MiB file was launched, and
its verdict files are empty because a `find /var/tmp/torture-work -name '*.img' -delete` (run to make space for
the control) matched images belonging to the run that was *in flight*.  The run's facts say the copy completed
and the mode was write-back, and nothing else survived.

Two rules out of that, both cheap and both learned the hard way today already: **never delete under a directory
a run is writing to**, and give every run its own work root (`/var/tmp/wb-measure/run-*` did; the shared
`torture-work/` root is what made the collision possible).  The guest experiment -- one large file under
write-back, and `write_block` counted against the blocks the inode names -- still has to be run, on a root
nobody else is cleaning.

### "Never issued" is now ruled out by reading the code

`Writer::write_one_block` (`mutate.rs:1726`) writes the data block **immediately**:

    let (addr, blkoff) = self.alloc_data_block()?;
    self.dev.write_block(u64::from(addr), &content)?;

Only the inode and its NAT entry are buffered until commit.  So in write-back the payload is on the device
before the pointer is, and a crash would lose the *pointer*, not the data -- the opposite of the guest's
symptom, where the sizes published and the bytes are zero.

That leaves one shape standing: **the published inode names blocks that no longer hold the data**, i.e. the
allocator handed the same block out twice inside one dirty interval, or the pointer was rewritten to a block
whose content was never the payload.  In write-through a single write-and-commit cannot alias anything; in
write-back a session may allocate dozens of blocks between commits, so an allocator/SIT bookkeeping slip has
room to appear there and nowhere else -- which is exactly why five host shapes pass and one guest run loses
everything.

**Aliasing: ruled out for the shape that matters.**  A test inside the module walks `data_at` for 26 files
written in one session with a commit after each -- two files sharing a data block fails it -- and no two files
share a block (`two_files_never_name_the_same_data_block_in_one_session`).

**And a real defect found on the way, which is *not* the cause.**  `irp::buffer_of` picks a buffer from
`SystemBuffer` when `IRP_BUFFERED_IO` is set and from `UserBuffer` otherwise, and the driver **never reads
`MdlAddress` at all** (`grep -n 'MdlAddress|mdl' irp.rs` finds nothing).  For direct, unbuffered I/O the buffer
the I/O manager locks is reached through the MDL, and `UserBuffer` is a *user* virtual address -- usable here
only because the handler happens to run in the requesting thread's context at PASSIVE_LEVEL.  That is a latent
correctness hole worth fixing, and it cannot be the write-back bug: the same probe performs the same unbuffered
requests in both modes, and write-through passes.

So the search stands where it was, with three mechanisms eliminated (never issued, metadata publication, block
aliasing) and one difference left that no host test models: **the real device path**.  The next experiment is the
guest one that was voided by my own cleanup -- one large file under write-back, with `write_block` counted
against the blocks the published inode names -- run on a work root nobody else is cleaning.

### The round re-run on its own work root: same failure, sharper statement

`TORTURE_WORK=/var/tmp/wb-round20`, `--write-mode 1 --big --many 3`, a root nothing else touched:

    write mode=write-back (parameter=1)
    completed_in yes ... clean_shutdown_out yes
    verify-d-after1-1: FAIL: 25 of 26 entries did not match
    verify-e-after2-1: FAIL: 25 of 26 entries did not match

And the one entry that **did** match is the only file in the dataset with nothing to lose: `boundary/size-0.bin`
is the sole zero-byte file among the 26, and it is the sole survivor.  So the statement sharpens to: **in
write-back mode every file that has content loses all of it**, while every size publishes correctly.  The empty
file "passing" is not a partial success; it is the absence of a payload.

That also means the probe's `guest_files_ok_out 26` was reporting 26 byte counts, all of them right, over 25
files whose bytes were zeros -- which is exactly the instrument hole recorded above, observed rather than
predicted.

### The MDL hole is now a mechanism, not just a defect

"Why is the content zeros rather than the data?" has one candidate that produces exactly that: the buffer the
driver hands the writer contains zeros while its **length is right**.  `Writer::write_at` derives the size from
`offset + data.len()`, so a zero-filled buffer of the right length gives **correct sizes and zero payloads** --
precisely what 25 of 26 files show.

`irp::buffer_of` gets there honestly: when `IRP_BUFFERED_IO` is clear it uses `UserBuffer`, and the driver never
reads `MdlAddress`.  For a direct, unbuffered request the bytes live behind the MDL; `UserBuffer` is a *user*
virtual address, valid only while the requesting thread's context is current.  A write handled in any other
context reads unmapped or unrelated memory -- and zeros are what that most often yields.

The fix is small, and the reason it has **not** been written is the more important half: it needs `MdlAddress` at
its own *measured* offset, and this tree's IRP offsets are measured rather than remembered
(`measured_x64.rs`, `measured_i386.rs`).  Adding one from recollection is exactly the mistake that produced the
`objattr24` defect -- a struct short two fields, a registry read that silently never returned, a write-back mode
that never switched on and looked just like an unconfigured volume.  So the next step is a measurement: extend
the offset tool's report with the MDL field on both targets, then read it rather than assume it.

Until then this stays a hypothesis with a mechanism, which is worth more than the previous "the device path" --
it is testable, it explains the symptom exactly, and it is the only candidate left that does.

### The MDL fix landed, the loss did not go away, and the probe's own check had a bug

`run-20261028T143936Z`, write-back, the fixed driver: **the driver loads again** (1091 `f2fs.sys:` lines, where the
broken build produced none), the mode line reads `write-back (parameter=1)`, and both shutdowns are clean.  So the
`MmMapLockedPages` change fixed the load regression the Safe variant caused.

And the data is still lost: `verify-d-after1-1` and the rest still report **25 of 26 entries did not match**, with
the same shape as before.  The MDL hole was real and is now closed; it was not the cause of this.

The probe's content check, meanwhile, reported **26 of 26 failures at `stage=hash-src`** -- its own bug, not the
filesystem's: reading past the end of a file on the CDFS returns FALSE with `ERROR_HANDLE_EOF` (38) rather than a
successful zero-byte read, so the checksum declared every source unhashable and turned every file into a failure.
Fixed with `GetLastError() == ERROR_HANDLE_EOF` treated as end of file.

Which leaves the loss standing with one fewer explanation and one more instrument.  What the round *did* establish
is negative and useful: **the request buffer is not the cause**.  `write_one_block` writes data blocks immediately,
the MDL is now mapped correctly, and the bytes still do not reach the checkpoint -- so the defect is on the volume
side: something between "the session applied this write" and "the checkpoint published it".

**The instrument is still broken, and that is now the blocking item.**  `run-20261028T144240Z`, with the
`ERROR_HANDLE_EOF` fix in place, still fails every file at `stage=hash-src` with `win32=0` -- so
`crc32_of_handle` returns 0 without an error code set, which is one of its own failure paths and not the
filesystem's verdict.  The host-side digests are unchanged (25 of 26), so the loss itself is unaffected; what is
missing is the in-phase reading that would say whether the *live view* was correct.

Two candidate causes, both checkable in minutes and neither checkable by reasoning:

1. **the media carried an old `TORTURE.EXE`** -- the run should be shown to contain the binary with the fixed
   checksum, by hash, before its verdict means anything;
2. **`SetFilePointerEx` on a CDFS handle fails** (win32 left 0 because the caller maps my failures without error
   codes), in which case the rewind is the bug and the checksum has to be taken during the copy instead of after it.

The second is the cheaper fix and the better design regardless: computing the source checksum *while copying* needs
no rewind and no second read of a CD.

**The in-copy checksum fires, and fires too often to believe.**  `run-20261028T144603Z` with the checksum taken
during the copy: 26 of 26 files fail at `stage=content`, including **`boundary/size-0.bin`**, a zero-byte file
whose source and destination checksums must both be zero.  A check that cannot pass on an empty file is not
measuring what it claims, so its verdict -- and the earlier `hash-src` verdict -- say nothing about the volume yet.

That leaves the instrument needing the same treatment as the driver: **it must be shown to pass where the
filesystem is known good.**  `run-20261028T144918Z` -- write-through, same dataset, same probe:

    write mode=write-through (parameter present, not 1)
    SUMMARY phase=in files=26 ok=26 failed=0 dirs_ok=14 bytes=244566
    verify-d-after1-1: OK: 26 files, 244566 bytes, every digest matches

**The probe is validated.**  The cause of the false failures was one line: the readback block declared its own
`src_crc = 0`, shadowing the checksum accumulated during the copy, so the comparison ran `~0` against the
destination's real CRC and no file could ever pass.  The zero-byte file was the canary -- it must always pass, and
while it failed the check was telling us about itself.

So the probe now demonstrably passes on a good filesystem and compares content rather than byte counts, which
means its verdict on write-back is evidence rather than noise.  That run is the next action, and its in-phase
summary is the discriminating bit: `ok=26` there with failing host digests puts the defect after the session's
view, while content failures put it in the write path itself.

The host-side digests remain the authority in the meantime, and they have not moved: **25 of 26 entries mismatch**
under write-back, and the write-through control on the same dataset passes.

### The answer: the write path, not publication

`run-20261028T145218Z`, write-back, the validated probe, in-phase -- before any commit or shutdown matters:

    write mode=write-back (parameter=1)
    SUMMARY phase=in files=26 ok=1 failed=25 ... bytes=0
    FILE ok   rel=boundary/size-0.bin src=exact bytes=0
    FILE FAIL rel=boundary/size-1.bin stage=content written=1        (and 24 more)

The discriminator says **the write path**.  A file written and then read back **through the driver, in the same
session, before anything is committed**, does not return its own bytes -- and the only file that passes is the one
with no bytes to lose.  Publication is out: whatever a checkpoint does later, the round trip is already broken
in-phase.

That also retires an assumption carried since the `view()` discovery -- that the live view is right and only the
checkpoint is stale.  It was never measured, and it is false.

What is left is one sentence wide: **the bytes handed to `Writer::write_at`, or the block it stores them in, are
not the bytes that come back.**  Two candidates, distinguishable:

1. the buffer's contents at the moment `write_at` copies them -- an MDL or buffer problem persisting despite the
   mapping;
2. `write_at`'s storage path under a long-lived session -- the data-block write, or the inode update naming it.

The next experiment separates them with the counter that has been waiting: count `write_block` calls and compare
their number and payloads against what the read returns.

**And the counter answers it: the buffer is right.**  `run-20261028T145603Z`, write-back, the instrumented driver --
the first four bytes of the first writes, straight off the serial line:

    f2fs.sys: write sample ino=11 len=4095 first=1a02ac55
    f2fs.sys: write sample ino=12 len=4096 first=a06e4690

`size-4096.bin` begins `a0 6e 46 90`, so the driver is holding **exactly** the dataset's bytes and passing them on.
Candidate 1 is dead: no buffer problem, no MDL problem, nothing wrong with what the request contains.

So the defect is downstream of `perform::write`'s entry -- inside the session's storage of bytes it demonstrably
received.  That is the narrowest the search has been, and it is narrow because the instrument said so rather than
because the reasoning was elegant.

Host evidence narrows it further.  `a_write_back_session_reads_its_own_bytes_across_a_create` mirrors the driver's
exact in-phase path -- create, commit (as `Durability::Now` does), then a deferred write, then a read through
`view()` on the same session -- and **it passes**: `(4096, None)`, the session reads its own bytes with no
commit in between.

So the core's session is not wrong in that shape, and the difference has to be something the host test does not
model.  Two facts about the guest volume that the host fixture does not share:

* it is made by **`mkfs.f2fs`**, not by this tree's `format()` -- different geometry, different SIT, different
  free-segment layout;
* it is **255 MB**, not the 64 MiB a `VecDevice::zeroed(16384)` gives.

The host fixture that closes that gap exists and has not been used yet: `f2fs_host::FileDevice` opens a real image
file, so a test can `mkfs.f2fs` a 255 MB image, drive the driver's sequence through it, and see whether the
defect appears.  That is the next step, and it is the last unmodelled variable in the reproduction.

**And the device answers it: the payload never reaches a block write.**  `run-20261028T150657Z`, write-back, with the
device logging 200 block writes and 196 block reads:

    request:      f2fs.sys: write sample ino=12 len=4096 first=a06e4690     <- the bytes arrive
    block writes: 200 total, 0 starting a0                                  <- and are never written to a block
    distribution: 0300 x71, 0000 x60, a481 x13, ed41 x4, 010c x4 ...        <- metadata shapes only

`perform::write` receives the right bytes, `Writer::write_at` returns success, and **no block carrying those bytes is
ever written**.  The device layer is faithful; the loss is inside the writer, and what is left is the *branch*
`write_at` takes rather than anything around it -- the inline-data path, where a small file's content lives in the
inode's node block instead of a data block, and the node block written does not carry it.

That fits the one fact nothing else explained: `size-0.bin` (nothing to store) passes while every file with bytes
fails.

**Withdrawn the same round, by reading the code it accused.**  `write_at`'s inline branch (`mutate.rs:1638-1665`)
copies the payload into the inode's body and calls `self.rewrite_inode(ino, &updated)?` before returning.  For a file
that fits inline -- which is most of this dataset -- the bytes are therefore written **inside the node block**, whose
first bytes are the inode magic (`10 20 f5 f2`), not `a06e`.  A block whose leading bytes are not the payload's is
exactly what correct inline storage looks like, so "0 of 200 block writes start with a0" is **not** evidence that the
payload never reached the device.  The 200-sample budget may also have been spent entirely on metadata before the
first file's data.

So the claim is withdrawn rather than argued, and the same lesson lands for the fourth time: a measurement is only
evidence if the thing being measured is known to have passed through it.  The instrument needs to log *which block
kind* it is writing -- data, node, dentry -- before its silence about a payload means anything, and that is the next
step.

### Where `write_at` puts the bytes, read from the code

Three cases, and each ends by publishing an inode:

| case | condition | where the content goes |
|---|---|---|
| 1, inline fits | `has_inline_data()` and `end <= max_inline_data()` | copied into the **inode body**, `rewrite_inode` (`mutate.rs:1638-1665`) |
| 2, conversion | inline, but the write no longer fits | inline bytes read out, data block allocated, `rewrite_inode` |
| 3, block-backed | not inline | `write_one_block` -> data block, then `rewrite_inode` with the new addresses |

All three rewrite the inode, so "the writer dropped the bytes" is not supported by the code either.  What the guest
shows is therefore narrower than any of the explanations tried so far: **the inode is rewritten and the payload is
not where the inode says it is** -- or the inode the reader uses is not the one that was written.

### The two experiments that would settle it, in order of cost

1. **Kind-tagged block log.**  `BlockDevice` does not know whether a block is data or node, so the logger cannot
   tag it; the tags have to come from the writer.  A `#[cfg]`-gated hook at `write_one_block` / `rewrite_inode` /
   `commit_dentry` that calls an optional sink would let a guest build log "data block N, first bytes ...", and
   then silence about a payload would mean something.
2. **Read back through a remount instead of the live view.**  The probe's in-phase readback goes through
   `Writer::view()`; a read after `sc stop f2fs` + `sc start f2fs` would come from the checkpoint.  If that read
   returns the bytes, the live view is the broken half; if it returns zeros, storage is.  Two lines of the guest
   script and no kernel change.

(The guest volume is **not** pre-populated -- `build-media.sh`'s own header says `mkfs.f2fs` and empty -- so
"overwriting existing data" is not the difference either.)

Two facts that make this a real refactor rather than a rename:

* every one of them takes `&VolumeContext`; sharing a writer needs `&mut DeviceState`.  `device_state_of`
  already exists for the write path, but the `set_information` handler binds `volume` through
  `volume_context_of` and uses it for four arms (rename, link, dispositions), so the borrows have to be
  reworked rather than swapped;
* `set_security` writes **two** xattrs in one request, and the core's `set_xattr` refuses a second
  attribute in one session when the inode keeps its xattrs in a node block (the node's new address is
  buffered until commit).  Under write-back the shared writer would hit that refusal, so either that
  commit stays (losing write-back's benefit for ACL writes, which is acceptable) or `set_xattr` learns to
  buffer two.

### Phase 2, measured: most of it already exists (2026-10-28)

I wrote down "write-back needs read-your-writes" as missing work.  Measured, it is **already there**:

* `Writer::view()` mounts a reader with the NAT extended by `pending_nat` -- its own comment says handing
  only the committed journal to a reader "is what makes a just-created inode invisible to it";
* `perform::read` already prefers that view whenever `state.writer` is `Some`, falling back to a fresh
  mount when there is nothing uncommitted;
* a session therefore sees its own writes and a *fresh* reader does not -- both asserted in
  `a_session_reads_back_its_own_uncommitted_write`, with the fresh reader as the control;
* one session also handles consecutive creates and refuses a duplicate name
  (`one_session_can_create_several_files_and_refuses_a_duplicate`).

So phase 2 is not the blocker I described.  What remains for write-back is, in order:

1. the two mutating paths that still open their own writer (`create`, and `set_security` with its
   two-xattr commit);
2. **selecting the mode**, safe only after 1;
3. the commit points: `flush` already commits the shared writer, but the *last handle closing* and
   `IRP_MJ_SHUTDOWN` must as well, or a clean shutdown loses the dirty interval;
4. the crash window of phase 4, which is the real design question rather than a mechanical step.

Nothing above is implemented yet; the phases are ordered so that each one can be tested on its own andNothing above is implemented yet; the phases are ordered so that each one can be tested on its own and
reverted without the others.


### How it got there: three attempts, and what each one found

Kept because the record is the point: each failure located a prerequisite that was not visible in the
design, and the design alone would have shipped the first one.

**Attempt 1** -- one writer in the device extension, `write` stopping at `write_at`, `flush` committing then
flushing the device.  Three tests failed immediately:

```
perform::tests::writing_a_file_round_trips_and_extends          FAILED
perform::tests::setting_the_end_of_file_shrinks_and_extends     FAILED
perform::tests::a_write_survives_a_clean_shutdown               FAILED
```

The cause was not a bug in the change but a consequence of it: a read mounts fresh from the checkpoint, so
stopping the commit made reads stale.  Write-back is therefore **read-your-own-writes**, not "stop
committing".  Reverted, and the three tests made permanent.

**Attempt 2** -- after `Writer::view()` landed, wire the view into `perform::read` and let `write` keep the
writer across IRPs.  It compiled, and four tests failed: `read_back` could not find what had just been
written.

**The cause was `pending_nat`, and my recorded explanation was wrong.**  This section used to say the view
read through the checkpoint's SIT, so log blocks would not look valid.  That is false: `F2fs` never consults
a SIT at all -- `Sit::load` appears only in `mutate.rs`, where the *writer* uses it, and the read path walks
`i_addr` straight to the block.  The real cause was that `view()` built its NAT from the committed state
instead of `Nat::extended`.  The wrong theory stays recorded because it cost a cycle and would otherwise be
believed again.

**Attempt 3 (landed, `97b185f`)** -- `Nat::extended` inside `view()`, the writer owned by `DeviceState`
beside the volume context, `read` preferring the view, and the six tests above.  Two deviations are
deliberate and worth knowing: the writer cannot live in `VolumeContext` because that type is `Clone` +
`PartialEq` + `Eq` and a `Writer` is neither; and `IRP_MJ_CLEANUP` commits on **every** handle close rather
than only the last, which is more conservative than the design asked for.

### The write path could not open the volume its own mount had dirtied

Found on ReactOS on 2026-10-27, fixed the same night (`683158e`), and worth a section because the shape of
the mistake is one this project keeps making: two correct decisions that are wrong together.

`repair_at_mount` writes `checkpoint(false)` on every mount, so a mounted volume stops claiming to be
cleanly unmounted -- which is the whole point of the dirty flag, and the previous round added it
deliberately.  Every write path then called `Writer::open`, which refuses a volume that is not cleanly
unmounted -- also deliberate, and the entry point that keeps a writer from committing over a crash it has
not replayed.  Together: **the driver dirtied the volume on the way in and its own write path refused it on
the way out.**  Every `CreateFile`, `WriteFile` and `CreateDirectory` answered `STATUS_NOT_IMPLEMENTED`,
because `Error::Unsupported` maps to that status, so it read like a missing handler rather than a refusal.

The test suite was green throughout, and the reason is the part to remember: each half was **pinned by a
test and never joined**.  One test asserts the mount marks the volume dirty (and that `Writer::open` then
fails); the write-path tests run on freshly formatted volumes, where the strict open succeeds.  Nothing
asserted the state every real request is in.

The fix is one helper -- `open_writer` opens through `Writer::open_repairing`, the entry point the mount
uses, and the six production call sites go through it, while tests keep the strict open because a clean
volume is the right subject there.  The new test walks the driver's actual chain (format, mount, write,
commit, clean shutdown, remount, read back) and fails on the old behaviour with the guest's own error text,
which is what makes it evidence rather than a description.

The rule this earns, in one line: **when two components make opposite assumptions about a shared state, the
test that matters is the one that puts them in the same room.**

### Which tree the driver is aimed at

**LiberNT first, ReactOS buildability kept.**  Decided 2026-10-27.  The boot-stage reader went to
`LiberNT/LiberNT` (PR #103) because that is where the FreeLoader work is reviewed, and the driver follows the
same tree rather than splitting effort across two import surfaces.

The thing that must not rot is the other target, and it does not rot by intention alone: `scripts/gate.sh`
compiles `f2fs-nt` for **`i686-pc-windows-gnu`**, which is the ReactOS configuration, so a change that only
builds under LiberNT fails the gate immediately instead of months later.  That is the whole reason the gate
carries a cross-target `cargo check` at all.

Where the two trees could diverge is the import surface, so it was measured rather than assumed.  Both export
`SeAccessCheck` with the same ten arguments --

```
LiberNT  ntoskrnl/ntoskrnl.spec:1481  @ stdcall SeAccessCheck(ptr ptr ptr long long ptr ptr long ptr ptr)
ReactOS  ntoskrnl/ntoskrnl.spec:1360  @ stdcall SeAccessCheck(ptr ptr ptr long long ptr ptr long ptr ptr)
```

-- which means the `SeAccessCheck@40` i386 decoration is the same for both and the ACL work has one calling
convention to satisfy, not two.

The same comparison was made for **every** symbol the driver imports, not just the new three: all 17 (16 after
`DbgPrint`) appear in both `ntoskrnl.spec` files, and the one that needs care is `DbgPrint`, which is
declared **`@ varargs`** rather than `@ stdcall` in both trees --

```
ReactOS  ntoskrnl/ntoskrnl.spec:50   @ varargs DbgPrint(str)
LiberNT  ntoskrnl/ntoskrnl.spec:55   @ varargs DbgPrint(str)
```

-- because a variadic export is cdecl and therefore *undecorated* on i386.  `scripts/make-ntoskrnl-def.py`
already special-cases it (`CDECL = {'DbgPrint'}`); anyone regenerating the import list by hand will get
`DbgPrint@4`, which no kernel exports.  The recipe that produced the table, run against a checkout:

```sh
names=$(awk '/^[[:space:]]*[A-Za-z][A-Za-z0-9]*[[:space:]]*$/{print $1}' \
            crates/f2fs-nt/ntoskrnl-x64.def | grep -v '^EXPORTS$')
echo "symbols: $(printf '%s\n' "$names" | wc -l)"     # 17, matching the gate's import count
for n in $names; do
  printf '%-32s reactos=%s libernt=%s\n' "$n" \
    "$(grep -cE "^ *@ +(stdcall|varargs|cdecl) +$n\b" /var/tmp/reactos/ntoskrnl/ntoskrnl.spec)" \
    "$(grep -cE "^ *@ +(stdcall|varargs|cdecl) +$n\b" /var/tmp/libernt-src/ntoskrnl/ntoskrnl.spec)"
done
```

The count line is not decoration: extracting names from the `.def` is a *filter*, and a filter can silently
drop inputs.  The first version of this recipe used a `sed` pattern that matched 5 of the 18 lines and printed
no error, which would have read as "the other 13 are missing from both trees" — the same failure as a test
summary that loses a suite without saying so.  Printing the count, and comparing it against the gate's own
import count, is what makes the absence of a line mean something.

It is not a gate step, because it needs two scratch checkouts that exist only on this machine; what it
establishes is that the symbols are *exported*, and a spec entry marked `@ stub` would still link and then fail
at run time, which is why the stubs are worth naming when an import lands rather than assuming otherwise.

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
  size makes, in the units the filesystem actually has.  It is offered **as itself**, labelled
  segments-per-section, with the resulting section size shown: `f2format -s N` exists now and
  `f2fs-core::format` takes it.  This bullet used to end "`f2fs-core` cannot set it today: the superblock
  has `segs_per_sec` and `format` hardcodes it to 1", which is no longer true.

  It is **not one field**, which is why the parameter was worth doing carefully rather than flipping a
  word: measured against `mkfs.f2fs -s 4` on 256 MiB, ours reports `65536 blocks, 124 segments (116
  main)`, `cp=2048 sit=3072 nat=4096 ssa=5120 main=6144`, and the reference agrees on every one of those
  (`segs_per_sec 4`, `secs_per_zone 1`, `section_count 29`, `segment_count 124`,
  `segment_count_main 116`, `segment0_blkaddr 0x800`, and the same four area addresses).  The one field
  that differs is the usable capacity -- `169869312` bytes against the reference's `150994944` -- and that
  is the overprovision policy divergence that predates `-s` and is documented in `overprovision_policy`
  and in commit `b6aa7f1`, not something `-s` introduced.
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

### What of `uf2fs.dll` is verifiable here (corrected 2026-10-27)

A DLL **builds and runs**: a mingw `toy.dll` exporting `F2fsProbe()` was loaded by a host `.exe` under
**Proton 9.0 (Beta)** and returned 42.  The earlier entry here said there was no Wine; that was wrong, because
it checked `wine` in `PATH` and missed the Proton runtimes.

So the wrapper is verifiable, and `nt-shim/` holds the crate -- in its own workspace, because the main one
carries the driver's kernel link flags for this target and a user-mode DLL inherits every one of them.

**It links now, and the reason it did not is the interesting part.**  The failure was
`undefined reference to atexit` from `std`'s thread-local guard, and this section used to call it a
link-resolution problem because `libmsvcrt.a` looked like it provided the symbol.  It does not, and the note
was wrong in every part it named: `nm --defined-only libmsvcrt.a` has no `atexit` at all, `libstd` does
reference `_atexit`, removing `--as-needed` changes nothing, and no library defines it -- it lives in a
**startfile** (`dllcrt2.o`).  The startfile was missing because the link inherited `-nostdlib`, and it
inherited that because **cargo reads `.cargo/config.toml` from the current directory and every ancestor**: a
build started in `nt-shim/` also read the main workspace's file and took the *driver's* flags.  A separate
workspace does not shield you, and cargo *joins* `target.<triple>.rustflags` across config files rather than
letting the nearer one replace the further one.  The fix is `nt-shim/link-user-mode.sh`, a linker wrapper
that drops exactly the seven driver flags and says so on stderr; the durable alternative -- moving the kernel
flags into `crates/f2fs-nt/build.rs` as per-package `cargo::rustc-link-arg` -- is noted in that crate's README
as the thing to do instead, and was left undone because it would also feed those flags to `cargo test` on the
host unless every one is gated on the target OS.

What that bought, measured under Wine 9.0: the DLL loads, its entry point is `DllMainCRTStartup`, it imports
no `ntoskrnl`, and a host exe gets four *different* correct verdicts across five images -- clean 0,
`root-inode-links` 2, `symlink-target` 1, `checkpoint-body` 2 (an error, not a count), random bytes 2 -- with
the counts equal to the Linux CLI's on the same images.  It also exports `Format` and `Chkdsk` in the provider
ABI; see the section below for what that does and does not mean.

**`ChkdskEx`** was, until recently, described here as "the piece that does not exist at all: no repair
path".  That is no longer true, and the correction matters because it inverted what is left:

* **The checker exists.**  `f2fsnt check` reports, so far: a file type of `Unknown`, a link count of 0,
  whether the tree is reachable at all ("the tree reaches N inodes, the checkpoint claims M"), an inode that
  claims more inline bytes than its inline area can hold, and a data block address outside the main area.
  The last two are recent, and the second one was a **gap rather than a feature**: `Sit::is_block_valid`
  *errors* on a non-main address instead of returning `false`, and the caller matched `if let Ok(false)`,
  which swallowed exactly that error -- so a pointer past the end of the volume audited as "no problems
  found".  A checker's failure mode is not a wrong answer, it is a clean answer.
* **The differential harness is the evidence.**  `scripts/fsck-differential.sh` corrupts an image eight ways
  and requires our verdict and `fsck.f2fs`'s to agree on each, with a table for the divergences that are
  deliberate.  It owns no on-disk offsets (the CLI's `corrupt` subcommand does), it fails a case whose
  corruption turns out to be a no-op (compared byte-for-byte against the pristine base, with a negative
  control), it fails a class that silently stops being corrupt, and it fails when an `EXPLAINED` divergence
  starts agreeing -- a stale explanation is how a real disagreement gets waved through later.
* **The repairer exists but is deliberately narrow.**  `f2fsnt repair` rebuilds *derived* state -- journal,
  counters, a clean checkpoint -- and **refuses** any volume whose *structure* the check cannot vouch for.
  It was changed to refuse on (`aeb8650`) because the earlier version did something worse than fail: it wrote
  a fresh checkpoint over structural damage, making it permanent and consistent-looking.
* **The DLL wrapper and the `fmifs` contract now exist, and this paragraph used to say they did not.**  It
  read: "what is actually missing is the DLL wrapper and the `fmifs` contract ... nothing in this tree
  implements that protocol, and `nt-shim/` exports its own names on purpose so `fmifs.dll` cannot believe a
  contract that is not honoured."  `nt-shim/` implements the callback protocol (all seventeen
  `CALLBACKCOMMAND` values, with a test asserting each number) and exports `Format`/`Chkdsk` in the
  **provider** ABI that `fmifs.dll` actually calls -- `PULIB_FORMAT` and `PULIB_CHKDSK`, measured from
  `init.c:51,54` and the argument counts at `format.c:120-126`/`chkdsk.c:74-84` -- with fmifs's own API
  shapes beside them under prefixed names.

  What has *not* changed is the honesty of the last clause, in a different form: **no `fmifs.dll` has ever
  loaded this DLL.**  The only caller is our own host program under Wine 9.0, so the contract is verified
  against a transcript we produce, not against the component that would consume it.  `FormatEx`/`ChkdskEx`
  are deliberately not exported under those names: their provider-side shape is a `// FIXME:` in the header
  (`fmifs.h:230,242`), and fmifs classifies a provider by counting names and requiring more than zero.

The specification remains `fsck.f2fs` itself (`recon/fsck.c`), and the differential harness is what makes
our verdicts mean anything -- an agreed verdict on a hand-corrupted image is the only evidence available
without a second independent implementation.

## 3. Partition manager integration

On NT this is the *same* DLL: Disk Management and `format` go through `fmifs`, so `uf2fs.dll` is what
makes F2FS appear as a formatable filesystem there.  On the Linux side it is a **libparted filesystem
plugin** (`PedFileSystemOps`: probe, create, check, label), which is a small C shim over the same
`f2fs-core` entry points -- and it must present the same parameter set, for the same reason.

**Status: not started, deliberately design-only for now.**  The NT half is the `fmifs` provider in
`nt-shim/`; the libparted shim is a small piece of C that nothing here can test against a real parted or
Disk Management, so writing it would produce code with no oracle.  Recorded as a plan rather than a
promise.

## 4. Security and group policy

The mapping exists and is oracle-tested: `acl.rs`/`ntsec.rs` round-trip **NT security descriptors and
POSIX ACLs both ways**, which is the substance of "group policy" for a filesystem -- who may read,
write and delete, and inheritance of that.

**The driver half now exists too, and the flag is still not advertised.**  `IRP_MJ_QUERY_SECURITY` and
`SET_SECURITY` call `SeCaptureSubjectContext` + `SeAccessCheck` with the mask the request names
(`READ_CONTROL`, `WRITE_DAC`, `WRITE_OWNER`, `ACCESS_SYSTEM_SECURITY`), fail closed when the descriptor
cannot be read, and pass a kernel-mode request through rather than short-circuiting it, because
`SeAccessCheck` already grants kernel mode everything.  The descriptor that is checked is the descriptor
that is reported, from the same function.

`FILE_PERSISTENT_ACLS` is **not** claimed, and `majors.rs` asserts it is absent.  The attribute is how an
application discovers the capability, and the capability it names is that a file system *preserves and
enforces* security on files.  Enforcement here covers the two security majors only: `IRP_MJ_CREATE`,
`READ`, `WRITE` and the query majors consult no descriptor, so a flag that says otherwise would be false
for every open that is not itself a security request.  What would have to change first is the create
path -- deriving a required mask from `Parameters.Create.SecurityContext` and asking the kernel for it --
and that is a bigger change than adding the attribute.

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

**Decision (2026-10-27): inventing the bit is acceptable, under two conditions.**  It is a divergence from
upstream F2FS, and the project's whole verification story is that a volume we write stays readable and safe
under stock tools, so the divergence is only allowed if

1. the bit is gated by `ALLOWED_WRITE_FEATURES` -- the volume cannot be formatted with it unless the code
   that honours it exists in the build, and
2. **a stock tool provably refuses the volume.**  "Provably" is the load-bearing word: `mkfs.f2fs`,
   `fsck.f2fs`, `dump.f2fs` and the Linux kernel must each be run against a fixture carrying the bit, and
   the refusal has to be observed and recorded, not inferred from the feature-bit table.  If any of them
   *accepts* the volume and frees a pinned segment, condition 2 fails and the design needs the out-of-volume
   route instead.

Neither condition is met yet, because nothing is implemented: **shadow copy stays a written design.**  The
conditions are recorded now so that the first person to write the bit cannot mistake "we decided it was
acceptable" for "we checked that it was safe".

Verified the same way as everything else: mount the snapshot, and require `fsck.f2fs` and `dump.f2fs`
to agree with it -- for a shadow-copied volume, that is the difference between a snapshot and a
plausible-looking corruption.

## 6. Shell and tool UI

Explorer needs **no namespace extension**: with the driver mounted as a drive, Explorer works through
it, which is the whole point of writing an FSD.  What is worth adding is a **property page**
(`IShellPropSheetExt`) showing what is F2FS-specific -- segment and checkpoint state, atime mode,
feature flags -- and a `dumpe2fs`-style **viewer** built on `f2fs-core`, which is small because
`f2fs-host` can already open an image read-only.

**Status: not started; the viewer half already exists in a different shape.**  `f2fsnt info`, `ls`,
`stat`, `cat` and `xattr` are the `dumpe2fs`-style viewer, with `corrupt`/`repair`/`check` beside them, so
what is actually missing is the *shell* surface -- a property page, which needs a COM in-proc server and
therefore a Windows host to test on.  Nothing here can verify an Explorer property page, which is why it
stays a plan.

## What is not planned

- **compression and encryption** (F2FS feature flags exist; the core does not implement them);
- **multi-device volumes** (a feature of the on-disk format this project does not claim);
- **remote file access** (an RDBSS redirector), as above;
- **a cluster size**, because F2FS does not have one.

## Found: the inode names the block after the one the payload was written to

Two commands on the volume a failing write-back run left behind, no VM involved:

    search the image for the payload's first 16 bytes   -> found at block 5639
    f2fsnt stat d-after-phase1.img /boundary/size-4096.bin
        size : 4096 bytes
        addr : [5640, 0, 0, 0]

The payload is in the image and the inode points **one block past it**.  Block 5640 holds zeros, which is exactly
what every digest mismatch has reported as "sizes right, bytes zero" for twenty rounds.

So the defect is an **off-by-one between the address the data is written to and the address recorded in `i_addr`** --
not a buffer, not a session, not a publication policy, not the device.  `write_one_block` allocates and writes at
`addr`, and something downstream records `addr + 1`, or records the address of a second allocation made for the
inode's pointer.

It also explains why write-through passed: with a commit after every write the addresses are consumed in a different
order and the last writer wins, so the corruption is present in both modes and only *visible* when a whole file's
data is one allocation inside a session that then commits once.

Next is a one-function hunt: the lines between `alloc_data_block` and the `i_addr` assignment in `write_one_block`,
and the block-mapping helper it calls.  The evidence is a block number and an inode dump -- the first time in this
goal that the evidence has been that concrete.

### The off-by-one is not in the two obvious places

Read after finding it, and both are correct as written:

    fn alloc_data_block -> blkoff = cur_data_blkoff[0]
                           addr   = geo.main_block(cur_data_segno[0], blkoff)
                           cur_data_blkoff[0] = blkoff + 1        (increment AFTER the read)
    caller              -> let addr = write_one_block(...)?; inode.i_addr[i] = addr;

and `main_block` is `main_blkaddr + (segno << bpseg_shift) + blkoff`, which matches `segno_of`'s inverse.

So the assignment that names the block is not the one that is wrong, which leaves two shapes:

1. **the conversion path allocates twice** -- case 2 reads the inline bytes out and allocates a data block, and if
   `write_block_range` then runs for the same range it allocates a second.  One of the two carries the payload and
   the inode records the other, which is exactly the observed one-block gap;
2. the payload written at 5639 belongs to an *earlier* allocation that was later released, and 5640 is the
   inode's own block that was never given content.

The next step distinguishes them cheaply and on the host: a regression test that writes 4096 bytes to a freshly
created file (inline, empty), then asserts `i_addr[0]` holds the payload's bytes via a direct device read.  That
needs no guest, and it is the assertion this goal should have written twenty rounds ago.

### The last test passes, which reverses the hypothesis

`the_inode_names_the_block_that_holds_the_payload` writes 4096 bytes to a freshly created (inline, empty) file, then
reads the block `i_addr[0]` names **directly from the device** and requires the payload there. It passes.

So on this tree's volume the writer's mapping is right, and `alloc_data_block`, `main_block` and the `i_addr`
assignment are all confirmed correct by an assertion rather than by reading. But the guest's volume had the payload at
5639 and `f2fsnt stat` reporting 5640 -- a one-block disagreement between where the data is and where the *tool says*
the inode points.

That disagreement now has one shape that fits every observation: **the reader's mapping is the one that is off**, and
it is shared by `f2fsnt stat`, `f2fsnt cat` and the driver's read path. Writes land correctly; every read asks for the
next block and gets zeros. It explains the copy-out failures, the in-phase readback failures and the host digest
mismatches at once -- and it means the payloads may have been on the volume all along.

The next step is therefore not in the writer at all: compare `data_at` against the block a *released* volume's inode
names, using the image that produced this evidence, and check `cat`'s mapping against `stat`'s.

### Solved: `SetEndOfFile` zeroed every file write-back had written

The experiment the previous section proposed, run on the round's own image instead of on a new guest boot.

`f2fsnt stat d-after-phase1.img /boundary/size-4096.bin` prints `addr : [5640, 0, 0, 0]`. Scanning that image for
the file's 4096 bytes finds them in exactly **one** block, 5639, and block 5640 is all zeros. The same shape holds
for `size-65537.bin`: its payload is intact at 5723..5739, while the inode names 5740..5756, which are all zeros.

So the writer is right -- again, and now on the guest's own volume -- and the mapping is right too: `cat` reads
`i_addr[0]` and gets zeros because block 5640 really is zeros. The data is not misplaced; **it was replaced**.

`SetEndOfFile` is the only call between the write and the damage, and the driver implemented it like this:

    let fs = mount.open()?;                  // a FRESH mount
    let current = fs.inode(ino)?.size();     // write-back: the deferred write is not committed, so 0
    if size == current { return Ok(()); }    // write-through takes this branch
    // size > current -> "extend with zeros, written for real"

In write-back the payload is deferred, so the fresh mount reports the *create-time* length, 0. The caller asks for
the length it just wrote, 4096; the comparison reads that as an **extension**; the extension path writes 4096 zeros
out of place and repoints `i_addr`. The payload is orphaned, not freed (the fresh inode never named it), which is
why the round's `fsck.f2fs` also reported `valid_block_count matching with CP [Fail] [0x75]`. The empty file was the
only survivor of the 26, because for it `size == current` and the branch returned early.

Reproduced host-side, in 1.8 s, on a 64 MiB volume, with the old decision written out verbatim: the inode ends up
naming block 5634, all zeros, with the payload orphaned -- the same `+1` from the payload's block that the guest's
5639/5640 pair shows. The control test was temporary; the permanent tests are the other way round:

* `an_end_of_file_at_the_current_length_keeps_a_deferred_payload` asserts the hazard itself (a fresh mount reports 0
  bytes while the session reports 4096), then requires the payload to survive;
* `extending_through_end_of_file_writes_zeros_past_the_old_end` keeps the extension path honest, since zeros are the
  right answer there.

The fix is the rule the rest of the write path already followed and this call site did not: **a decision that depends
on an inode's contents is made inside the session.**  Both the host test above and a driver-level test of the same
sequence were made to fail against the old decision before the fix was accepted: with `end_of_file` reading its length
through a fresh mount, `an_end_of_file_at_the_current_length_keeps_a_deferred_payload` reports
`(4096, Some(1))` -- the right length, the payload replaced by zeros -- and with the session read it reports
`(4096, None)`.  The driver-level test does *not* discriminate, and says so: once the decision lives in the core, a
handler that pre-reads a fresh mount is ignored, which is exactly why the rule belongs in the core. `Writer::end_of_file` reads through `Writer::read_inode`, the
driver calls it inside `with_writer` and publishes only when something changed, so a no-op can no longer flush --
or destroy -- a session's deferred data. `Writer::read_inode` is now public for exactly that reason, with the rule
written on it.

Two corrections to the record, both from reading the round's own logs:

* the phase-out boot's `ok=26 failed=0` is **not** evidence. That phase copies *from* the volume under test *to* a
  second volume and compares the copy against what it read, so a volume that reads zeros produces a zeros copy that
  matches its zeros source. It cannot fail for the reason that matters. The host `verify.py` run is the authority,
  and it failed on both volumes, as it should have;
* `SetEndOfFile`'s `win32=87` warning is what the probe recorded while the damage was already done. A refused call is
  not a harmless one.
