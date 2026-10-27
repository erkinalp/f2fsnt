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
* **The directory buffer is wrong, and kernel32 says so precisely.**  A fresh volume, `FindFirstFile`-style
  enumeration of three entries (`"."`, `".."`, `"hello.txt"`):

  ```
  cursor from=0 bytes=312 next=3
  *** Assertion failed: DirInfo.FullDirInfo->NextEntryOffset == 0
  ```

  -- the assert is in ReactOS's own `dll/win32/kernel32/client/file/find.c:902`, i.e. the *caller* believes
  the chain should end and does not find the terminator.  `dirquery::place` does zero the last record's
  `NextEntryOffset` and a host test checks that, so the driver and the caller disagree about something the
  host tests do not model.  **The arithmetic narrows it usefully**: `record_len` is `align8(94 +
  name_bytes)`, so `"."` is 96, `".."` is 104 and `"hello.txt"` is 112 -- and 96 + 104 + 112 = **312**,
  which is both what `place` says it wrote and what the serial trace prints as `IoStatus.Information`.  So
  the record builder and the reported length agree with each other and with the `BOTH_DIR` layout; the
  disagreement is in how the caller walks the buffer, not in what was written.

  **A single cause may explain this, the listing names and the read bytes together.**  Every one of those
  handlers took its buffer from `irp::buffer_of`, which preferred `UserBuffer` on a device created with
  `DO_BUFFERED_IO` -- so what the driver filled and what the I/O manager handed to the caller were two
  different buffers, and the caller received uninitialised pool.  That is a wrong length of bytes, a name
  that is not there, and a `NextEntryOffset` that is not zero, all at once.  Fixed in `4475d87`; whether it
  removes all three is exactly what a guest run has to say, and this bullet stays until one does.  The
  "listing's entries have no names" bullet above is the same candidate and should be read together with
  this one.  **This bullet twice had the wrong shape**: it first said the record layout was
  proven and the defect must be in ReactOS's display, then it blamed a possible information-class mismatch
  on my reading rather than on a measurement.  What is actually measured is the line above -- 312 bytes,
  three entries, no terminator seen -- and the candidates (what `IoStatus.Information` reports versus what
  the caller walks, and whether the 312-byte buffer is the one we filled) are listed as candidates, not
  answers.
* **The reported free space is absurd** (`dir` prints ~1.4e19 bytes).  `serve_volume` casts
  `available_units` from `u64` to `i64`, which cannot represent a value above `i64::MAX`; the number printed
  is larger than any 256 MB volume can be, so either the cast or the value it casts is wrong.
* **A file read through the driver returns the wrong bytes, and not the same wrong bytes twice.**  The read
  *length* is right and the read path completes (`read: ino=5 / mounted / inode / done`), but the content is
  mostly zeros with a few varying bytes: the same 6400-byte file sums to `15469` in one boot and `16529` in
  the next (expected `372000`), and a 17-byte inline file sums to `275` (expected `1256`) with a head of
  `00 00 00 00 00 00 00 00 00 00 00 33 4d 52 41 00`.  **Two boots disagreeing rules out a caching
  artifact**, which is what makes this a defect in the read path rather than in a buffer being reused.  This
  bullet has now been wrong twice: once as "hangs, then no read IRP arrives" (that was the
  double-completion bug, fixed) and once as "the first character is the last of the file and the rest is
  NUL-ish" (an inference from a screenshot, which the probe contradicts).  Measurements:
  `/var/tmp/vm-work/run3/`.

  **The cause is now known, and it was one line's precedence.**  The volume device is created with
  `DO_BUFFERED_IO`, and for a buffered request the I/O manager sets *both* `UserBuffer` and
  `AssociatedIrp.SystemBuffer` (`reactos ntoskrnl/io/iomgr/iofunc.c:542-548`) and copies `SystemBuffer`
  back on completion.  `irp::buffer_of` preferred `UserBuffer`, so the driver filled the caller's address
  while the caller received the never-written system buffer -- the right length of uninitialised pool,
  which is exactly "zeros with a few varying bytes, different each boot".  Fixed in `4475d87` (choose by
  `IRP_BUFFERED_IO`, measured `0x10`), and a second copy of the same function in `dispatch.rs` was removed
  with it.  **Not yet confirmed on the guest**: the run that found it predates the fix.
