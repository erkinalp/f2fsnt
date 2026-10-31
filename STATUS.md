# f2fsnt -- where it stands

An F2FS implementation in Rust: a platform-independent core, and an NT kernel driver that mounts a real
`mkfs.f2fs` image on ReactOS and lists its root. This file is the honest summary -- what works, what does
not, and how each claim is checked.

## What works, with the evidence

| Capability | Evidence |
| --- | --- |
| Core read path: superblock, checkpoint, NAT, SIT, SSA, node, inode, dentry, data | 173 core tests (a count that moves; `scripts/gate.sh` prints the live one), oracles against `dump.f2fs`/`fsck.f2fs` on real images |
| Core write path: create, mkdir, write, truncate, unlink, rmdir, rename, xattr, commit | same suite; every written image re-checked with `fsck.f2fs` |
| NT kernel driver loads and registers | VM: `f2fs.sys: registered as a filesystem; majors=17 handlers=13` (the current build prints `handlers=16`: the two security handlers and lock control were installed after that transcript was taken) |
| Mounts a real image | VM: mount returns `STATUS_SUCCESS` after reading superblock, checkpoint and SIT |
| Opens the root (inode 3) | VM: `create completing ino=3 action=1` |
| Enumerates a directory | VM: five correct records -- `.`, `..`, `big.txt` (6400), `hello.txt` (17), `sub` -- with the right attributes, name lengths in bytes and a chain that ends at zero.  The `dir`/kernel32 *protocol* over those records needed three more fixes and awaits its confirming boot (below). |
| **Reads a file's data through NT** | VM: `sum=372000` and `sum=1256` on the two fixture files, matching the host byte for byte, where the same reads used to return uninitialised pool.  A sequential read (`type`) needs the position fix in "what is left" -- before it, every read arrived at offset 0 |
| **Writes a file through NT** | VM: `CreateFile(CREATE_ALWAYS)` + 6400 bytes + `FlushFileBuffers`, then the host reads the partition back **byte-exact** (`sha256` match); `f2fsnt check` reports no problems afterwards, across two write sessions |
| Hard links a file | **host- and oracle-tested only**: `FileLinkInformation` adds a second dentry for the same inode and raises `i_links`, the shape the Linux driver writes.  `a_hard_link_reproduces_the_shape_sload_writes` takes a `sload.f2fs`-made volume, removes one name, re-links it through our writer and requires `fsck.f2fs` to accept the result.  No guest has created one |
| Renames a name | **host-tested only**: `FileRenameInformation` moves a dentry, refuses a collision the caller did not ask to replace, and replaces in one writer session when it did.  No guest has run `ren` or `move`, so the served path has no boot behind it |
| **Enforces byte-range locks** | VM: the guest's own `LockFileEx`/`UnlockFileEx` stage is **eight rows, all ok** (`RW-SUMMARY ok=41 failed=0`, run `2026-10-29T042757Z`): the holder reads its own range; **another process** is refused `ERROR_LOCK_VIOLATION` for both a read and a write over the locked range; the same read outside the range is allowed; after `UnlockFileEx` it is allowed; an exclusive request over a shared lock is refused; and closing the holder releases the range.  `IRP_MJ_LOCK_CONTROL` reaches `FsRtlProcessFileLock`, the `FILE_LOCK` is per inode, and read/write consult `FsRtlFastCheckLockForRead`/`ForWrite` |
| **Memory-maps a file and an image through NT** | VM: the guest's own stage 16 is **two rows, both ok** (`RW-SUMMARY ok=43 failed=0`, run `2026-10-29T052911Z`): `CreateFileMapping(PAGE_READONLY)` + `MapViewOfFile` reads the 16 KiB file through the mapping and `memcmp` says the view **matches the file byte for byte**; a `PAGE_READWRITE` view writes through, `FlushViewOfFile` writes the page back, and the file is still 16384 bytes with the mapped byte changed and a read outside the touched page unchanged; and **the probe's own PE, copied to the volume, is mapped `SEC_IMAGE`** -- the shape the loader uses for an executable or DLL -- and its view starts with `MZ` (`RW-SUMMARY ok=44 failed=0`, run `2026-10-29T053947Z`).  17/17 files in and out, `fsck.f2fs` state 105 with every check `[Ok]`, `f2fsnt check` no problems |
| Deletes by name | VM: `DeleteFile` -- class 35 answered, an `IRP_MJ_SET_INFORMATION` produced, the name gone from the extracted partition, volume clean |
| ACLs round-trip both ways | `security_round_trips_through_the_nt_layer`: `0755` -> `0640`, uid 4242, gid 4343, read back |
| Security requests are checked by the kernel | `IRP_MJ_QUERY/SET_SECURITY` call `SeAccessCheck` with the mask the request names; the driver image imports it on both targets (17 imports) |
| `FILE_PERSISTENT_ACLS` **not** claimed | and there is a test asserting it is absent: the descriptor is enforced on the two security majors only, so advertising the flag would promise more than the data path keeps |

`scripts/gate.sh` runs every suite, clippy, and both driver images; it is the arbiter, and a commit only
lands with it green.

## What was broken, and what is left

The last ReactOS round (2026-10-28) found and fixed four driver defects and one core defect.  Each is
listed with the commit and the measurement that closed it, because a fix without a failing case in front of
it is a claim.

### Phase C: closed

A file on the volume can now be **mapped** and read and written through the view (row above).  Seven
measured contracts had to be met, each found by a guest failure rather than by reading:

1. a non-null `SectionObjectPointer` per file object, or `NtCreateSection` refuses the file
   (`ntsection.c:1495`);
2. a `FAST_IO_DISPATCH` naming `AcquireFileForNtCreateSection`/`ReleaseFileForNtCreateSection`, or
   `FsRtlAcquireToCreateMappedSection` casts `FsContext` to an FCB header and bugchecks in
   `ExAcquireResourceExclusiveLite` (`fsrtl/fastio.c:1629`);
3. `FsContext` must **be** an `FSRTL_COMMON_FCB_HEADER`, because the page-in reads its `ValidDataLength`
   (`mm/section.c:1800-1802`); with the per-handle context there, the guest mapped a file as **zeros without
   one paging read reaching the driver**.  The per-handle context moved to `FsContext2`;