* **Writes work now, with one refusal and one caveat.**  `CreateFile(CREATE_ALWAYS)`, `WriteFile`,
  `FlushFileBuffers`, an in-place overwrite and `CreateDirectory` all succeed on ReactOS, and the bytes a
  write produced are read back **byte-exact by the host** from the partition after a clean shutdown and a
  reboot (`sha256` match on a 6400-byte payload) -- the first time a guest write has been read back and
  agreed.  Two things remain:

  * **`DeleteFile` failed on a missing *query*, not a missing delete**, and the first diagnosis here was
    wrong.  `DeleteFileW` opens the file and calls `NtQueryInformationFile(..., 0x23)` -- class **35**,
    `FileAttributeTagInformation` -- tolerating only two statuses from it; `query_for` did not serve that
    class, so the query was refused and `DeleteFile` returned `ERROR_INVALID_PARAMETER` before any
    disposition was sent.  Measured by disassembling the guest's own `kernel32.dll` and by the fact that
    no `IRP_MJ_SET_INFORMATION` reaches the driver for a `DeleteFile`.  **The delete path itself was always
    fine**: class 13 deletes, and the file leaves the medium with the volume still clean.  Class 35 is now
    served (`7fd323a`); `DeleteFileW` may ask more classes first, so the next guest run decides.
    Serving `FileDispositionInformationEx` (64) as well was harmless and is kept for modern callers, but it
    is not what was broken.
  * **the volume did not survive its own writes, and that is fixed but not yet guest-confirmed.**  The
    checkpoint dropped the inodes the create path had just made -- `f2fsnt check` found three problems and
    `fsck.f2fs` six -- and a second write session took the root inode with it, so the next boot could not
    open the volume.  Cause: `perform::write` cached one writer while every other mutating path opened its
    own, so the cached writer's next commit published a checkpoint that omitted their entries, and the
    commit *succeeded*, which is what made it silent.  Fixed in `ffe1241`: in `WriteThrough`, the only
    selectable mode, each write opens, commits and drops its own writer, so there is one writer at a time.
    A host test walks write -> create -> write -> remount and fails on the old code.  **A guest run is the
    only confirmation**, and the image those results came from predates both this and `4475d87`.

  Before those two fixes the same probe saw every write-intent operation fail with
  `STATUS_NOT_IMPLEMENTED`, because `repair_at_mount` dirties the volume on every mount and every write path
  used the strict `Writer::open`: the driver dirtied the volume and then its own write path refused it.
  `683158e` is that fix.  Two claims this file made before the probe are withdrawn, because it contradicts
  them: "a *directory* create does work" (`CreateDirectory` failed, and the `/newdir` line was `create
  resolved`, never a completion) and "`IRP_MJ_WRITE` is never reached`" (for an existing file the open
  succeeds and `entry major=4` is in the log; the refusal was inside the handler).
* **File data has round-tripped through a write, and not through a read.**  A write's bytes reach the disc
  and the host reads them back exactly; a *read through the driver* still has to be measured after
  `4475d87` fixed which buffer the handler writes into.  Until that run, "read path through NT" stays a
  claim about the core.