4. paging I/O arrives at **`APC_LEVEL`** and in 64 KiB chunks (`section.c:1397`); refusing above
   `PASSIVE_LEVEL` made every page-in fail with `STATUS_IN_PAGE_ERROR` (user `c0000006`);
5. the paging **write** path deadlocked on `IoBuildSynchronousFsdRequest`: its event is signalled from the
   I/O manager's completion APC, which is not delivered inside the page-in -- the serial read `io: built=3`,
   `io: called=259`, and no `io: waited`.  Disk requests use `IoBuildAsynchronousFsdRequest` with a
   completion routine that signals an event at `DISPATCH_LEVEL`;
6. `ExInitializeResourceLite` links the resource into a **global list**: initialising a reused inode block
   again corrupts it, and an unrelated token deletion then fast-fails (`0x139`, `FAST_FAIL_CORRUPT_LIST_ENTRY`);
   the header and resource are initialised **once per block**, 8-byte aligned;
7. the FCB field offsets are relative to the **FCB header**, not the block base: writing the node type at the
   block base overwrote `DataSectionObject` and the close crashed in `ExDeleteResourceLite`.

Honest limits:

* **Image sections are measured, and the assertion they first hit was ours.**  Mapping a 304 KiB PE used to
  trip `ASSERT(OldRefCount < 2500)` in `MiReferencePageAndBumpLockCount` (`mm/ARM3/miarm.h:1730`); the cause
  was a **short paging read** -- the page-in asks for a page-aligned chunk and maps every page of it, and a
  short count left the tail of the chunk uninitialised and the memory manager re-locking pages.  A paging read
  is now satisfied in full with zeros past end-of-file, and the image maps (`stage=section-image ... the image
  maps and starts with MZ`).
* **A mapped inode's block is leaked on 0.4.16.**  `DataSectionObject` can still be non-null at the last
  close (measured `section: live-at-close=1`), so the block -- section pointers, FCB header, resource -- is
  kept rather than freed under the memory manager; the trace says `section: leaked-block`.
* **The cache manager serves reads now.**  Reads of a cached file go through `CcCopyRead` (the IRP path;
  the fast-io entries exist for the kernel's assert but still return FALSE), writes take the raw path and
  purge the whole file, so the cache cannot serve a page older than the volume.  Three measured contracts
  make that work, and each was a guest failure first: **the inode's fingerprint decides block reuse** (not
  the inode number and not the per-inode object count -- a reused block gave the new file the old file's
  section, every failing row returning `0x34933559`); **cleanup purges the section before
  `CcUninitializeCacheMap`** (the section holds the file object's reference, so without the purge one
  `IRP_MJ_CLOSE` per inode was never delivered: 35 creates and cleanups against 31 closes, and the lock
  release at the last object never ran); and **`CcCopyRead` enforces neither end-of-file nor the file
  position** (measured: 973 MB past a small file returned TRUE with `Information = Length`, and a cached
  read that returned early without `advance_position` re-read offset 0 forever).  Round: 44/44 rows,
  17/17 files in and out, `fsck.f2fs` state 105 all `[Ok]`, run `2026-10-29T080011Z`.