* **A mount followed by a clean shutdown left the checkpoint's `nat_bits` corrupted -- fixed in `1ed1771`.**
  `fsck.f2fs -f` on a copy of the post-shutdown partition printed `Info: Corrupted valid nat_bits in
  checkpoint` and then `Info: Write valid nat_bits in checkpoint`, after which every `[FSCK]` check passed --
  recoverable, counters consistent, but the checkpoint the driver wrote claimed a bitmap it had not updated.
  `CP_NAT_BITS_FLAG` tells `fsck` it may trust that summary instead of re-deriving it, and this writer never
  rewrote it, so the claim was simply false.  The checkpoint now clears the flag.

  **This one was fixed without a VM**, from an image made by `mkfs.f2fs` + `sload.f2fs`: the test mounts it,
  writes a clean checkpoint through the writer, and asks `fsck.f2fs` -- the reference checker -- for its
  verdict.  It failed before the fix with fsck's own sentence and passes after it, with state 105 and every
  `[FSCK]` line `[Ok..]`.  Two measurements from building that fixture: `mkfs.f2fs` **alone** is not a valid
  control on this f2fs-tools (its own `nat_bits` already read as stale, state 185, before any of our code
  runs), and the existing oracle tests could never have caught this because they assert on `[Fail` while
  fsck's complaint is an `Info:` line printed while it silently repairs.
* **`SET_SECURITY` dereferences the caller's descriptor pointer with no SEH guard.**  Measured, not
  assumed: ReactOS's `NtSetSecurityObject` puts the **caller's own pointer** into
  `Parameters.SetSecurity.SecurityDescriptor` (`ntoskrnl/io/iomgr/file.c:1837-1838`) -- no copy, no
  system buffer, `RequestorMode` set and nothing probed -- and this handler reads the header and the
  DACL through it directly.  In practice that works, because the IRP is delivered in the calling thread's
  context, which is how real FSDs live with the same interface.  What is missing is the hostile case: a
  buggy or malicious caller passing a bad pointer gets a kernel bugcheck instead of an error.
  **`ProbeForRead` alone would not fix it** -- it raises, and without an exception handler a raise in
  kernel mode is the same bugcheck -- so the fix is a `__try`/`__except` frame around the read, which is
  a shim and a design decision rather than a line, and it is not taken here.  Written down because the
  next reader will otherwise assume a probed pointer, which is what every other handler here has.
* **What *did* survive a reboot: the driver's own block writes.**  This is the one durability result, and it
  is narrower than "a write survives".  The host can read the checkpoint *version* out of the image, and on
  the same volume it goes `1171274375` (host-made, cleanly unmounted) -> `1171274377` after mount + clean
  shutdown -> `1171274378` after the next boot's mount -- and the next boot *read back* `1171274377`, so the
  checkpoint the driver wrote was still there.  After the reboot the two host-made files were still present
  with the same host-side content hashes, and the probe's own files were correctly absent (`ENOENT` /
  `0xC0000034`).  So: **the driver's writes to the volume persist across a reboot; a user file written
  through the driver does not, because no user file can be written at all** (see the
  `STATUS_NOT_IMPLEMENTED` bullet).  The distinction is the whole point -- the first half is evidence, the
  second half is the bug.
* **`uf2fs.dll` is a `fmifs` provider, and no `fmifs.dll` has ever loaded it.**  Two separate statements, and
  the gap between them is the honest state.  It exports `Format` and `Chkdsk` in the **provider** ABI
  (`PULIB_FORMAT`, 7 arguments; `PULIB_CHKDSK`, 11), which is what ReactOS's `fmifs.dll` actually calls on a
  provider -- measured from four places, including `init.c:51,54`'s casts and the argument counts pushed at
  `format.c:120-126`/`chkdsk.c:74-84`.  `fmifs.dll`'s *own* API shapes are exported beside them as
  `f2fs_uf2fs_fmifs_*`, and `FormatEx`/`ChkdskEx` are deliberately not exported at all, because their
  provider-side shape is a `// FIXME:` in the header and a guessed stamp is worse than absence.  What that
  buys, measured under Wine 9.0: `classify` reports `ProcCount=2` (fmifs would recognise it), `Format` writes
  a volume both `f2fsnt check` and `fsck.f2fs` accept, `Chkdsk` reports 0/1/2 for clean/corrupt/uncheckable,
  and a 4 MiB image and a 8192-byte cluster are both refused through the callback.  What it does *not* mean:
  no drive letter was ever formatted, no raw volume (`\\.\X:`) was ever passed, real Windows NT never touched
  it, and the `PROGRESS`/`TEXTOUTPUT` payload conventions are our reading of the header rather than a
  measurement.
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