* **Cached writes are served too, and a write is visible through an existing mapping.**  A non-paging write
  on a cached file goes through `CcCopyWrite` (extending writes first extend the file in the core and
  republish the sizes, so `CcSetFileSizes` can grow the cache's section); a write-through handle -- and the
  write-through volume mode -- flushes its range with `CcFlushCache`, whose paging writes this driver
  commits.  The probe's new row `cached-write-mapping` writes one byte through a handle into a page that an
  existing read-only mapping has already faulted in, and requires the mapping to show it; without the cache
  manager the mapped page keeps the old byte, so the row fails on the raw path.  Round: `RW-SUMMARY ok=45
  failed=0`, 45 rows (44 + the coherence row), 17/17 files in and out, `fsck.f2fs` state 105 all `[Ok]`, run
  `2026-10-29T083226Z`.  Three more measured rules: a **paging write never extends the file** (the cache
  flushes whole pages; without the clamp a 100-byte file grew to 4096), a **cached write enforces the
  READONLY mode** (or it accepts a write the raw path refuses), and the FCB header's resource pointers must
  be **absolute addresses**, not block-relative offsets -- the sections path never dereferenced them, and
  `CcFlushCache` does (`FsRtlAcquireFileForCcFlushEx` -> `ExIsResourceAcquiredSharedLite`), which page-faulted
  the guest at address 0x34.
* **The shutdown flush walks the live-stream registry.**  `IRP_MJ_SHUTDOWN` iterates the inode table, and for
  every inode with a live file object and a cache map it issues a whole-file `CcFlushCache` before the commit
  that marks the volume clean -- so dirty pages cannot be discarded by a clean shutdown.  Measured count in
  the probe's round: `shutdown: flushed streams=0`, because every handle was closed first and cleanup had
  already flushed its section; the zero is the evidence that the cleanup chain did its job, and the code
  covers the case where it has not.
* **Phase C's list is now closed**, item by item: sections (data and image), a `SectionObjectPointer` and
  `CcInitializeCacheMap` on every handle of a file with content, the cached read and write paths, the
  non-cached path kept alive (the probe still exercises it on files with no cache map), the flush chain
  (`CcFlushCache` then commit on cleanup, write-through and shutdown), `FILE_WRITE_THROUGH` as a range
  flush, paging-I/O reentrancy against the non-recursive gate (paging paths take the gate themselves and
  the Cc callbacks take the *paging* resource, never the gate), and the per-inode stream registry the
  shutdown flush enumerates.
* **The one remaining cache-manager item is an optimisation, not a capability**: the fast-io read/write
  entries are published (the kernel asserts they exist for a cached handle) but return FALSE, so the IRP
  path serves the cache.  Only that path is measured.
* **Phase E is CLOSED AND MEASURED (2026-10-31).**  A ReactOS **Live CD** / LiberNT **Live DVD** boots from
  ISO, runs the GUI, and installs **through the GUI installer into an F2FS root partition**; the disk it
  leaves behind **reboots into that F2FS root by itself** and reaches a user session.  In the order the
  measurements were needed: the medium carries `f2fs.sys` + `uf2fs.dll` and the matching `txtsetup.sif`
  entries (`docs/phase-e-medium.md`); the wizard formats the destination **with F2FS** (`10 20 f5 f2`,
  `fsck.f2fs` clean), mounts it (`f2fs.sys: root open: mounted`) and copies the whole system (1,230-1,232
  creates; `system32` 830 entries, `config` 6, `drivers` 108); the registry phase passes without
  `NtSaveKeyEx` (hives kept from the copy, an empty `[HiveInfs.Fresh]`, an unattended language default, and
  the second stage's `ERROR_ALREADY_EXISTS` accepted as the clone-install success case); the volume is
  flushed and marked clean (`f2fs.sys: clean shutdown; volume marked clean`, host `fsck.f2fs -f` all
  `[Ok..]`); and the installed system boots from the disk with nothing attached -- `ARC Paths: ...
  partition(2) \ReactOS\`, `f2fs.sys registered`, `Session 0 is ready to go` (133,173 serial lines).
* **Substage E2 (Transactions)** closed the durability-granularity gap the installer exposed: the write-back
  session publishes at a budget (4 MiB or half the main area, whichever is smaller) that is consulted only
  *between* requests, so an aborted install leaves the tree that had already been published instead of an
  empty root.  Measured with the guest killed mid-copy: 830 entries under `system32`, `fsck` clean.
* **Substage E3 (bootloader staging)** closed Phase E's last gap.  Its rule cost the most to find: the boot
  chain lives on a **16 MiB FAT16 partition** (f2fs's loader code is far more complex than FAT's, which is
  the design), and its BPB must carry **the geometry the BIOS uses for CHS calls** -- `16/63` below about
  504 MiB and `255/63` above, because above that the BIOS translates CHS with 255 heads and the VBR's own
  reads otherwise land on the wrong sectors.  Also measured: `dosmbr.bin` must be written before the
  partition table exists; a VBR is merged as `[0,3)` plus `[0x3E,512)` over the partition's own BPB; hidden
  sectors are the partition start; the loader needs `rosload.exe` as its second stage; and `Options=` is
  parsed by the kernel, whose tokens are bare (`/FASTDETECT` produced a silently undiagnosable boot).
  Tooling: `f2fsnt stage-boot` (its rules are thirteen host tests, and its read-back names any wrong field)
  with `scripts/one-disk-boot-fixture.sh` as a wrapper.  The **installer stages the chain itself** -- its
  plan already picks the FAT partition as the system partition (`E3_SYSPART_TRACE: install partition 2 on
  disk 0, system partition 1 on disk 0`) -- so one unattended GUI install ends with a disk that boots with
  nothing attached.  Honest limits: FAT32 staging is not implemented (`fat32.bin` is boot sector *and*
  backup plus FSInfo; only the first sector was ever merged, which is why that fixture never reached the
  loader), and UEFI staging is a separate increment (the tree carries `arch/uefi` for four architectures,
  but this build produces no `.efi`).
* **Substage E4 (unattended seeds)** made the enterprise case work: `BootPartitionSize = <MiB>` in the seed makes
  the installer create a 16 MiB FAT boot partition **and** the F2FS system root on a bare disk, mark the FAT one
  active, format it, stage the boot chain and install into the F2FS partition -- one unattended run, no host step.
  Measured with the serial channel on: the seed-produced disk boots with no medium attached and reaches
  `ARC Paths: ... partition(2) \ReactOS\`, `f2fs.sys registered`, `Session 0 is ready to go` (4,207 lines), and
  the same disk also shows a ReactOS desktop (taskbar) on screen.  Six defects had to be fixed, each with its own
  measurement: the disk page did not redraw after creating the pair (the install stalled at zero creates); the
  formatter's name is `FAT`, not `FAT16`; `SetActivePartition` returned before writing the flag; the system
  partition came out as the F2FS one because the same-disk path prefers the install partition; the FAT **BPB**
  carried the surface geometry instead of the BIOS's translated `255/63`; and the **MBR's CHS triples** had the
  same problem one stage earlier (SeaBIOS answered `ERR`).  Docs: `docs/vm-evidence.md` "Substage E4".
* **Next frontier: the Windows-side surface that is left.**  The cache-manager fast-io entries are published
  but return FALSE, so only the IRP path is measured; the encryption feature is parked in `git stash@{0}`
  (f2fs `ENCRYPT`, the `c` context xattr, `F2FS_ENCRYPT_FL`, `FILE_ATTRIBUTE_ENCRYPTED`, a `user.$EFS`
  mapping) until the user asks for it; and the FAT32/UEFI staging increments above are the boot-side work
  that remains.  None of them blocks the install path any more.
* **Phase D (closed): the boot.**  The loader side is already green -- `contrib/freeldr-f2fs/` reads
  F2FS and the harness's Phase-2 journeys 09, 10, 11, 12, 13, 14, 15 and 17 all pass (10 passed, 0 pending
  when rebuilt from the PR branch).  With sections in place the reason a system root could not live on F2FS
  is gone: `smss.exe` is an image section, and image sections now load from the volume.  **That chain is now
  measured**: a ReactOS system root on an F2FS volume boots with `f2fs.sys` as a boot driver, the volume
  mounts **read-write**, and **`smss.exe` and `services.exe` run from it** (serial58.log, 23,410 lines; 207
  write requests served).  What is left for a user session is two named blockers: the F2FS image carries only
  the `REACTOS` tree, so `\Documents and Settings`, `\Program Files` and the pagefile paths are missing
  (`LoadUserProfileW() failed (Error 3)`), and the boot then asserts `OldRefCount < 2500`
  (`mm/ARM3/miarm.h:1730`) right after three writes -- a page-lock imbalance of the class Phase C measured.
  Everything else in this paragraph below is the cache-manager history that made the image sections work.  `CcInitializeCacheMap` is called on
  every handle of a file that has content (a zero-length file is skipped: ReactOS's section code refuses
  a zero-size file with `STATUS_MAPPED_FILE_SIZE_ZERO` and the cache manager has no status return -- it
  raises), with the four `CACHE_MANAGER_CALLBACKS` taking the header's **paging** resource shared and
  setting `FSRTL_CACHE_TOP_LEVEL_IRP` as fastfat does.  On cleanup the range is flushed
  (`CcFlushCache`) and the map dropped; the IRP path's writes still commit block by block, so the flush
  chain is real end to end.  Four contracts were measured getting there, each by a guest failure:
  ReactOS asserts `FastIoRead`/`FastIoWrite` non-null for a cached handle (`io/iomgr/iofunc.c:2884,3957`),
  the fast path **owns** `FileObject->CurrentByteOffset` (the I/O manager returns without advancing it),
  `CcCopyRead` does not clamp to end-of-file, and `CcInitializeCacheMap` takes a reference on the file
  object so **`IRP_MJ_CLOSE` is not delivered until the map is dropped** -- which is why the map is
  uninitialised in cleanup, not close.  Routing the IRP path through `CcCopyRead`/`CcCopyWrite` (and then
  enabling the fast path) is the next step, and two blockers were measured while trying it: **one close per
  inode never arrives** (35 creates / 34 closes on a probe file), so the per-inode object count cannot be
  trusted to decide whether a block may be reused -- and a reused block hands the new file the previous
  file's `DataSectionObject`, whose cached pages then come back as its contents (five rows returned the same
  four bytes, `59 35 93 34`, a dentry, for every file).  Also, partial-range `CcPurgeCacheSection` is a
  no-op on 0.4.16 -- its VACB loop breaks before any range that starts inside a VACB (`cc/fs.c:230-244`) --
  so a raw write needs a whole-file purge, which the driver now does.  An inode block is now reused only
  when a **fingerprint** of the file it describes (size, last-write time, allocation, kept current on every
  size change) still matches the inode the create resolved, so a reused inode number cannot inherit an old
  block; that closed the reuse hazard but not the serving bug, which remains open.
* **Page-size independence is by construction**: the paging path is a byte range over 4 KiB F2FS blocks, so a
  host with 16 KiB pages splits a paging request into four block requests (documented in `io.rs`); only the
  mapping-size arithmetic in the probe is 4 KiB-specific, and it asks the file's size instead.
* The section block is per **inode**, not per file object: two handles on one file see one set of section
  pointers, which is what sharing a mapping requires.

### Fixed, and confirmed on the guest

* **A read returned the right length of the wrong bytes.**  The volume device is created with
  `DO_BUFFERED_IO`, and for a buffered request the I/O manager sets *both* `UserBuffer` and
  `AssociatedIrp.SystemBuffer` (`reactos ntoskrnl/io/iomgr/iofunc.c:542-548`) and copies `SystemBuffer`
  back on completion.  `irp::buffer_of` preferred `UserBuffer`, so the driver filled the caller's address
  while the caller received the never-written system buffer: right length, zeros with a few varying bytes,
  different every boot (`15469` and `16529` where `372000` was correct).  Fixed in `4475d87`; the guest now
  gets `sum=372000` and `sum=1256` on the same two files the host reads.  A second copy of that function in
  `dispatch.rs` was removed with it.
* **The volume did not survive its own writes.**  `f2fsnt check` found three problems on the partition after
  a clean shutdown (`"/vmprobe-dir" points at inode 7, which does not exist`), `fsck.f2fs` six, and a second
  write session took the root inode, after which the volume would not open.  `perform::write` cached one
  writer while every other mutating path opened its own, so the cached writer's next commit published a
  checkpoint that omitted their entries -- and the commit *succeeded*, which is why it was silent.  Fixed in
  `ffe1241`: in `WriteThrough`, the only selectable mode, each write opens, commits and drops its own
  writer.  The guest now reports **no problems** after a clean shutdown, survives a second write session,
  and serves every file after a remount.

* **A sequential read never moved the file position, so `type` never ended.**  Measured on the guest as a
  side observation: `type D:\hello.txt` printed the file forever, with **679 reads, every one at offset
  0**, and the same image without the completion change looped identically -- so it predates all of it, and
  a probe that reads once at offset 0 could never see it.  The cause is a missing half of a contract: the
  I/O manager sets `FO_SYNCHRONOUS_IO` from the create options (`iomgr/file.c:860-865`) and the
  *filesystem* keeps `FileObject->CurrentByteOffset` current.  ReactOS's own `fastfat` does it in two
  lines (`read.c:910-913`, `write.c:1122-1126`); this driver never touched the field, so every read asked
  for the same bytes.  Now `FileObject::advance_position` implements exactly the reference's condition --
  synchronous and not paging I/O -- and is a method on the type so it is testable without an IRP
  (`d80f8aa`).  The guest confirms it: `type D:\hello.txt` prints once and returns with **one** read at
  offset 0 where there had been 679, a 6050-byte file comes back in 62 chunked reads whose offsets advance
  0, 100, ..., 6000 and then a short one and EOF, and `SetFilePointer(1000)` followed by a 50-byte read
  returns the right bytes from 1000 with `FILE_CURRENT` at 1050.
* **`dir D:\` lists the volume, and the directory protocol is right rather than lucky.**  Seven rows with
  the right sizes, a sane and cluster-aligned free figure (239,075,328 bytes = 58,368 x 4,096), and no
  assertion -- on the same volume where `dir` used to kill the console.  Four defects had to go: the reads
  delivering uninitialised pool, the single-entry flag being read from the wrong field, the wildcard codes
  matching nothing, and the cursor not counting the filtered list.  The tell that the flags are the
  caller's: `dir` now takes **three** queries for seven records (one, then six in a single call, then the
  end) where every query for three rounds had returned exactly one.
* **Byte-range locks work, and the guest is what proved it** (`run-20261029T042757Z`, all eight rows ok,
  `RW-SUMMARY ok=41 failed=0`).  `IRP_MJ_LOCK_CONTROL` hands the request to `FsRtlProcessFileLock`, which owns
  the IRP -- so the dispatcher's single completion site skips that major (`irp::completes_itself`), and the
  handler completes its own refusal paths.  A `FILE_LOCK` per inode is allocated on the first lock, read and
  write consult `FsRtlFastCheckLockForRead`/`ForWrite` (`STATUS_FILE_LOCK_CONFLICT` when FALSE), cleanup
  releases, and close frees it on the last file object.  Three things the round corrected:
  * **a lock is per process, not per handle.**  A second handle *in the same process* is allowed to read and
    write a locked range (`filelock.c:775`, `:816`), which is NT's contract; the probe's first version asserted
    the opposite and failed against a correct driver.  It now runs the conflict half in **child processes**
    (`torture lockprobe read|write|lock ...`, exit 0 = allowed, 33 = `ERROR_LOCK_VIOLATION`), which is the only
    way to tell enforcement from a driver that stores nothing;
  * **the process passed to the check must be the one the lock was recorded with.**  `FsRtlProcessFileLock`
    records `IoGetRequestorProcess(Irp)` (`filelock.c:1185`), so the checks pass that same call rather than
    `PsGetCurrentProcess`, which is a different identity under an attached APC environment;
  * **ReactOS 0.4.16's `FsRtlFastUnlockAll` has no process filter** (`0.4.16 fsrtl/filelock.c:1058-1076`; master
    added it later).  Measured: a child that never locked opened the file, had its read correctly refused,
    closed -- and its cleanup removed the parent's exclusive lock, after which another process's write was
    allowed and the holder's own `UnlockFileEx` answered `ERROR_NOT_LOCKED`.  The driver releases at cleanup
    **only when that is the last live file object**, where the package's "all ranges" and this object's ranges
    are the same set.  Cost, stated: on 0.4.16 a lock taken by a handle that closes while another handle on the
    inode stays open is released no earlier than the last close.
  The same round fixed a harness defect: the runner recorded the guest's `TORTURE-DONE ... result=ok|fail` line
  but never acted on it, so a round whose ordinary-program exercise failed was reported as done.  It now exits
  non-zero on `result=fail` -- a measurement whose own subject says it failed is not a pass.


### Fixed, with the image as the evidence

* **Only one request path completed its IRPs.**  `objdump` found exactly one `IoCompleteRequest` call in
  the built driver, inside `verify_volume`; every other handler filled `IoStatus` and returned.  The first
  reading of that -- "no request was ever completed" (`2bd0864`) -- was **wrong**, and ReactOS's own source
  refutes it: `IopPerformSynchronousRequest` (`iofunc.c:145-160`) completes the IRP itself when the caller
  passed `Deferred` and the driver returns non-pending, and `NtReadFile`/`NtQueryDirectoryFile` do pass it.
  So reads were completed by the I/O manager for a caller that had asked to.

  The true defect is narrower: the **non**-deferred paths (`NtLockFile`, create, close,
  set-information) were completed by neither side -- leaked IRPs, completion routines never run, and
  asynchronous I/O that would hang.  `IRP_DEFER_IO_COMPLETION` is in **both** headers (mingw's Windows DDK
  `wdm.h:5627` and ReactOS's `iotypes.h:1869`), so the rule taken is the portable one -- complete unless the
  caller marked the request.  That Windows behaves as ReactOS does is inferred from the flag rather than
  measured: no Windows kernel has run this driver.  Completion is now the driver's except when
  the handler is pending or the caller set `IRP_DEFER_IO_COMPLETION` (measured `0x800`), decided in one
  tested function (`7c84db7`).  A guest round confirmed the **unconditional** form (`89c1d5b`): no
  bugcheck, every operation behaved, and the probe that had printed its results and never exited for four
  rounds now returns -- `VMPROBE4.EXE` is absent from a shutdown report that named fourteen other
  processes, with a control boot naming `cmd.exe`.  The **conditional** form has since been on a guest too:
  the fifth round's image is `f037976`, which contains `7c84db7`, and it behaved and exited the same way --
  with the honest limitation that a boot cannot say *which* branch an individual request took, only that
  the code as shipped works.

### Fixed, with the reference checker as the evidence

* **A mount alone corrupted the checkpoint's `nat_bits` claim.**  `CP_NAT_BITS_FLAG` tells `fsck.f2fs` it
  may trust the `nat_bits` summary instead of re-deriving it, and this writer never rewrites that summary.
  Every volume the driver merely mounted came back `Corrupted valid nat_bits` and was repaired.  The
  checkpoint now clears the flag (`1ed1771`); the guest's state went from 185 to 105 and the line is gone.
  Worth knowing for the next person: `mkfs.f2fs` **alone** is not a valid control here -- its own image
  already reads as stale (state 185), and only `mkfs` + `sload.f2fs` (state 181) is.
* **An in-place overwrite left an extent cache naming the old block.**  `i_ext` is advisory and must agree
  with `i_addr`; this writer reallocated blocks and never touched it, so `fsck.f2fs` asserted
  `ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]`.  `rewrite_inode` now drops the cache (`03ef3ad`),
  in one place rather than at seven call sites.  The oracle test reproduces the guest's exact assert when
  the fix is reverted and passes with it, and the **guest confirms it**: `dump.f2fs -i 4` showed
  `i_ext: fofs:0 blkaddr:1c00 len:2` before the overwrite and `0/0` after, with `i_addr[0]` really moving
  (so the test is not vacuous), and `fsck.f2fs` then reported zero `[ASSERT]`, state 105, every line
  `[Ok..]`.

### Still open

* **`DeleteFile` -- fixed and confirmed.**  It never used to reach a delete: `DeleteFileW` opens the file
  and queries `FileAttributeTagInformation` (class 35), tolerating only two statuses from it, so refusing
  the *query* produced `ERROR_INVALID_PARAMETER` before any disposition existed.  Class 35 is served
  (`7fd323a`) and the guest confirms it: the query answers in eight bytes, a `DeleteFile` produces an
  `IRP_MJ_SET_INFORMATION` for the first time in this project, and both deleted names are gone from the
  extracted partition with the volume clean.  The delete path itself was always fine.  (The earlier
  diagnosis here -- "it sends the Ex disposition class" -- was wrong; a disassembly of the guest's own
  `kernel32.dll` refuted it.)
* **The listing's names were never the problem, and the assert was ours -- both fixed and confirmed.**  The guest now enumerates five
  correct records -- right names, attributes, timestamps, a 528-byte chain -- so the read-buffer fix
  (`4475d87`) did cure the blank names, and the record builder was consistent all along (`align8(94 +
  name_bytes)` gives 96 + 104 + 112 = **312**, which is what `place` wrote and what
  `IoStatus.Information` reported).  Three more defects had to go before `dir` worked, and the middle one
  is the cautionary tale:
  * `FindFirstFile` asked for one record and got the whole directory; ReactOS asserts
    `DirInfo.FullDirInfo->NextEntryOffset == 0` on what it got and kills the caller.  **The first version of
    this fix read the flag from the wrong place.**  `SL_RETURN_SINGLE_ENTRY` and `SL_RESTART_SCAN` live in
    `IO_STACK_LOCATION.Flags` (offset 2, measured), written there by `IopQueryDirectoryFile`
    (`iofunc.c:2239-2240`) and read from there by ReactOS's own fastfat (`dirctrl.c:328-329`) -- not in
    `Parameters.QueryDirectory`, where the previous version looked.  The guest showed what that read: the
    dword at that offset was a **per-boot address**, identical for all 66 queries of the round *including
    six that had cleared the flag*, so `single` was always true and `dir` worked **by luck**.  A boot
    leaving a zero byte there would have handed a whole page to a caller that asked for one record and
    brought the dead console back (`e709304`);
  * ReactOS rewrites every pattern into the legacy codes `<` `>` `"` (for `*` `?` and a dot), so a `dir`
    arrives as `<` and the matcher, which treated them literally, matched nothing at all;
  * `dir D:\*.txt` then returned **seven** records on four matches, `big.txt` twice: the cursor was
    compared against entries *iterated* while it advanced by records *written*, and the filter was dropped
    once the cursor moved.  `from` is now a position in the **filtered** sequence and the pattern is handle
    state (`e709304`).  A unit test reproduces the guest's symptom exactly when the fix is reverted --
    `["alpha.log", "alpha.log", "alpha.log"]` -- which is how it should have been caught the first time;
    my first falsification passed because it reverted only half the bug, which is the lesson worth keeping.

  **All three are confirmed on the guest (sixth round).**  `dir D:\` lists seven rows with no assertion;
  `dir D:\*.txt` returns exactly the three matches with no duplicate; `FindFirstFile`/`FindNextFile` walks
  7, 3 and 4 entries and terminates.  And the number that proves the flags are the *caller's* now: with a
  64 KiB buffer and the single-entry flag clear, **one query returns seven records**, where every query for
  three rounds had returned exactly one (66 of 66 in the previous census).  `dir` was working by luck before
  that and is working by contract after it.

  Two smaller things the same round found, one fixed and one not:
  * a pattern matching **nothing** answered `STATUS_NO_MORE_FILES` where Win32 wants
    `ERROR_FILE_NOT_FOUND`; fixed in `7eacca4` by the reference's rule -- an initial query that returns
    nothing is `STATUS_NO_SUCH_FILE`, a later one is `STATUS_NO_MORE_FILES`
    (`fastfat/dirctrl.c:797-815`) -- and **confirmed in both directions from one boot**: a non-matching
    `FindFirstFile` gives `GetLastError()` 2, and a continuation that runs dry still gives 18;
  * a first query with `FileName = NULL`, which NT defines as "no filter", was read as an empty pattern and
    returned nothing -- a zero-length pattern matches no name.  Fixed in `27fd6e8`: a zeroed slot means no
    filter, which is the same test in both layouts (an embedded non-empty name has a non-zero `Length`, an
    indirect one a non-zero pointer).  **Confirmed on the guest**: a literal-null first query returns
    `STATUS_SUCCESS`, `Information = 752` and **seven records in one call**, where it returned nothing
    before, and the second call terminates.  It is measurably *not* the empty-string case -- ReactOS stores
    the null pointer verbatim (`iofunc.c:2014/2034/2235`) and the two behave differently in the same boot.
    Not reachable from `dir` or `FindFirstFile`, which is why it survived this long; on the documented
    embedded layout an empty embedded name would now mean "no filter" too, which is unmeasured on Windows.
* **A directory query could panic the driver.**  `UnicodeString::as_units` built a slice from `Buffer`, and
  `from_raw_parts` panics on a null or unaligned pointer -- one query took the guest down that way after a
  plausibility check on the *length* had passed.  The check now includes the pointer, `units_checked`
  returns `Option`, and both call sites refuse with `STATUS_OBJECT_NAME_INVALID` (`16c8425`).  The guest
  could **not** provoke it afterwards -- 32 queries took the branch that had panicked, and the unaligned
  caller buffer that should have hit the guard is normalised by ReactOS before the driver sees it -- so the
  guard is **bounded, not confirmed**.  Its residual risk is stated rather than hidden: the check proves the
  pointer is non-null and aligned, not that it is *valid*, so an aligned-but-unmapped misread would still
  fault in kernel mode.  The complete answer is a probe with an exception frame, the same class of gap as
  `SET_SECURITY`'s.
* **The reported free space was absurd** (`dir` printed ~1.4e19 bytes), and the guess here was wrong: the
  units are blocks, bounded by `total_units`, so the `u64` -> `i64` cast cannot overflow.  Free space comes
  from `FileFsFullSizeInformation` (**class 7**), which `volume_query_for` did not serve -- a refused query
  writes nothing, so the caller printed uninitialised memory.  The same defect as `DeleteFile`'s refused
  query, found the same way.  Class 7 is served now (`90b3f76`) with total, caller-available and
  actual-available units.  The guest confirms it: `dir D:\` now prints "239,075,320 bytes free" on a
  256 MB volume, where it used to print ~1.4e19.
* **`SET_SECURITY` reads the caller's descriptor pointer with no SEH guard.**  Measured: ReactOS puts the
  raw user pointer in `Parameters.SetSecurity.SecurityDescriptor` (`file.c:1837`) with nothing probed.  It
  works because the IRP arrives in the calling thread's context; a bad pointer bugchecks.  `ProbeForRead`
  alone would not help -- it raises, and an unhandled raise is the same bugcheck -- so the fix is a
  `__try`/`__except` frame, which is a shim and a decision rather than a line.
* **`GetFileAttributes` used to page-fault the kernel, and no longer does** (confirmed on a guest,
  2026-10-28).  The fault was real, and was measured on `18564fc`.  A two-line probe
  (`GetFileAttributesA("D:\\hello.txt")`) took ReactOS into KDB with a page fault inside `IopParseDevice`'s
  `RtlCopyMemory(OpenPacket->BasicInformation, FileBasicInfo, ReturnLength)` on the `QueryOnly` open path
  (`reactos file.c:1274`), reproduced from a clean boot and *before* the directory assertion, so it was not
  taint.  **The mechanism is not established**, and the measurement predates every fix of 2026-10-28 --
  including the completion one, and a request that is never completed is exactly the kind of thing that
  leaves an open packet half-built.  Every round since *avoided* the call on the strength of that warning -- which is
  why it is worth saying plainly that **it has since been re-tested and returns**: `GetFileAttributesA`
  gives `0x20` for a file and `0x10` for a directory, `NtQueryAttributesFile` writes a full
  `FILE_BASIC_INFORMATION` over a poisoned buffer, and `GetFileAttributesExA` gives the size too.  The
  mechanism of the old fault is still **not** established; the suspect (a garbage IRP `Information`
  making `ReturnLength` huge) is a shape, not a finding, and is not asserted.

  The bullet that used to be here said the console never returns after a write probe; that was the
  completion defect, and it is fixed and confirmed -- the probe exits and is absent from a shutdown list
  that names fifteen other processes.
* **`repair` refuses the one diagnostic that means "this is what I am for".**  `check` reports
  `Error::NeedsRepair` when the checkpoint's counters disagree with the SIT, and `repair`'s pre-check treats
  every `Err` from `check` as "cannot be checked" and refuses -- so the counter mismatch is unrepairable
  through the CLI.  The core supports it: `Writer::open_with(repair = true)` reads the SIT through
  `Sit::load_observed` (`mutate.rs:343`), which exists precisely to reconcile derived counters without
  touching a data block.  **Not changed yet, and the reason is the project's own rule**: no fixture
  produces a counters disagreement, so the fix would be unverifiable.  `check`'s doc now says the CLI
  cannot settle it instead of claiming it can, and the fix is three lines in `repair`'s match once a
  fixture exists.  It is why `Chkdsk /f` refuses those volumes rather than repairing them.
* **Two security-descriptor codecs exist; measured, they agree on everything this driver produces.**  The
  bullet here used to say they *disagree*, on the strength of an `UnrepresentableAce` failure.  That was
  wrong, and the record matters: a matrix of every descriptor this driver writes (five modes x file and
  directory) goes NT encoder -> core `ntsec` -> core re-encode -> NT parser and comes back **identical in
  length and mode**.  The refusal came from my own partial-set merge substituting the header's owner while
  leaving ACEs naming the old one -- a descriptor referencing a trustee it did not declare, which the parser
  is right to refuse.
  The duplication is still debt -- `f2fs-core::ntsec` (672 lines) and `f2fs-nt::security` (461 lines) are
  independent implementations that must be kept in step by hand, with 15 call sites in three files -- but it
  is not a live defect, and the target shape stands: **one codec in the core** (host-testable, already used
  by the tools), the NT layer keeping only policy (which parts a mask names, how a descriptor projects to a
  POSIX mode).  Until then, the matrix above is the guard, and it is a test rather than a paragraph.
* **ACLs: both representations are stored, and a partial set no longer falls back.**  A DACL set writes
  `system.posix_acl_access` in F2FS's own format; every set also stores a descriptor under
  `trusted.f2fsnt.security_descriptor`, which `QUERY_SECURITY` returns to the caller.  Ownership lives in
  the inode, so the stored owner and group are their RFC 2307 form and **every ACE that names the old owner
  or group is renamed with it** -- without that, the descriptor references a trustee it does not declare,
  and the parser is right to refuse it (`UnrepresentableAce`, measured).  ACE order, types, masks, flags and
  other trustees are preserved; no SID is ever resolved against an account database, because a stored
  descriptor must not depend on the machine it is read on.
  Two gaps remain, and they are why `FILE_PERSISTENT_ACLS` is still **not** claimed:
  * the driver does not yet **read** the POSIX ACL to answer a query, so a volume whose ACL was written by
    Linux answers from mode bits rather than from the richer ACL -- the "read both" half of the design;
  * nothing **enforces** a descriptor on create/read/write, which is the other half of what the
    `FILE_PERSISTENT_ACLS` bit promises ("preserves **and** enforces").  Preservation is now real; enforcement
    is absent, and a bit that says both would be half a lie.
* **Every file created through the driver carries a fixed mtime fourteen days early.**  Measured on a
  guest: `1791916481` = 2026-10-13 18:34:41 UTC for every created file, in both boots, and a hard link does
  not touch mtime at all.  The cause is `CREATE_TIMESTAMP` in the core, a reproducibility constant that keeps
  built images byte-comparable -- correct for tests and the oracle, wrong for a mounted volume, where the
  caller's clock is the only answer.  The fix is a timestamp parameter (or `Writer::set_times`) plus
  `KeQuerySystemTime` at the call site; it is not done yet because it changes every created-image hash in the
  test suite, which is a migration rather than a patch.
* **`IO_OPEN_TARGET_DIRECTORY` is not consumed, and consuming it would make Win32 renames work.**  ReactOS
  0.4.16's `NtSetInformationFile` routes a rename whose `FileName[0]` is a backslash through
  `IopOpenLinkOrRenameTarget`, which opens the *target* with `IO_OPEN_TARGET_DIRECTORY` (0x4) and only then
  sends `IRP_MJ_SET_INFORMATION`.  This build's create path does not consume that flag -- it compares only
  `IO_FORCE_ACCESS_CHECK` and `IO_NO_PARAMETER_CHECKING` -- so the open fails and no set-information request
  is ever issued (`major=6` count: zero against 63 creates).  **A control proves it is ReactOS's and not
  ours**: `ren C:\t1.txt t2.txt` fails identically on the guest's own FAT volume.  The opportunity is that
  an FSD is *supposed* to handle the flag by opening the target's **parent** and returning a handle to it;
  doing so would let `MoveFile` work on F2FS volumes on this OS.  Not attempted: it is a create-path change
  with its own semantics (`FileObject` for a directory, `RelatedFileObject`-style use by the caller) and it
  deserves its own round rather than being bolted onto a validation pass.
* **Roll-forward recovery** is not implemented: an in-place dentry whose node id the surviving checkpoint no
  longer maps is not reconciled.  **A third level of indirect nodes** is refused with a clear error rather
  than approximated, which puts the ceiling at 4 GiB.
* **No Windows kernel has ever loaded the driver**, and `uf2fs.dll` has never been loaded by a real
  `fmifs.dll`.  It is a `fmifs` provider now -- `Format` and `Chkdsk` in the measured provider ABI, with
  `ProcCount=2`, `Format` writing volumes both checkers accept and `Chkdsk` reporting 0/1/2 -- but no drive
  letter was ever formatted, no raw volume (`\\.\X:`) was ever passed, and the `PROGRESS`/`TEXTOUTPUT`
  payload conventions are our reading of the header rather than a measurement.
* **VSS shadow copies, the property page, the libparted plugin** are design-only, deliberately: shadow copy
  needs an F2FS `FEATURE_*` bit, and `docs/roadmap.md` section 5 records that inventing one is acceptable
  only if `ALLOWED_WRITE_FEATURES` gates it *and* a stock tool provably refuses the volume -- neither of
  which has been shown, because nothing is implemented.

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

## Which architectures this covers, and what a port needs

The NT layer's architecture seam is **one `#[cfg(target_pointer_width)]` in `lib.rs`**: a 64-bit target
compiles `measured_x64.rs`, a 32-bit target `measured_i386.rs`.  That is a claim, and it is worth stating
as one:

* **i686** -- measured with `i686-w64-mingw32-gcc` against the DDK, and the image is the one nine guest
  rounds have run: 1,012,297 bytes, `machine=0x8664`'s 32-bit sibling, 17 `ntoskrnl` imports.
* **x86_64** -- measured the same way; the image builds (`DRIVER IMAGE OK`, PE32+, `machine=0x8664`, the
  same 17 imports, all of which Windows `ntoskrnl.exe` also exports) but **has never been loaded**.
* **AArch64 and RISC-V 64** -- would compile against `measured_x64.rs` *because they are LP64*, and the
  structures that file describes contain pointers, `ULONG`s and `BOOLEAN`s, whose alignment is the same
  under AAPCS64 and RISC-V LP64D as under the x64 ABI.  **That is an argument, not a measurement**, and
  this project does not promote one to the other: the table would have to be re-derived from the target's
  own headers with the target's own compiler, exactly as the two existing ones were.
  No cross toolchain for either is installed here, so nothing has been measured.
* **A 32-bit ARM target** would *not* be covered by either table -- AAPCS32 has different alignment rules
  from i386 -- and would need its own.

**Where a port's numbers must come from.**  The two tables in this tree are derived from **mingw's**
DDK headers, because that is the only NT header set the host has a compiler for.  A LiberNT port must not
inherit them: the authority is LiberNT's own `sdk/include/`, and measuring against it is a different
procedure than this tree's tool assumes.  What that costs, measured while looking:

* their headers are **not plain C**.  They carry `$if`/`$elseif`/`$endif`/`$include`/`$define`
  directives, `$ULONG`-style annotations, and per-architecture `POINTER_64` definitions.  `gcc` cannot
  consume them directly; the first line of `xdk/iotypes.h` is `$if (_WDMDDK_ || _NTDDK_)`.
* they ship the preprocessor: `sdk/tools/hpp/hpp.c`, one file, builds with a single `gcc` invocation.
  Its syntax is parenthesised -- `$define(_WDMDDK_)`, `$include(xdk/iotypes.h)` -- and the **driver** view
  is `_WDMDDK_`, not `_NTDDK_`: with `_NTDDK_` a wrapper produces 1,288 lines and no `IO_STACK_LOCATION`;
  with `_WDMDDK_` it produces 5,235 and the structure is there.
* a hand-built wrapper gets as far as 6,675 expanded lines and then stops on the architecture defines
  (`POINTER_64`) and the `$ULONG` annotations, which their own build supplies.  **The route that will work
  is their build**, feeding the generated headers to a probe like `tools/nt-offsets/off.c` -- not a wrapper
  maintained here.
* their layouts are **per-architecture directories** (`xdk/amd64/`, `xdk/arm64/`, `xdk/arm/`), which is the
  right shape for this problem and means the target's own table is a real artefact, not a flag:
  `xdk/amd64/`, `xdk/arm/`, `xdk/arm64/`, `xdk/riscv64/` -- all four exist, so every target in the port has
  its own ABI in the tree rather than one being retrofitted.

**The one check that decides a RISC-V port: how wide is `long` there.**  LiberNT builds every
architecture with the triple `${arch}-w64-mingw32` (`toolchain-clang.cmake`), which is the Windows ABI --
**LLP64**, where `long` is four bytes -- and that is why x86, x86_64 and ARM64 can share one table.  RISC-V
is the case with no Windows precedent, and two flags there pull in opposite directions: the triple says
Windows/LLP64, while the build also passes `-mabi=lp64` (`sdk/cmake/clang.cmake:173`), which conventionally
means `long` is eight.

It matters because of one line in their headers: `xdk/ntbasedef.h:370` is
`typedef unsigned long ULONG`, **unconditional** -- while `LONG`, four lines above, has an escape hatch,
`#if defined(__ROS_LONG64__) typedef int LONG; #else typedef long LONG;`.  Nothing in their build defines
`__ROS_LONG64__` (it appears only in `#ifndef` guards), so on a target where `long` is eight, `ULONG` doubles
in width and every NT structure containing one changes shape -- `IRP`, `IO_STACK_LOCATION`,
`OBJECT_ATTRIBUTES`, the `FILE_*_INFORMATION` bodies.  `LONG` would be four and `ULONG` eight, which is not a
thing NT has ever allowed.

So the check is one compiled line on the target --
`printf("%zu %zu\n", sizeof(long), sizeof(ULONG))` -- and it has two outcomes: four and four, in which case
the Windows ABI holds and a 64-bit table transfers as the LP64 argument predicts; or eight, in which case
`ntbasedef.h:370` needs `unsigned int` under `__ROS_LONG64__` and that symbol needs defining for the target.
A driver built against the wrong answer would not fail to compile: it would read every structure at the wrong
offset, which is the exact failure the two measured tables exist to prevent.

The part that is portable today is the core: `f2fs-core` is `no_std` + `forbid(unsafe_code)` with no
dependencies, and the same crate already runs in the host tools and in the boot-stage reader.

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
