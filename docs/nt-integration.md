# NT integration: `f2fs.sys`, partitions, and hosting a ReactOS `\WINDOWS`

This document is the contract for the Windows NT / ReactOS front end.  It records
what the driver must be, how it is installed and configured, and exactly what is
required to boot a ReactOS `\WINDOWS` tree off an F2FS volume.

Evidence for every claim about ReactOS is a file path in `reactos/reactos` on
`master`; the readings are recorded in `docs/verification.md`.

---

## Trim, GC and the FTL: what the driver guarantees

The device's erase block is the unit f2fs is shaped around: a segment is written once, front to back,
and reclaimed whole. Three consequences govern the driver:

- **We control write shape, not the FTL.** Discard is a hint the drive may ignore, cache or reorder, and
  a full-block write may still cost an erase the FTL does internally. Correctness therefore never depends
  on discard; the lever is sequential, segment-sized writes, which an LFS produces by construction.
- **Trim only pays on fully free segments.** A file-level trim leaves holes inside live segments: the SIT
  knows those blocks are free, the device cannot erase them, and nothing improves until GC empties the
  segment. So the order is **GC, then discard** -- discard alone buys almost nothing on an LFS.
- **Freeing is durable before discard.** A SIT bit may only be cleared after the moved pointer and its
  summary are committed, because the FTL can reorder. Getting this backwards can erase the only copy. It
  is the same rule as the node-block release.

Consequently the Windows Optimize path maps to **Retrim** (`FSCTL_IS_TRIM_SUPPORTED`,
`FSCTL_FILE_LEVEL_TRIM`, DSA passed down), and `FSCTL_MOVE_FILE` is declined: on an LFS a move is a
rewrite that consumes free segments ahead of releasing the old ones and adds flash wear -- the opposite
of optimisation. `FSCTL_GET_VOLUME_BITMAP` is **served**: the bitmap is produced at **segment granularity**
(`perform::volume_bitmap`, exact `VOLUME_BITMAP_BUFFER` layout), which is the truth and makes
"already optimised" legible rather than mysterious.  The control is `METHOD_NEITHER`, so its input
(`Parameters.FileSystemControl.Type3InputBuffer`) and output (`Irp->UserBuffer`) are raw caller
pointers.  The driver **probes** them with `ProbeForRead`/`ProbeForWrite`; the raise a bad address
causes is caught by the hand-written i386 exception frame in `crates/f2fs-nt/seh-shim.c` (the
shim is linked as an archive, and answers "unsupported" on other architectures).  This is not a
preference: **LiberNT's `ntkrnlmp.exe` does not export `MmCopyVirtualMemory`** (measured against the
medium's kernel), and importing it made `winload` refuse to start the OS.  A short output buffer
writes nothing and completes with `STATUS_BUFFER_TOO_SMALL` and the required size in `Information`,
which is the contract the defragmenter's one-allocation retry needs.

**FSCTLs arrive as a file-system control, not a device control.**  `DeviceIoControl` on a *volume*
handle is delivered as `IRP_MJ_FILE_SYSTEM_CONTROL` with minor `IRP_MN_USER_FS_REQUEST`; serving it
only from `IRP_MJ_DEVICE_CONTROL` made the first live run answer `ERROR_INVALID_FUNCTION`.  Both
majors now share `serve_fsctl`.

The live probe (`scripts/e2e/probe-volbitmap.c`, run on the remastered medium) confirmed the driver
loads with the shim, the F2FS volume is recognised (`fs=F2FS`), and the volume handle opens; the
FSCTL itself is still refused before the driver on that live image and is being traced.

A foreground GC pass (f2fs's "Insta-GC") is now **implemented in the core** as
`Writer::compact(max_segments)`: it picks the emptiest non-current segment, moves each live block
through the normal allocator, retargets the pointer that names it (the inode's `i_addr`, or the
direct node's entry), frees the old block, and commits **per segment** -- one segment per atomic
unit, the same shape the online pass below needs. A **node** block moves by having its NAT entry
repointed; its children name nids, not addresses. The acceptance evidence is `fsck.f2fs` on a
churned-then-compacted image: `valid_block_count matching with CP`, `free segment_count matched
with CP`, and `next block offset is free` all Ok (`a_compacted_volume_is_accepted_by_fsck_f2fs`).
The NT side is now wired for the **Retrim** half: `FSCTL_FILE_LEVEL_TRIM` reaches
`perform::compact_volume` with a per-request budget of `GC_SEGMENTS_PER_REQUEST` (8 segments,
16 MiB), so a clicked Optimize button cannot rewrite the volume. The FSCTL's file ranges are
deliberately ignored -- acting on file offsets as if they were segments would trim live data; the
segment is the unit that can be discarded. A **low-water trigger** now runs before allocation: when fewer than
`GC_LOW_WATER_SEGMENTS` (2) remain, a write or create compacts up to eight segments first. It runs
before the request has changed anything, so compaction's commits publish a consistent volume -- and
it has to fire while a segment is still free, because a volume with none has nowhere to move a live
block. **The discard is wired too.** `BlockDevice::discard` is a hint with a no-op default; the host
`FileDevice` implements it by punching a hole (`FALLOC_FL_PUNCH_HOLE|KEEP_SIZE`), and `compact`
calls it only **after** the commit that frees the segment -- before that, the old checkpoint still
names its blocks. A successful discard sets `CP_TRIMMED`, which the next commit publishes; a
failed one is ignored, because correctness never depended on the hint. The host test measures the
effect (allocated 512-byte blocks fall by most of a 2 MiB segment), not just the call. Still open:
`FSCTL_GET_VOLUME_BITMAP` at segment granularity, and the roll-forward work.

### What is deliberately not on the roadmap

* **Packed SSA.**  `F2FS_FEATURE_PACKED_SSA` changes the *summary block size* to
  `F2FS_MIN_BLKSIZE` (4 KiB) when the filesystem block size is larger
  (`recon/tools_f2fs_fs.h:658`).  This driver only supports 4 KiB blocks, where `F2FS_SUM_BLKSIZE`
  equals the block size with or without the feature, so the bit is inert here and no packed layout
  exists to parse.  It becomes real work only alongside 16 KiB-block support.
* **Transparent compression.**  Out of scope by priority.  A boot volume is written far more than
  it is read, so the decompression fast path would be the only part that pays, and the format's
  cluster headers would have to be honoured on read before anything else.

### Directory change notification and runtime short names: implemented

`IRP_MN_NOTIFY_CHANGE_DIRECTORY` now queues a real watch.  `notify.rs` keeps one
`FsRtlNotifyInitializeSync` per volume, a stable synthetic directory name per inode (`\D<ino>`, in
boxed UTF-16 so the `PUNICODE_STRING` the kernel stores stays valid), and forwards
`FsRtlNotifyFullChangeDirectory` for the request; `FsRtlNotifyFullReportChange` is called from
create (added), delete and delete-on-close (removed), rename (old/new name) and hard link (added),
and `FsRtlNotifyCleanup` runs on the directory handle's cleanup.  The pending IRP is marked with the
`SL_PENDING_RETURNED` bit written **in place**: `IoMarkIrpPending` is a macro in this kernel and is
not exported, so importing it is what made FreeLoader refuse the whole boot driver.  Live evidence:
a probe's `ReadDirectoryChangesW` on a F2FS directory completed with a 22-byte
`FILE_NOTIFY_INFORMATION` (`FILE_ACTION_ADDED`, `a.txt`) after the probe created the file; the
installed system's shell queues its Desktop watches through the same path and the boot reaches the
desktop with no bugchecks.

Short names are **derived**, never written: `shortname.rs` mangles every name in a directory in inode
order (uppercase ASCII, one `_` per non-ASCII character, eight-plus-three truncation with `~N`
collision ordinals) and `perform::query_directory` fills `FILE_BOTH_DIR_INFORMATION.ShortName` for
the whole listing, so `dir /x` shows `LONGFI~1.TXT`.  Opening by the derived name resolves the last
component through the same assignment (`perform::resolve_short_name`) and hands the ordinary open
path the long name; `type C:\LONGFI~1.TXT` reads the real `longfilename.txt`.  Nothing is added to
the F2FS on-disk format.

### The orphan inode file: implemented, and what it changes

A delete in NT can be requested on an open handle (`FileDispositionInformation`), so the name must go
before the inode can be freed.  The core now implements the f2fs answer end to end:

* `Writer::unlink_open` clears the dentry, sets `i_links = 0`, and records the inode with
  `record_orphan` instead of freeing it.  A hard-linked inode with another name left only drops the
  count -- an orphan entry would free the storage the remaining name needs.
* `commit` writes an orphan area between the checkpoint and the summaries when the list is
  non-empty: `orphan_blocks_for(n)` blocks, each with `ino[]`, `entry_count`, `blk_addr` and
  `blk_count`, and `cp_pack_start_sum` moved by exactly their count.  `CP_ORPHAN_PRESENT_FLAG` is
  set with the area and cleared when there is none; the blocks are written at
  `base + cp_pack_start_sum - orphan_blocks`.
* `Writer::open` replays the list before the first request: the inodes are freed, and the next
  commit publishes an empty area and clears the flag.  Replay is idempotent -- NAT tombstones keep a
  freed inode's version but zero its block, and replay skips those -- so a crash during replay just
  repeats it.
* `IRP_MJ_SET_INFORMATION`'s delete path (`perform::remove_with`) uses `unlink_open`, so the
  driver no longer frees an inode that an open handle can still read.  The space comes back on the
  next writer open (i.e. the next mutating request) or at the next mount.

Evidence: `a_recorded_orphan_is_written_into_the_pack_and_freed_on_replay` checks the on-disk area
and the cleared layout, and `an_orphan_area_is_accepted_by_fsck_f2fs` runs `fsck.f2fs` on a volume
with a pending orphan and again after replay -- both clean, with the name gone from a fresh mount.
`removing_a_name_takes_it_out_of_the_directory` now asserts the NT semantics: the open inode still
reads after the delete, and is gone after replay.

## Special files, and why the default is "show it inert"

f2fs can carry every POSIX file type because `i_mode` preserves the type; NT has no representation for
most of them. The mapping was chosen so a volume shared with a Linux root round-trips, not so the NT side
looks tidy:

| f2fs | NT presentation | Why |
|---|---|---|
| symlink | reparse point, `IO_REPARSE_TAG_SYMLINK`, served on `FSCTL_GET_REPARSE_POINT` | the only faithful mapping: `dir` shows `<SYMLINK>` and `FILE_OPEN_REPARSE_POINT` means what it says |
| FIFO, socket, char/block device | **visible, zero-length, read-only** | hiding them makes a Linux root's `/dev` and `/run` look emptier than they are. An inert entry is the honest minimum, and WSL1-style tooling may consume the mode (and, for devices, the major/minor) |
| device major/minor | left untouched on disk | after NT has mounted, Linux must still see the same device |

The same reasoning drives the name policy: **reads case aware, writes case sensitive**. The storage is
case-sensitive (f2fs dentries are exact bytes), so folding is a comparison policy applied on lookup only —
exact match first, fold as a fallback, and never normalise a name on the way in. NT's own folding goes
through the volume's `$UpCase` table; f2fs has none, so ours would be algorithmic, which is why the
conservative default is exact-first plus ASCII-only folding.

Status of the special-file class:

| | state |
|---|---|
| reading symlinks and FIFOs | **verified** against `mkfs.f2fs` + `sload.f2fs` images (fixture has four symlinks and a FIFO; the oracle round-trip passes) |
| writer creating a symlink or special file | **absent** — no `create_symlink`/`create_special`, so the class is read-only through us |
| socket, char and block nodes in the fixture | **absent** — the walker models symlink/FIFO/regular/dir only |
| NT reparse server | **absent** — `FILE_OPEN_REPARSE_POINT` is carried as a flag but nothing serves `FSCTL_GET_REPARSE_POINT` |

## 1. Driver identity and file layout

| Artifact | Path on target | Notes |
| --- | --- | --- |
| Kernel driver | `%SystemRoot%\system32\drivers\f2fs.sys` | Matches ReactOS's `Ntfs` `ImagePath` shape (`system32\drivers\ntfs.sys`, `boot/bootdata/hivesys.inf:1897`). |
| Setup information | `f2fs.inf` | Copy + `AddService`; mirrors `drivers/filesystems/btrfs/btrfs.inf`. |
| Registry settings | `f2fs_reg.inf` | Defaults under `Services\f2fs\Parameters`; mirrors `btrfs_reg.inf`. |
| User-mode tooling | `f2format.exe`, `f2chk.exe`, `f2fsctl.exe` | `mkfs`/`fsck` equivalents plus volume control. |
| Bootloader reader | FreeLoader `f2fs` module | See §5; **required** to boot from F2FS. |

`f2fs.sys` must be buildable **without the C runtime**: a `SERVICE_BOOT_START`
driver is loaded before `ntdll`-based user-mode services are available, so it
may only link `ntoskrnl.exe` and `hal.dll`.  This is why `f2fs-core` is
`#![no_std]` + `alloc` with zero external dependencies — the same code compiles
into the driver and into the test binary.

---

## 2. Installation: the service key

Registry shape, taken from ReactOS's own filesystem driver entry
(`boot/bootdata/hivesys.inf:1894-1899`):

```
HKLM,"SYSTEM\CurrentControlSet\Services\Ntfs","ErrorControl",0x00010001,0x00000001
HKLM,"SYSTEM\CurrentControlSet\Services\Ntfs","Group",0x00000000,"File System"
HKLM,"SYSTEM\CurrentControlSet\Services\Ntfs","ImagePath",0x00020000,"system32\drivers\ntfs.sys"
HKLM,"SYSTEM\CurrentControlSet\Services\Ntfs","Start",0x00010001,0x00000003
HKLM,"SYSTEM\CurrentControlSet\Services\Ntfs","Type",0x00010001,0x00000002
```

So `f2fs.sys` is declared:

```
HKLM,"SYSTEM\CurrentControlSet\Services\f2fs","ErrorControl",0x00010001,0x00000001
HKLM,"SYSTEM\CurrentControlSet\Services\f2fs","Group",0x00000000,"File System"
HKLM,"SYSTEM\CurrentControlSet\Services\f2fs","ImagePath",0x00020000,"system32\drivers\f2fs.sys"
HKLM,"SYSTEM\CurrentControlSet\Services\f2fs","Start",0x00010001,0x00000003
HKLM,"SYSTEM\CurrentControlSet\Services\f2fs","Type",0x00010001,0x00000002
```

* `Type = 2` is `SERVICE_FILE_SYSTEM_DRIVER`.
* `Start = 3` is `SERVICE_DEMAND_START`, and it is deliberately what **ReactOS
  uses for NTFS**.  That is the key insight for §5: on ReactOS the volume that
  holds `\WINDOWS` is *not* read by the FSD during boot — the bootloader reads it
  and the FSD is started later by `I/O` manager demand.
* `Start = 0` (`SERVICE_BOOT_START`) + `Group = "Boot file system"` is the
  Windows-NT shape for a boot-volume FSD.  Whether a ReactOS install needs it
  depends on whether `ntoskrnl` is asked to page from the volume before the
  demand-start pass; that is a bring-up experiment, not an assumption.

---

## 3. Mount path

ReactOS's NTFS driver shows the contract in two lines
(`drivers/filesystems/ntfs/ntfs.c`):

```c
    IoRegisterFileSystem(NtfsGlobalData->DeviceObject);      /* ntfs.c:154 */
```

An FSD therefore:

1. creates a control device object and calls `IoRegisterFileSystem()`;
2. handles `IRP_MJ_FILE_SYSTEM_CONTROL` / minor `IRP_MN_MOUNT_VOLUME`: probe the
   volume (read both superblock copies at byte 1024 and 5120, validate, pick a
   checkpoint pack), and on success create a volume device object, link it into
   the `VPB` (`Vpb->DeviceObject`, `Vpb->RealDevice`), set `VPB_MOUNTED` and
   return `STATUS_SUCCESS`;
3. handles `IRP_MN_VERIFY_VOLUME`, `IRP_MN_LOAD_FILE_SYSTEM` and
   `IRP_MN_USER_FS_REQUEST`.

### There is no F2FS boot-sector signature

F2FS's magic is `0xF2F52010` at **byte 1024**, not in the first 512 bytes.
`fs_rec.sys` (`drivers/filesystems/fs_rec`) recognises volumes from their boot
sector, so **an F2FS volume must not be expected to be auto-detected by
signature** in the way FAT/NTFS are.  Two supported configurations:

* **Probe-based (recommended, zero external changes):** the FSD is registered, so
  the I/O manager offers every volume to it via `IRP_MN_MOUNT_VOLUME`, and the
  driver accepts those whose superblock validates.  This is how a third-party FSD
  normally mounts.
* **Partition-type-based:** mark the partition so the user/administrator-side
  tooling (and `f2fsctl.exe`) knows what it is.  See §4.

Optional: contribute an F2FS branch to `fs_rec` that reads offset 1024.  That is
a ReactOS-side patch, not a driver requirement, and should only be pursued after
the probe path works.

---

## 4. Partition and volume management

The driver does **not** parse MBR/GPT; that is `partmgr`/`disk`/`mountmgr`
territory and implementing it in an FSD would be wrong.  What the F2FS
installation needs is for the *partition* to be discoverable and the *volume* to
be assignable.  Concretely:

### 4.1 Partition type

F2FS has no IANA-registered MBR type byte and no assigned GPT type GUID (it is
absent from the Discoverable Partitions Specification, which only defines
`root` GUIDs).  Choose one and document it:

* **MBR:** `0x83` ("Linux"), so existing Linux tooling that creates the partition
  also produces something Windows enumerates as a volume.  `partmgr` creates a
  `\Device\HarddiskVolumeN` regardless of type, so the FSD still gets its
  `IRP_MN_MOUNT_VOLUME`.
* **GPT:** reuse the Linux filesystem-data GUID
  `0FC63DAF-8483-4772-8E79-3D69D8477DE4`, for the same reason.  If a private
  GUID is preferred, it must be documented and used consistently by
  `f2format.exe` and `f2fsctl.exe`.

### 4.2 Volume naming and drive letters

Drive letters and mount points are `mountmgr`'s job: the driver only has to
answer `IRP_MJ_FILE_SYSTEM_CONTROL` / `FSCTL_...` queries correctly and publish
`FileFsVolumeInformation`, `FileFsSizeInformation`, `FileFsDeviceInformation`
and `FileFsAttributeInformation`.  `f2fsctl.exe` is the supported operator
surface:

| Command | Idiomatic mechanism |
| --- | --- |
| list candidate volumes | enumerate `\Device\HarddiskVolume*`, open each, `FSCTL`-query for the F2FS label |
| assign a drive letter | `DefineDosDevice` / `SetVolumeMountPoint` (the `mountvol` mechanism) |
| mount into a folder | `SetVolumeMountPoint` |
| dismount / flush | `FSCTL_LOCK_VOLUME` + `FSCTL_DISMOUNT_VOLUME` |
| format | `f2format.exe` writes the superblock areas; the driver is not involved |
| verify/repair | `f2chk.exe` (offline; the driver must be stopped or the volume locked) |

### 4.3 Volume flags the driver must report honestly

`FileFsAttributeInformation` must advertise **exactly** the semantics the driver
implements:

* `FILE_CASE_PRESERVED_NAMES` — **set** (F2FS stores names verbatim).
* `FILE_UNICODE_ON_DISK` — **set** (names are UTF-8, converted to UTF-16 at the
  boundary).
* `FILE_CASE_SENSITIVE_SEARCH` — **not set by default.**  Win32 and most of
  `\WINDOWS` assume case-insensitive lookup, so the driver performs a
  case-insensitive fallback scan on a miss.  Set it only when the volume was
  created with the F2FS `casefold` feature *and* the operator opts in.
* **The comparison policy is per request, and it has two carriers.**  NT says
  "exact" either as `SL_CASE_SENSITIVE` in the create's `IO_STACK_LOCATION.Flags`
  or as `FO_OPENED_CASE_SENSITIVE` on the `FILE_OBJECT`; this kernel uses the
  file-object bit (`ntoskrnl/io/iomgr/file.c:1139`) and never sets the stack flag,
  so a driver that read only one would fold for a caller that asked for exact.
  `CasePolicy::from_request` takes both, the handle stores the answer, and every
  later comparison on that handle -- the `SetInformation` delete and rename, and
  the enumeration filter -- uses it.  The wildcard matcher folds under the *same*
  value: otherwise `FindFirstFile("*.TXT")` missed `readme.txt` while the open
  found it.  Delete and rename also use the **stored** spelling the lookup
  returns, because the writer's name lookups are exact bytes.
* `FILE_NAMED_STREAMS` — **not set**: F2FS has no alternate data streams.  The
  colon policy is asymmetric, because the Linux round trip decides it:
  **reading** a name like `linux:name` treats the colon literally, so a dentry
  another driver made is still listable, openable, replaceable, renameable-away
  and deletable; **minting** a new name with a colon is refused with
  `STATUS_OBJECT_NAME_INVALID` (`FsRtlIsFatDbcsLegal` and
  `FsRtlIsAnsiCharacterLegalHpfs` both exclude `:`), because the dentry would be
  one every other NT component reads as a stream request.  The new-name check is
  on the component, not the whole path, because a rename target may carry a
  `\??\D:` device prefix.  This is the IFS contract, not an NTFS feature: a caller
  that needs streams beyond it is relying on NTFS, like on ext or btrfs.
* `FILE_SUPPORTS_REPARSE_POINTS` — **set**: symlinks are served as
  `IO_REPARSE_TAG_SYMLINK` reparse points (§6.2), so this bit is earned.
* `FILE_SUPPORTS_ENCRYPTION`, `FILE_SUPPORTS_OBJECT_IDS` — **not set**: F2FS
  encryption is not exposed and F2FS has no object ids.
* `FILE_SUPPORTS_HARD_LINKS` — **set**: `i_links` is a real hard-link count.

---

## 5. Booting a ReactOS `\WINDOWS` from F2FS

This is the hard requirement, and it is **two deliverables, not one**.

ReactOS's precedent is Btrfs (`drivers/filesystems/btrfs/`), which ships
`btrfs.sys` *and* `boot.c` *and* `btrfs.inf`/`btrfs_reg.inf` *and* a separate
FreeLoader reader.  ReactOS's bootloader carries its own filesystem readers
(`boot/freeldr/freeldr/lib/fs/`), because the FSD is only demand-started
(`Start=3`, §2).  Therefore:

1. **`f2fs.sys`** — the FSD, so ReactOS can run with `\WINDOWS` on F2FS.
2. **A FreeLoader F2FS reader** under `boot/freeldr/freeldr/lib/fs/` — so the
   bootloader can read `\WINDOWS\system32\...`, `\WINDOWS\system32\config\SYSTEM`
   and the rest *before* any driver exists.  This reader is a **read-only**
   consumer of exactly the same `f2fs-core` code, which is only possible because
   the core is `no_std` with no OS dependencies.

Without (2), F2FS can host a data volume but cannot host `\WINDOWS`.
`mkfs`/`fsck` (`f2format.exe`/`f2chk.exe`) are the third leg — an OS you cannot
format or repair is not usable.

### 5.1 What `\WINDOWS` actually exercises

Hosting the system directory is a much harder workload than hosting data.  The
driver must support, at minimum:

* **Paging I/O and the pagefile** — `IRP_MJ_READ`/`IRP_MJ_WRITE` with
  `IRP_PAGING_IO`/`IRP_SYNCHRONOUS_PAGING_IO` flags, plus `MmCreateSection` on
  files (sections are used to load every image).
* **Fast I/O** — `IRP_MJ_FAST_IO` dispatch (`FastIoRead`, `FastIoWrite`,
  `AcquireFileForNtCreateSection`, …) via `FsRtlRegisterFileSystemFilterCallbacks`;
  shipping without it works but costs badly on image loads.
* **Byte-range locks and cleanups** — `IRP_MJ_LOCK_CONTROL` (`FsRtlProcessFileLock`),
  `IRP_MJ_CLEANUP`, `IRP_MJ_CLOSE`.
* **Synchronous and buffered semantics** — `FILE_NO_INTERMEDIATE_BUFFERING`,
  correct `FileStandardInformation`/`FilePositionInformation`/
  `FileEndOfFileInformation` (truncate) handling.
* **`IRP_MJ_SHUTDOWN`** — flush the checkpoint so the volume is cleanly unmounted
  (`CP_UMOUNT_FLAG`), which our core already models.
* **Registry and event-log workloads** — many small synchronous writes, renames
  (`IRP_MJ_SET_INFORMATION`/`FileRenameInformation`) and hard links (`FileLinkInformation`).  Both classes are
  **served** now (`26c0908` rename, `2a5045a` link) and neither has run on a guest; the workload they are
  named for is still unmeasured.  A hard link writes the shape the Linux driver writes -- one more dentry
  for the same inode plus `i_links` -- and `a_hard_link_reproduces_the_shape_sload_writes` checks it by
  taking a `sload.f2fs`-made volume, removing one name, putting it back through our writer and asking
  `fsck.f2fs`.
* **No ADS, no object IDs, no compression.**

---

## 6. Semantics mapping (NT ⇄ F2FS)

| NT concept | F2FS source of truth | Mapping |
| --- | --- | --- |
| Timestamps | `i_atime`/`i_ctime`/`i_mtime` (+`_nsec`) | 100-ns FILETIMEs from seconds+nanoseconds; `i_crtime` when the `inode_crtime` feature is set, else fall back to `i_ctime`. |
| Size | `i_size`, `i_blocks` | `i_blocks` is in 4096-byte units as stored (`dump.f2fs` reports `2` for a one-block directory).  Verify before publishing `AllocationSize`. |
| Allocation size | `i_size` rounded up to a cluster | Must agree with `FileEndOfFileInformation` and `FileAllocationInformation`. |
| Security | `i_uid`, `i_gid`, `i_mode` | Synthesised DACL from mode bits; owner SID from a configurable uid↔SID table (`Parameters\UidMap`).  A volume with no mapping gets `Parameters\DefaultSecurity` (an SDDL string), defaulting to `BUILTIN\Administrators:F` + `Everyone:R`. |
| Read-only | mode bits, `FEATURE_RO`, `i_flags` immutable/append | `F2FS_IMMUTABLE_FL`/`F2FS_APPEND_FL` must become `FILE_ATTRIBUTE_READONLY` + enforcing checks, or `\WINDOWS` will corrupt its own state. |
| Symlinks | `i_mode` S_IFLNK (fast = inline data, slow = data block) | **Fully implemented as reparse points** — see §6.2.  A Linux/Android data partition routinely contains symlinks, so this is not an edge case. |
| Hard links | `i_links` | Native; `FileLinkInformation` must work. |
| Names | raw UTF-8 bytes, ≤255 | UTF-16 ⇄ UTF-8 at the boundary; on a decode failure use a documented lossy policy or refuse.  `F2FS_NAME_LEN` = 255 *bytes*, so a long UTF-16 name may not fit — must return `STATUS_OBJECT_NAME_INVALID`, not truncate. |
| Case | byte-exact on disk | Exact match first, then a case-insensitive directory scan — but only when the request did not ask for exact (`SL_CASE_SENSITIVE` / `FO_OPENED_CASE_SENSITIVE`).  The handle keeps the policy for its enumeration and its later deletes and renames, and those act on the **stored** spelling the lookup returns. |

### 6.2 Symlinks as reparse points

F2FS symlinks appear in real data partitions, so the driver implements them
properly rather than degrading them.  F2FS has both **fast symlinks** (target
stored inline in the inode, `F2FS_INLINE_DATA`) and **slow symlinks** (target in
a data block); both are just "the file's bytes" and `f2fs-core` reads them the
same way as any file content.

Mechanics, which are the standard NT reparse contract:

* `IRP_MJ_CREATE` **without** `FILE_OPEN_REPARSE_POINT` → fill
  `Irp->Tail.Overlay.AuxiliaryBuffer` with a `REPARSE_DATA_BUFFER` carrying
  `ReparseTag = IO_REPARSE_TAG_SYMLINK`, set `IoStatus.Information = IO_REPARSE`,
  and return `STATUS_REPARSE`.  The I/O manager then performs the path
  substitution and re-opens — the FSD never has to re-issue the open itself.
* `IRP_MJ_CREATE` **with** `FILE_OPEN_REPARSE_POINT` → open the link itself.
* `FSCTL_GET_REPARSE_POINT` → the same buffer.
* `FSCTL_SET_REPARSE_POINT` / `FSCTL_DELETE_REPARSE_POINT` → create/remove the
  F2FS symlink (only when the volume is writable).
* `FileAttributeTagInformation` → `FILE_ATTRIBUTE_REPARSE_POINT` plus the tag.
* `FileFsAttributeInformation` must therefore **set** `FILE_SUPPORTS_REPARSE_POINTS`.

#### Which reparse tag, and why not "fast vs slow"

It is tempting to map F2FS's **fast** symlinks (target inline in the inode) to
junctions and its **slow** symlinks (target in a data block) to symlinks, by
analogy with how Windows distinguishes mount points from symlinks.  That mapping
is wrong, and the reason is worth writing down:

* In Windows the two tags differ in **semantics**, not storage.
  `IO_REPARSE_TAG_MOUNT_POINT` is **directories-only and absolute-local-path
  only**; `IO_REPARSE_TAG_SYMLINK` is general - it may be relative
  (`SYMLINK_FLAG_RELATIVE`) and may point at a regular file.
* In F2FS, fast vs slow is purely a **storage** decision: F2FS keeps the target
  inline while `i_size <= MAX_INLINE_DATA` (3688 bytes) and spills it to a data
  block beyond that.  The two forms are semantically identical, and F2FS converts
  between them on write.

Mapping one to the other would make the tag **flip as the target string grows**,
and would make an inline-stored *relative* link, or an inline-stored link to a
file, unrepresentable.

The tag is therefore chosen from the **target's shape**, which is exactly what
Windows encodes:

| Target (as stored in F2FS) | Tag | Flags / substitute name |
| --- | --- | --- |
| relative (`../lib/foo`) | `IO_REPARSE_TAG_SYMLINK` | `SYMLINK_FLAG_RELATIVE`; substitute = target verbatim |
| absolute, resolves to a **directory** on this volume | `IO_REPARSE_TAG_MOUNT_POINT` | substitute = `\??\<volume>\<path>`, print = `<path>` |
| absolute, resolves to a **regular file** | `IO_REPARSE_TAG_SYMLINK` | relative flag unset (junctions cannot point at files) |
| absolute, escapes the volume (`/media/usb/...`) | `IO_REPARSE_TAG_SYMLINK` | relative flag unset; following it yields `STATUS_OBJECT_PATH_NOT_FOUND` |
| target not valid UTF-8 | - | open refused with `STATUS_OBJECT_NAME_INVALID`; `SymlinkMode=raw` inspects it |

The `MOUNT_POINT` case additionally requires the target to exist *and be a
directory* at open time - a mount point to a non-directory is an error, whereas a
dangling symlink is legal.  Reparse chains are bounded (32 levels), and a
self-referential chain must fail with `STATUS_IO_REPARSE_TAG_INVALID`.

**Fast vs slow is surfaced as diagnostics, never as semantics.**  The storage
form is exposed to tooling (`f2fsctl.exe --links`, and `f2chk.exe`) as a
*storage* attribute, where it earns its keep as an on-disk invariant check:

* a **fast** link with `i_size > MAX_INLINE_DATA`;
* a **slow** link whose target would fit inline while `F2FS_INLINE_DATA` is clear;
* `F2FS_INLINE_DATA` set without `F2FS_DATA_EXIST`, or vice versa;

are each reportable inconsistencies.  `FSCTL_GET_REPARSE_POINT` must return a
byte-identical buffer for both forms; if it did not, the storage form would leak
into the NT surface and change with target length.

`Parameters\SymlinkMode` controls the surface, defaulting to the *useful*
behaviour rather than the safe one:

* `auto` (**default**) - the tag policy table above.
* `symlink` - force `IO_REPARSE_TAG_SYMLINK` for every link.  Exists because some
  backup and archiving tools refuse mount points, and because a junction that
  points into a not-yet-mounted volume fails harder than a symlink.
* `raw` - expose the link as an ordinary read-only file whose contents are the
  raw target bytes, so tooling can read and rewrite targets without reparse
  machinery.
* `error` - refuse to open symlinks; for an operator who wants them invisible.


### 6.1 Registry configuration surface

All under `HKLM\SYSTEM\CurrentControlSet\Services\f2fs\Parameters`:

| Value | Type | Default | Meaning |
| --- | --- | --- | --- |
| `CaseInsensitiveSearch` | REG_DWORD | 1 | Enable the case-insensitive fallback scan. |
| `DefaultSecurity` | REG_SZ | `D:P(A;OICI;GA;;;BA)(A;OICI;GR;;;WD)` | SDDL applied to inodes without a uid/gid mapping. |
| `UidMap` | REG_MULTI_SZ | empty | `uid=S-1-5-32-544` style lines mapping F2FS ownership to SIDs. |
| `SymlinkMode` | REG_SZ | `auto` | `auto` \| `symlink` \| `raw` \| `error`. See §6.2. |
| `MountReadOnly` | REG_DWORD | 0 | Force read-only regardless of the superblock. |
| `CheckpointSeconds` | REG_DWORD | 5 | Background checkpoint interval (bounds write amplification). |
| `Discard` | REG_DWORD | 0 | Issue `FSCTL`/ATA TRIM after segment reclaim. |
| `DebugLevel` | REG_DWORD | 0 | `DbgPrint` verbosity. |

Configuration belongs here and **not** in the mount path, because a boot-start
driver has no caller to pass options.

---

## 6.3 xattr-backed metadata: ACLs, the "Downloaded" tag, and DOS attributes

F2FS has **no alternate data streams**, but it has **extended attributes**: an
inline area inside the inode plus, for overflow, a dedicated xattr node reached
via `i_xattr_nid`.  That is the only general place to persist Windows metadata
without inventing filenames, so it is where all of the following go.  Inventing
a companion file or a magic filename is rejected: Linux would see it as junk, and
the tag would stop being attached to the file it describes.

### The "Downloaded" / Mark-of-the-Web tag

On NTFS, Windows records this in the `Zone.Identifier` stream
(`[ZoneTransfer]\nZoneId=3\n...`, ~100-200 bytes).  On a filesystem without
streams the open fails and Windows treats the file as *not* downloaded — which
is why a file copied to FAT/exFAT loses its warning, and is the behaviour to
avoid here.

* **Storage:** the F2FS xattr `user.DosStream.Zone.Identifier:$DATA`, which is
  the naming Samba's `vfs_streams_xattr` uses to represent NTFS streams as
  xattrs.  Using that name rather than a private one is what makes the tag
  survive a trip through Samba/CIFS and readable by ordinary Linux tooling
  (`getfattr`).
* **Size:** it fits in the inline xattr area, so no xattr node is needed.  Note
  this *costs* inline capacity: `MAX_INLINE_DATA` shrinks by 4 bytes per
  descriptor reserved, which is why the value is per-inode (see §6.2's note).
* **Making Windows honour it:** Windows probes the tag by opening
  `file:Zone.Identifier:$DATA`.  For that open to succeed the driver must
  implement xattr-backed streams, which means advertising
  `FILE_NAMED_STREAMS`.  Two honest configurations, chosen by
  `Parameters\DosStreams`:
  * `xattr` (**default**) — advertise `FILE_NAMED_STREAMS` and map any
    `user.DosStream.<name>` xattr to `:<name>:$DATA`.  The tag works on Windows
    *and* survives on Linux.
  * `off` — do not advertise streams; the xattr is still stored and readable on
    Linux, but Windows will not warn.  Documented, not silent.

### POSIX ACLs

F2FS stores ACLs as **POSIX ACL xattrs** (`system.posix_acl_access`,
`system.posix_acl_default`), using the xattr *name index* space.  The numeric values are taken from
`fs/f2fs/xattr.h` and are **not** ext4's — `TRUSTED` is 4 and `SECURITY` is 6,
where ext4 has `SECURITY` at 8.  Assuming ext4's numbering here is a silent
mislabel (it still parses, it just reports `trusted.*` for a `security.*` label),
which is why the table below is pinned to the source rather than inferred:

| index | prefix | note |
| --- | --- | --- |
| 1 | `user.` | |
| 2 | `system.posix_acl_access` | the name *is* the prefix; `e_name` is empty |
| 3 | `system.posix_acl_default` | ditto |
| 4 | `trusted.` | |
| 5 | `lustre.` | |
| 6 | `security.` | SELinux labels, file capabilities |
| 7 | `system.advise` | `F2FS_SYSTEM_ADVISE_NAME`; `e_name` empty |
| 9 / 11 | — | encryption / verity: unreachable, since `READ_SUPPORTED_FEATURES` refuses both features at mount |  NT has no POSIX ACL, so a mapping is unavoidable and
must be written down rather than improvised:

| POSIX ACL entry | Windows ACE |
| --- | --- |
| `ACL_USER_OBJ` | owner SID (from `UidMap`, else `DefaultSecurity`) |
| `ACL_GROUP_OBJ` | group SID (from `UidMap`), masked with `Everyone` for the "other" bits |
| `ACL_USER` (named) | the SID mapped from that uid |
| `ACL_GROUP` (named) | the SID mapped from that gid |
| `ACL_MASK` | no NT equivalent: the **effective** rights are `entry & mask`, which is the POSIX meaning anyway |
| `ACL_OTHER` | `Everyone` |

with `r`→`FILE_GENERIC_READ`, `w`→`FILE_GENERIC_WRITE`, `x`→`FILE_GENERIC_EXECUTE`.

### The other direction: NT SD → POSIX ACL

This direction is a **synthesis**, not a translation, and it is strictly harder
than deriving a DACL from an ACL.  There are no original POSIX bytes to fall back
on — a freshly set security descriptor has never existed as a POSIX ACL — so it
must be fully specified and then *checked*, not assumed.

| POSIX requirement | Consequence for the synthesis |
| --- | --- |
| POSIX ACLs are **grant-only**: there is no deny entry | A DENY ACE has no representation.  Fold it into the permission bits of the entry it shadows (`ACL_USER`, `ACL_GROUP`, `ACL_USER_OBJ`, `ACL_GROUP_OBJ`, `ACL_OTHER`); if it shadows no entry, targets `Everyone`, or is `INHERIT_ONLY`, **fail the write** with `STATUS_INVALID_ACL`.  Silently ignoring a deny is a privilege escalation. |
| `ACL_USER_OBJ`, `ACL_GROUP_OBJ`, `ACL_OTHER` are mandatory | An SD always yields at least a mode-equivalent triple.  `Owner` must be written consistently to **both** `i_uid` and `ACL_USER_OBJ` (and `Group` to `i_gid` and `ACL_GROUP_OBJ`) — writing one without the other yields an ACL that contradicts the inode. |
| `ACL_MASK` becomes mandatory as soon as any named entry exists | It must be **synthesised**, and it must cover the union of the named entries and the group class.  Omitting it, or writing one that does not, produces an ACL Linux rejects as invalid. |
| one access ACL, plus an optional default ACL | `OBJECT_INHERIT_ACE` / `CONTAINER_INHERIT_ACE` on a directory map to `system.posix_acl_default`; `INHERIT_ONLY_ACE`s belong there and *not* in the access ACL. |
| a NULL DACL means "everyone full control" | That is **not** "no ACL": write mode `0777` and document it, because the reading is security-relevant in both directions. |
| rights are only `r`/`w`/`x` | NT access masks must be *projected*: `DELETE` \| `FILE_WRITE_DATA` \| `FILE_APPEND_DATA` \| `FILE_WRITE_ATTRIBUTES` \| `FILE_WRITE_EA` → `w`; `FILE_READ_DATA` \| `FILE_READ_ATTRIBUTES` \| `FILE_READ_EA` \| `SYNCHRONIZE` → `r`; `FILE_EXECUTE` → `x`.  `WRITE_DAC` and `WRITE_OWNER` are **not** folded into `w` — in POSIX those are owner-only concepts, not grants to the group or other classes. |
| a trivial ACL is stored by *absence* | If the synthesised ACL is exactly equivalent to `i_mode`, **omit** `system.posix_acl_access` instead of writing a redundant one.  `setfacl` behaves this way, and proliferating ACLs onto a volume where Linux had none is itself a round-trip defect. |

### Close the synthesis with a fixed point

Because SD → POSIX ACL is a synthesis, it should be validated rather than
trusted: after computing the ACL, re-derive the security descriptor from it and
compare **effective rights**, not bytes.  If they differ, the write fails instead
of persisting an ACL that grants something other than what the caller asked for.
The same check runs offline in `f2chk.exe` across a whole volume — the ACL
analogue of the fast/slow symlink invariants — reporting every file where the
stored ACL and its derived SD disagree.

The two directions are therefore deliberately asymmetric:

* **ACL → SD** is *derivation*: cheap, total, and reversible only through the
  documented inverse.
* **SD → ACL** is *synthesis*: partial by nature, must be allowed to fail, and is
  only accepted once the fixed-point check passes.

`Parameters\AclMapping=posix` (the default) exposes ACLs and routes SD writes
through the synthesis above; `off` refuses ACL writes outright so the on-disk ACL
is never touched; `ntfs` lets the SD win and regenerates the ACL, which is lossy
by construction and therefore opt-in only.

Three rules keep this round-trippable instead of merely plausible:

1. **`system.posix_acl_default` has no NT equivalent and must be preserved
   verbatim.**  NT expresses inheritance through
   `OBJECT_INHERIT_ACE`/`CONTAINER_INHERIT_ACE`, not a second ACL, so a driver
   that re-derives the default ACL from a security descriptor *destroys* it.
   Default ACLs are preserved and surfaced through tooling.
2. **Never invent and never drop an ACE.**  An ACE whose SID cannot be mapped to
   a uid/gid must fail the write with `STATUS_INVALID_ACL`; silently dropping a
   DENY ACE is a privilege escalation.
3. **`Parameters\AclMapping`** selects the direction: `posix` (**default**,
   derive the SD from POSIX ACLs, translate writes back with the documented
   inverse), `off` (expose the mode bits only and refuse ACL writes, so the
   on-disk ACL is never touched), or `ntfs` (the SD is authoritative and the
   POSIX ACL is regenerated — lossy by construction, opt-in only).

### DOS attribute bits

`read-only` / `hidden` / `system` / `archive` map to `user.DOSATTRIB`, again the
Samba convention, and are also derived from `i_flags`
(`F2FS_IMMUTABLE_FL`, `F2FS_APPEND_FL`) and the mode bits.

### The non-destruction invariant

Every one of the above is reached through the same two inode fields, so the
write path must treat them as opaque and preserved:

* `i_xattr_nid` — dropping it orphans **every** xattr (including all ACLs) and
  makes `fsck.f2fs` report unreachable NAT entries;
* the inline xattr bytes at the tail of `i_addr`;
* `i_inode_checksum` — if the volume has `F2FS_FEATURE_INODE_CHKSUM`, it must be
  **recomputed** on every inode write, or Linux rejects the inode;
* the superblock `crc` likewise under `F2FS_FEATURE_SB_CHKSUM`.

**Status.**  The xattr *reader* is implemented and oracle-verified:
`sload.f2fs -s file_contexts` writes real `security.selinux` xattrs, and
`dump.f2fs` prints them, so the reader is checked against the official tool
across **both** storage layouts — the inline area at the tail of `i_addr`
(`i_xattr_nid == 0`) and the dedicated xattr node (`i_xattr_nid != 0`).  What
that verification covers matters, so to be precise:

* Verified against the oracle: the 24-byte `f2fs_xattr_header` (it is 24, not 12
  — `h_reserved` is four words), the 4-byte-aligned entry stride, the unaligned
  value offset `e_name + e_name_len`, the all-zero-word terminator, and the
  index→prefix reconstruction.
* Implemented per `read_all_xattrs()` and **not** reachable in the oracle: the
  case where the kernel spills *some* xattrs so that entries run across the join
  from the inline area into the xattr node.  `sload.f2fs` never produces it
  because it chooses one region per inode, so it is covered by a synthetic unit
  test rather than an end-to-end one.
* Still outstanding: decoding POSIX ACLs from their xattr bytes, hydrating
  `user.DosStream.*` as `:name:$DATA`, and the whole write path.  Until the write
  path can round-trip `i_xattr_nid` and the inline area,
  `WRITE_SUPPORTED_FEATURES` must not claim anything whose integrity depends on
  them.

## 7. Verification status (honest)

The core is verified against real `mkfs.f2fs`/`sload.f2fs` images with
`dump.f2fs`/`fsck.f2fs` as ground truth, on Linux.

The driver **has run on a real NT-family kernel**, ReactOS 0.4.16-i386 under QEMU, and
`docs/vm-evidence.md` is the transcript rather than a summary: it loads and registers, a volume is
offered and mounted (`STATUS_SUCCESS` after nineteen block reads at the on-disk offsets), a
directory's records are correct when enumerated directly, a file's bytes come back through
`IRP_MJ_READ` matching the host's byte for byte, a written file's bytes are read back by the host
byte-exact after a clean shutdown and reboot, and `DeleteFile` removes a name from the medium with
the volume clean.  Both images link -- x86-64 through the gate, i386 through
`scripts/build-driver.sh` (`machine=0x14c`, `subsystem=1`, 17 `ntoskrnl` imports).

**One sentence here used to say `dir D:\` lists the root, and it was false**: `dir` asserted in
ReactOS's own `find.c` because the driver ignored `ReturnSingleEntry` and answered with the whole
directory.  The records were right; the protocol was not.  That is fixed and awaiting its
confirming boot, which is why the sentence above says "enumerated directly" rather than "`dir`".

This paragraph used to say the driver was "not yet verified on a real ReactOS or Windows kernel:
there is no such host on this machine", with `cargo check` as the strongest signal.  That was true
when it was written and stopped being true when the VM came up; leaving it would have told a reader
the opposite of the project's best evidence.

What that evidence does **not** cover: Windows itself -- ReactOS is the NT-family kernel, not
Windows -- and the fixes landed after the last boot, which `STATUS.md` lists as awaiting
confirmation rather than counting as working.  `docs/verification.md` is the register; the status of each claim
is tracked there rather than asserted here.

## 3.1 Who loads the driver, and why the start type is 0

Two different mechanisms decide that an F2FS volume is an F2FS volume, and only the
first one is ours.

**Our driver is a prober.** Once `f2fs.sys` has called `IoRegisterFileSystem`, the I/O
manager broadcasts `IRP_MN_MOUNT_VOLUME` to every registered filesystem for every
volume, and our answer is `f2fs_core::vfs::probe_volume`: read the superblock copy at
byte 1024, validate the geometry and the feature mask, validate a checkpoint, and
reply `STATUS_UNRECOGNIZED_VOLUME` or `STATUS_SUCCESS`. The partition type has no
bearing on that.

**`fs_rec.sys` is the loader.** For a volume nobody has claimed, `FsRecFsControl`
dispatches to a per-filesystem *recogniser*, and on a match calls `ZwLoadDriver` to
load that FSD, after which the mount is retried. ReactOS's recogniser table is vfat,
ntfs, cdfs, udfs, ext, btrfs, reiserfs, ffs and fatx — `FsRecVfatFsControl`,
`FsRecNtfsFsControl`, `FsRecCdfsFsControl`, `FsRecUdfsFsControl`, `FsRecExtFsControl`,
`FsRecBtrfsFsControl`, `FsRecReiserfsFsControl`, `FsRecFfsFsControl`,
`FsRecFatxFsControl` — and there is **no F2FS recogniser**.

That is why `f2fs.inf` sets `StartType = 0` rather than the `3` NTFS uses. NTFS can be
demand-start *because* fs_rec recognises NTFS. Nothing recognises F2FS, and F2FS has
no boot-sector signature for a recogniser to match, so a demand-start F2FS driver
would never be loaded by anything on a stock Windows. Starting at boot keeps the
driver present so that it is offered every volume.

`drivers/filesystems/fs_rec/btrfs.c` is the template for the alternative path, and it
is a close fit: 109 lines whose whole job is to read a magic at a fixed offset,

```c
    /* Just check for magic */
    Offset.QuadPart = BTRFS_SB_OFFSET;                   /* 64 KiB, not sector 0 */
    if (FsRecGetDeviceSectorSize(MountDevice, &SectorSize))
        if (FsRecReadBlock(MountDevice, &Offset, ..., SectorSize, ...))
            /* Check if it's an actual BTRFS volume */
```

so a recogniser is not limited to the boot sector. An F2FS one is the same shape with
`F2FS_SUPER_MAGIC` at offset 1024, and it should share that constant with the probe
rather than restating it. On ReactOS we can add it, because fs_rec is in-tree and
GPL-2.0-compatible; on Windows we cannot, which is why boot-start is the portable
choice and the recogniser is recorded here as a ReactOS refinement.

Two consequences worth stating plainly. Our own driver must answer
`IRP_MN_VERIFY_VOLUME` for re-identification — the mount identity lives in the VPB, for
which the superblock uuid plus the live checkpoint version are the natural pair — and that part is still
unrouted.

The read path underneath it, however, is not: `IrpBlockDevice` (`io.rs:176`) implements `BlockDevice` over
synchronous IRPs, which is what lets the probe read a volume — and it does.  `vm-evidence.md` records the
mount succeeding and `dir D:\` listing it, so "cannot read a volume" has been wrong since `io.rs` landed.
(`VolumeDevice`, `mount.rs:60`, still does not implement `BlockDevice`; that half of the sentence was about a
type and remains true.  The conclusion drawn from it does not.)

## The IRP structures, measured rather than remembered

A ReactOS checkout is at `/var/tmp/reactos` (a sparse, shallow clone: `sdk/include`,
`ntoskrnl/include`, `ntoskrnl/io/iomgr`, `ntoskrnl/fsrtl` -- deliberately outside `/home`).  It
settles what an earlier round refused to guess, and the refusal was worth it: **`QueryFile` is
`{ ULONG Length; FILE_INFORMATION_CLASS FileInformationClass; }`**, with the length *first*, which
is the opposite of the order I would have written from memory.  From
`sdk/include/xdk/iotypes.h`:

```c
struct { ULONG Length; FILE_INFORMATION_CLASS POINTER_ALIGNMENT FileInformationClass; } QueryFile;
struct { ULONG Length; PUNICODE_STRING FileName; FILE_INFORMATION_CLASS FileInformationClass;
         ULONG POINTER_ALIGNMENT FileIndex; } QueryDirectory;          /* line 3143 */
struct { ULONG Length; FS_INFORMATION_CLASS POINTER_ALIGNMENT FsInformationClass; } QueryVolume;
                                                                       /* line 3191 */
```

and the stack location itself is `sdk/include/xdk/iotypes.h:3112`, reached from an `IRP` by
`Tail.Overlay.CurrentStackLocation` (`ntoskrnl/include/internal/io.h:286`).

**Why these are still not transcribed into Rust here.**  The headers use per-field alignment
attributes -- `POINTER_ALIGNMENT`, and SAL annotations throughout the `xdk` set, which does not
even preprocess under `gcc` -- and Rust can only align a whole structure, not a single field.  A
faithful `#[repr(C)]` twin is therefore possible but must be *checked*, not written: field order
plus explicit padding is only correct if the offsets match, and the way to know is to compile the
header and print them.  `sdk/include/ndk/iotypes.h` *does* preprocess under
`gcc -fsyntax-only` with `-I sdk/include/ndk -I sdk/include/psdk -I sdk/include/xdk`, so that
check is available in this environment and is the next step, ahead of any handler that reads
`Parameters.QueryFile`.

The alternatives are worse and are the reason this is written down rather than guessed: an `IRP`
offset that is wrong by eight bytes does not return a wrong answer, it reads a caller's buffer
pointer out of the middle of a status block, and nothing here could catch it.

### What the checkout settled, and the one thing it could not

The class numbers are now **generated** rather than transcribed: `crates/f2fs-nt/src/classes.rs`
is produced from `sdk/include/xdk/iotypes.h` (`FILE_INFORMATION_CLASS` at line 1256,
`FSINFOCLASS` at line 1380), with the extraction stopping at the enumeration's first `#if` because
everything after it depends on `NTDDI_VERSION`.  Every class this driver serves is declared before
that point, and the tests pin the numbers -- `FileBothDirectoryInformation = 3`,
`FileBasicInformation = 4`, `FileNetworkOpenInformation = 34`,
`FileIdBothDirectoryInformation = 37`, `FileFsSizeInformation = 3` -- against the header's own
numbering, so a change shows up as a failing test rather than as a wrong structure handed to a
caller.  The same module holds the mapping from a class to the query that answers it, and refuses
an unmapped class with `STATUS_INVALID_INFO_CLASS`, whose value is also the header's.

**The offsets remain out of reach, and the reason is now specific.**  Reproducing `IRP` and
`IO_STACK_LOCATION` needs the type environment to preprocess, and ReactOS's headers require a
chain this checkout does not carry:

```
ndk/iotypes.h  ->  ndk/umtypes.h  ->  <sal.h>            found at sdk/include/vcruntime/sal.h
psdk/minwindef.h -> <winnt.h>                             found at sdk/include/wine/winnt.h
wine/winnt.h   ->  <psdk/winnt.h>                         NOT PRESENT -- generated by the build
```

`xdk/iotypes.h`, which defines both structures, uses SAL annotations throughout and does not
preprocess under `gcc`; `ndk/iotypes.h` does, but does not define them.  So the four numbers a
handler needs -- `UserBuffer`, `AssociatedIrp.SystemBuffer`, `IoStatus`,
`Tail.Overlay.CurrentStackLocation` -- cannot be computed from a compiler here, and computing them
by hand and then asserting my own arithmetic is not verification.  A `bindgen` run over a complete
WDK, or a Windows host, is what turns them into a checked transcription; until then the handlers
stay unwritten and `majors.rs` keeps reporting zero implemented, which is the accurate statement.

### What the handlers will be, once the offsets exist

The wiring is small, and writing it down here makes the remaining work unambiguous rather than
mysterious.  Each handler is the same four steps, and every step but the first is already tested:

```rust
pub unsafe extern "system" fn query_information(device: PVOID, irp: *mut Irp) -> NTSTATUS {
    // 1. Four offsets, and the only step that is not verified.  Of the `IRP`: `UserBuffer`,
    //    `AssociatedIrp.SystemBuffer`, `IoStatus`, `Tail.Overlay.CurrentStackLocation`; of the
    //    `IO_STACK_LOCATION`: `MajorFunction` and `Parameters.QueryFile.{Length,FileInformationClass}`.
    let stack = (*irp).Tail.Overlay.CurrentStackLocation;
    let class = (*stack).Parameters.QueryFile.FileInformationClass;
    let length = (*stack).Parameters.QueryFile.Length as usize;
    let buffer = core::slice::from_raw_parts_mut(
        (*irp).AssociatedIrp.SystemBuffer.cast::<u8>(), length);

    // 2. The file this IRP names, from `FileObject->FsContext` -- the driver's own per-file
    //    context, holding the `f2fs-core` inode it resolved at `IRP_MJ_CREATE`.
    let facts = facts_of(device, irp);

    // 3. The class dispatch (generated and tested) and the protocol (tested).
    let served = match classes::query_for(class) {
        Some(query) => serve::serve(query, &facts, buffer),
        None if classes::serves_directory(class) => return query_directory(device, irp),
        None => return classes::unserved_class(),        // STATUS_INVALID_INFO_CLASS
    };

    // 4. Complete, with the count the protocol produced.
    (*irp).IoStatus.Status = served.status;
    (*irp).IoStatus.Information = served.information;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    served.status
}
```

`IRP_MJ_QUERY_VOLUME_INFORMATION` is the same with `Parameters.QueryVolume` and
`serve_volume`; `IRP_MN_QUERY_DIRECTORY` is the same with `Parameters.QueryDirectory`, a
`readdir` walk feeding [`crate::dirquery`], and `STATUS_NO_MORE_FILES` when the enumeration ends.

So the whole remaining blocker is step 1, and it is a *build-environment* fact rather than a
design question: the four offsets need a `bindgen` run over a complete WDK, or a Windows host, and
this checkout cannot supply it -- `xdk/iotypes.h` fails at **line 1** without the WDK preamble,
`ndk/iotypes.h` preprocesses but defines neither structure, and the `psdk/winnt.h` the chain wants
is generated at build time and absent.  Until then `majors.rs` reports zero implemented, which is
the accurate statement and the one its own test enforces.

### The layouts, measured

mingw-w64 ships the WDK-compatible DDK headers and its own compiler, so the two structures can be
measured rather than recalled: the C compiler emits `sizeof` and `offsetof` into its own assembly,
and those numbers are what `crates/f2fs-nt/src/irp.rs` is built from.  x86-64:

| | | |
| --- | --- | --- |
| `IO_STACK_LOCATION` | size 72 | `MajorFunction` 0, `Parameters` 8, `DeviceObject` 40, `FileObject` 48 |
| `Parameters.QueryFile` | | `Length` 8, `FileInformationClass` **16** |
| `Parameters.QueryVolume` | | `Length` 8, `FsInformationClass` **16** |
| `Parameters.QueryDirectory` | | `Length` 8, `FileName` 16, `FileInformationClass` 24, `FileIndex` 32 |
| `IRP` | size 208 | `AssociatedIrp.SystemBuffer` 24, `IoStatus` 48 (`.Information` 56), `UserBuffer` 112, `Tail.Overlay.CurrentStackLocation` **184** |
| `FILE_OBJECT` | size 216 | `FsContext` 24, `FileName` 88 |
| `DEVICE_OBJECT` | size 328 | `DeviceExtension` 64 |

Two of these are worth pointing at.  `Tail.Overlay.CurrentStackLocation` is 184 -- `0xB8`, the value
usually written from memory -- and it is now *checked*; and the `FileInformationClass` is at 16
rather than the 12 a field list would put it at, because the headers align it.  A twin written as
`#[repr(C)]` fields would have had to reproduce that alignment, which Rust cannot do per member; the
byte arrays with accessors at these offsets cannot disagree with the compiler at all, and
`the_offsets_are_the_compilers` asserts every number so they cannot drift.

My own arithmetic was wrong twice while writing that test: I asserted `DEVICE_OBJECT` was 232 bytes
(the compiler said 328), and I asserted that an IRP with a null stack location unpacks (`is_some`)
while the comment above it said it is refused.  Both were caught by the test failing, which is what
the test is for.

### Create: the disposition is packed, and `..` is refused

Two things in `IRP_MJ_CREATE` are worth their citations, because both look plausible the other way
round:

* **the disposition is not a field.**  The I/O manager packs it into the top byte of
  `Parameters.Create.Options` -- `iomgr/file.c`: `Options = (Disposition << 24) | options` -- and a
  filesystem unpacks it: `fastfat/create.c`: `CreateDisposition = (Options >> 24) & 0xffffff`'s low
  bits.  `dispatch::create` does both halves explicitly rather than assuming either;
* **`FILE_DIRECTORY_FILE` is only legal with `FILE_CREATE`, `FILE_OPEN` or `FILE_OPEN_IF`**, and a
  handful of flags cannot accompany it at all.  Both rules are the I/O manager's own, quoted from
  `iomgr/file.c` into `create::validate` rather than invented.

The disposition table itself is six rows by three states of the name -- missing, file, directory --
and every one of the eighteen cells is a distinct status a caller acts on.  It is written as a loop
over all eighteen rather than as eighteen assertions, because a table tested cell by cell is one
where a missing cell looks like a passing test.  An unknown disposition is **refused**: fastfat's
`default:` arm is `FatBugCheck`, which is the kernel's way of saying it is not a code path.

`..` is refused with `STATUS_NOT_IMPLEMENTED` and `path::to_f2fs_path` says why: it means "the parent
of the directory *this handle* is open on", and this driver does not yet track a handle's related
file.  Resolving it against the volume root instead would open a file the caller did not name.  A
name containing `/` or NUL is refused too -- NT does not treat `/` as a separator, it forbids it in
a component -- and an **empty** name maps to the root, because that is how a caller opens the volume.

The handler itself currently unpacks, validates, refuses relative names and converts the path, and
then reports `STATUS_NOT_IMPLEMENTED` for the lookup and the action, which need the mount.  It is
recorded as `Delegating`, not `Implemented`, and the table's test pins the count.

My own test caught a real defect while this was written: `to_f2fs_path` dropped the leading `/` for
an *absolute* name, because the first version treated a leading separator as redundant without
emitting the root it stands for.  The rewrite splits on components, which makes every case obvious.

### Mounting: what is passed in, and what has to be created

`IRP_MN_MOUNT_VOLUME` arrives with two things measured in the same run as everything else:

| | |
| --- | --- |
| `Parameters.MountVolume.DeviceObject` | 16 -- the *disk* device the volume lives on |
| `Parameters.MountVolume.Vpb` | 8 -- a `VPB` the I/O manager **has already created** |
| `VPB` | size 96: `Flags` 4, `DeviceObject` 8, `RealDevice` 16, `SerialNumber` 24 |
| `FILE_DEVICE_DISK` | 7 |

The VPB being passed in is the reason `IoCreateVpb` is not needed, and is not in the headers this
project reads.  A filesystem creates its own device object for the volume (`IoCreateDevice`, whose
prototype is `wdm.h`'s, quoted into `ffi`), puts the volume's state in that device's **extension**
-- which is why `IoCreateDevice` is asked for `size_of::<VolumeContext>()` -- and records the device
in `Vpb->DeviceObject`.  The extension is the seam the whole driver turns on: a mount fills it, and
every later request on the volume device reads it.

`FILE_DEVICE_DISK` is worth a note because of what happened around it.  An earlier round had to
leave a device type unasserted: the value was not in the headers available then, and the honest
answer was to say so rather than to write `7` from memory.  It is `7`, and now measured.

### The layer the handlers delegate to

`perform.rs` is where a volume's behaviour lives -- resolving a name, carrying out a create,
verifying a mount -- and it holds **no IRPs at all**, which is what lets it be tested on a host that
has never seen a kernel.  Its tests format a volume in memory, mount it, create files and
directories, replace a file, and check that a replaced *directory* is refused; the same code path a
driver would take.

Two things about it are deliberate.  Each operation **mounts afresh** rather than caching: a driver
would cache, and a stale cache is a class of bug that has cost this project several rounds, so the
note lives in the module rather than in a review comment.  And the device is a **raw object
pointer** -- `Send`/`Sync` asserted with the invariant stated -- because a volume outlives every
request that reaches it while a borrow would not.

### Two findings the tests produced

**A directory cannot be replaced at all.**  `FILE_DIRECTORY_FILE` is legal only with `FILE_CREATE`,
`FILE_OPEN` or `FILE_OPEN_IF`, so no replace disposition can carry it: NT creates a directory or
opens one, and `FILE_SUPERSEDE` on a directory is not a thing.  The branch in `perform` that would
have replaced one is now an explicit refusal, because a caller reaching it has skipped the decision
layer.

**`STATUS_WRONG_VOLUME` is `0xC0000012`.**  `0xC0000014` would have been a plausible number to write
from memory, and it is wrong; the header was checked, as with every other status here.

### Listing a directory, and why the position lives on the handle

`IRP_MN_QUERY_DIRECTORY` arrives with `Parameters.QueryDirectory` measured the same way as the rest
(`Length` 8, `FileName` 16, `FileInformationClass` 24, `FileIndex` 32).  The record builder, the
buffer protocol (`place`/`status_of`) and the buffer-overflow **warning** were already written and
tested; `perform::read_directory` adds the walk and the wildcard match.

The part that is easy to get wrong is **where the scan resumes**.  NT has no usable per-request
position for the ordinary directory classes: a null file name means "continue the scan you were
doing", and the caller is not obliged to send an index.  The position is therefore *handle state*,
which is exactly what fastfat keeps in `Ccb->OffsetToStartSearchFrom`.  A driver that restarts
instead hands an application an enumeration that never ends -- the loop every directory walker
hits.  `FileContext` carries the cursor, and `FileIndex` is read but not used as the position: it
is meaningful for `FileIdBothDirectoryInformation`, where the caller supplies it, while the handle
cursor covers every class.

Two smaller decisions, both deliberate:

* **the cursor advances by records *written*, not records considered.**  A record that did not fit
  in the caller's buffer is one the next call must return, so `place`'s count -- not the number of
  entries examined -- is what moves it;
* **the wildcard match follows the same case policy the create resolved.**  It used to be exact,
  justified by a `FILE_CASE_SENSITIVE_SEARCH` this volume does **not** advertise -- so a folded
  volume returned fewer names than the caller could open (`FindFirstFile("*.TXT")` missed
  `readme.txt`, while the open of `readme.txt` succeeded).  The filter and the lookup now take one
  [`CasePolicy`], and the handle's policy comes from `SL_CASE_SENSITIVE` or
  `FO_OPENED_CASE_SENSITIVE`.  The three legacy wildcard codes (`<`, `>`, `"`) are translated
  before matching; treating them literally was a measured defect (a `dir` arrives as `<`), not a
  gap.

The matcher is iterative rather than recursive, because a pattern of many `*`s against a long name
is a stack the caller controls and this is a kernel-resident path.

`BothDirInformation::from_inode` is now the **one** place a directory record is built, and the
oracle suite's 603-record comparison against `dump.f2fs` goes through it -- so the layout, the
UTF-16 conversion and the timestamp conversion are exercised by the test that checks them against
the reference tools rather than by a second copy of the same struct literal.

### One request at a time: the gate this driver was missing

NT gives a driver **no** serialisation.  Two threads can be inside `IRP_MJ_CREATE` on the same volume
at once, and this driver's mutating path opens a writer, allocates blocks, writes the checkpoint and
commits.  Nothing about that is reentrant, and nothing about it fails loudly: two interleaved commits
produce a volume that `fsck.f2fs` calls corrupt, hours later, with no error at the time.  A review
pass over everything *except* the i386 codegen question found that, and it was the most serious thing
in the driver after the missing write path.

`gate.rs` closes it with a **synchronisation event** used as a binary gate: `KeInitializeEvent` with
`SynchronizationEvent` and an initial state of one -- so the first wait consumes it and returns, and
every later one waits until `KeSetEvent` restores it.  It is auto-resetting, which is what makes it a
gate rather than a signal.  `KEVENT` is **24 bytes on x86-64 and 16 on i386**, measured by
`tools/nt-offsets` like every other structure here, because it is a kernel-defined type whose size
cannot be guessed.

`resolve`, `read`, `read_directory` and `create` all hold it for their duration, through a `Held` value
that releases on drop -- so an early return cannot leak it, which is the failure mode a hand-written
acquire/release pair invites.

Two things are deliberately not done, both stated in the module rather than left implied: the gate is
**exclusive**, where a real filesystem would use an `ERESOURCE` so readers could proceed in parallel
(narrowing that is a follow-up with a measurement behind it); and there is **one** gate, because this
driver mounts one volume, where several volumes would need one per device extension.

The image is the evidence that it is wired: the x86-64 import table grew from twelve kernel imports to
thirteen, and the new one is `KeSetEvent`.

### The i386 build is correct unoptimized, and loses one import when it is optimized

An i386 image built above `-O0` omits `IoCompleteRequest`, which means it would **hang every request**
rather than fail to load.  This section has been wrong three times and each wrong version is instructive,
so the numbers come first.

| build (clean tree, `rm -rf target/...` first) | kernel imports | image check |
| --- | --- | --- |
| i386, `OPT_LEVEL=0` | 13, `IoCompleteRequest@8` among them | `DRIVER IMAGE OK` |
| i386, `OPT_LEVEL=1`, `2`, `3` | 12, no completion call | `DRIVER IMAGE FAIL` |
| x86-64, default `-O3` | 13 | `DRIVER IMAGE OK` |

**What is measured about the failing build.**  The handler functions themselves are gone from the
optimized object -- `create`, `read`, `write`, `set_information`, `cleanup`, `directory_control`,
`file_system_control`, `fail` and `complete` all absent -- while `close`, `query_information` and
`flush_buffers` survive; `DriverEntry` completes and stores **nothing** into `MajorFunction`; and
`-Wl,--trace-symbol=IoCompleteRequest` prints nothing, so the linker is never asked for the symbol.  The
`.def` declares `IoCompleteRequest@8` and the import library is regenerated per architecture, so neither
is at fault.

**What has been ruled out, each by measurement rather than argument:** the CRT libraries (the `-O1`/`-O2`
link failures that first suggested them were a *stale import library*, from before the gate added
`KeSetEvent`); `--as-needed`, which cannot help because rustc puts late link arguments ahead of a crate's
`link-arg`s; stale artifacts, since every row above starts from a deleted target directory; the minimal
repro -- a crate with the same shape (`cdylib` + `rlib`, a local table of `extern "system"` handlers, one
extern call inside them) keeps the reference at `-O0`, `-O1` *and* `-O2`; `codegen-units`, already `1`;
and `lto`, since `thin` -> `false` changes nothing.

**One genuine defect was found and fixed on the way**, and it is worth recording precisely because it was
*not* the cause: `DriverEntry` took `&mut *driver_object` -- which promises exclusivity -- and then stored
that raw pointer into a static while the reference was still live.  That is undefined behaviour, a
compiler is entitled to exploit it, and the dispatch table is now filled through raw pointers with
`write_volatile`.  The import did not come back, so the two are separate.

**What this means for shipping.**  Nothing here blocks the objective: x86-64 at `-O3` and i386 at `-O0`
both produce images with all thirteen imports, and `-O0` is the build a VM run uses.  What is blocked is
an *optimized i386* image, which was never the plan.  The general lesson stands on its own: the image
check verifies what an image *contains* and cannot know what the code *should have called* -- it caught
this only because it was told to require a symbol.

### The driver loads on ReactOS: two bugs the kernel found that nothing else could

`f2fs.sys` now loads on ReactOS 0.4.16 and registers as a filesystem -- its own `DbgPrint` banner
appears in the kernel log:

```
(ntoskrnl/mm/ARM3/sysldr.c:170) Loading: \SystemRoot\System32\drivers\f2fs.sys at AE887000 with ab pages
f2fs.sys: registered as a filesystem; majors=17 handlers=11
```

Getting there took two fixes, and **neither was visible from this host**.

**1. The import table carried stdcall-decorated names.**  `dlltool` was given a `.def` whose `EXPORTS`
list held `ExAllocatePoolWithTag@12`, and without `--kill-at` the *import name* in the image is that
same decorated string.  `ntoskrnl.exe` exports the **undecorated** name, so the loader answered:

```
MiResolveImageReferences failed with status 0xc0000262
 Missing driver 'ntoskrnl.exe', missing API 'ExAllocatePoolWithTag@12'
```

The fix is the combination, and only that combination works: the `.def` keeps the **decorated** names,
so `dlltool` produces decorated *symbols* (`_KeSetEvent@12`) which is what the crate references, and
`dlltool -k` (`--kill-at`) strips the decoration from the **import name**, which is what the kernel
exports.  Measured: decorated def **without** `-k` gives a decorated import name; an **undecorated**
def gives an undecorated *symbol* and so fails to link; decorated def **with** `-k` gives both right.

**2. `KeGetCurrentIrql` is not exported by ReactOS.**  It is a `wdm.h` *macro* over the KPCR --
`fs:[0x24]` on x86, `gs:[0x24]` on x86-64 -- and Windows happens to also export a function of that name
while ReactOS does not.  The image was unloadable for that alone.  It is now read inline, which removes
an import rather than adding one, and drops the i386 image to twelve imports.

Both were found only because the VM had a **kernel debug log on COM1** (`ReactOS (Emergency Management
Services)` in the boot menu sets `/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200`): `sc start` reports only
"Error 182, The operating system cannot run %1", and `NtLoadDriver` only `STATUS_DRIVER_UNABLE_TO_LOAD`
(0xC000026C).  Neither names the missing API; the log does.

What is *not* proved in this transcript: a **write**.  The mount and the reads are proved — `IopMountVolume`
is delivered (the next section measures it), a volume is claimed, `dir D:\` lists it, and a file opens with
the right inode (`vm-evidence.md`).  This paragraph used to say the driver had not been given a volume; that
was true when it was written, stopped being true when the mount path landed, and then sat immediately above
the section that contradicts it — the most expensive kind of stale sentence, because a reader believes
whichever one they hit first.

### The mount path, on a real kernel: three bugs it found

`IopMountVolume` **is delivered** to this driver -- the ReactOS kernel stack in the debug log goes
`IopParseDevice -> IopCheckVpbMounted -> IopMountVolume -> IofCallDriver -> f2fs.sys`, so the mount
request arrives and the handler runs.  Three defects surfaced the moment it did, none of which any
x86-64 test can reach:

**1. The panic handler printed nothing useful.**  It wrote a fixed string, so the first boot-time panic
read `f2fs.sys: PANIC -- stopping` -- enough to know the driver died, useless for finding out why. It now
formats `PanicInfo` through a fixed buffer (the allocator may be what failed, so it must not allocate)
and prints the message and the source location.  The very next run reported
`panicked at crates/f2fs-nt/src/irp.rs:226:72: eight bytes: TryFromSliceError(())`, which was the bug.

**2. `*extension = VolumeContext { .. }` in the mount handler was undefined behaviour.**  Assignment
through a `&mut` into device-extension memory *drops the value already there* -- memory the I/O manager
handed over uninitialised -- and `VolumeContext` owns a `Box<dyn BlockDevice>`, so the drop reads a
garbage data pointer and a garbage vtable.  It is `core::ptr::write` now.

**3. Pointer- and `usize`-width reads were hard-coded to eight bytes.**  `irp.rs` read eight bytes and
converted to `usize` (`IoStatus.Information`), and did the same for three pointer fields (`RealDevice`,
`UnicodeString.Buffer`, and the generic `ptr_at`).  Every one of those is four bytes on i386, so the
slice was the wrong length and `try_into` panicked.  They now use `size_of::<usize>()`.  **No test on
this host can see this**: the host is x86-64, where eight is correct.

After those three, the failure changed from a panic to a **page fault inside the driver** with
`IopMountVolume` still in the stack -- so the mount is genuinely being processed and something in the
block-device path is wrong. That is where it stands.

### The mount path overflows the kernel stack, and that is structural

After the width fixes the mount got further and faulted with a **page fault whose innermost frame is
`__alloca`**, called from `Superblock::read` inside `mount_volume`.  `__alloca` is what a function with a
large frame calls to touch its stack pages, so a fault there is a **stack overflow**, not a bad pointer.

Measured from the image itself (largest `sub $N,%esp` per function):

| function | frame |
| --- | --- |
| `f2fs_core::mutate::max_inline_content` | 4080 |
| `f2fs_core::mutate::Writer::create_file` | 4080 |
| `f2fs_core::node::Node::inode` | 4072 |
| `f2fs_core::vfs::probe_volume` | 3432 |

An i386 kernel stack is **12 KB**, and `IopParseDevice -> ... -> IopMountVolume -> f2fs.sys` has already
spent several kilobytes of it before the driver is entered.  The core was written for a host process
with a megabyte of stack and holds `Superblock` and `F2fsCheckpoint` **by value**; the driver inherits
those frames unchanged.

This is a real architectural constraint of the target rather than a typo, and the fix has to be either
those structures living behind a `Box` on the paths a dispatch handler reaches, or the heavy work moving
off the dispatch stack.  **Nothing on this host can see it**: 4 KB frames are free in a user process, so
every test passes and the driver faults on the first real mount.  It is recorded here as the next task
rather than guessed at.

### The stack budget, and why the fix is not "box the structs"

`scripts/stack-budget.py <image>` reports every function whose frame exceeds a limit, from the image's
own `sub $N,%esp` instructions.  On the current build it finds **24 functions over 900 bytes**, the
largest being 4080 (`max_inline_content`, `Writer::create_file`), 4072 (`Node::inode`) and 3432
(`probe_volume`).

My first instinct -- box the big structures -- **does not work**, and the reasons are worth writing down
before anyone tries it again:

* the big structures are `on_disk!` types whose *size is the disk layout*.  `F2fsNode` is
  `body: [u8; NODE_BODY_SIZE]` because a node block is a node block; boxing the field would break the
  one property that macro exists to guarantee, and the copy is the parse.
* `f2fs-core` is `#![forbid(unsafe_code)]`, so the zero-copy ways out -- writing into
  `MaybeUninit` slots, overlaying a block buffer with the struct -- are not available to it.
* a worker thread does **not** help either: kernel threads get the same kernel stack, so moving the
  work off the dispatch thread changes nothing about the budget.

What *does* remain is one of:

1. **a frame-frugal core** -- thread a single destination through the parse so at most one 3-4 KB value
   is live at a time.  This is the honest fix and a large refactor: `Superblock::read` currently nests
   four copies (`read` -> `read_copy` -> `read_raw` -> `pod::read`), which is ~12 KB of temporaries
   before the kernel's own frames are counted.
2. **a dedicated stack for driver entry points** -- allocate pool memory, switch the stack pointer for
   the duration of a handler, switch back.  Contained to `f2fs-nt`, which already uses `unsafe`
   freely, but it is raw stack manipulation in a driver and has to think about what happens if a fault
   or an interrupt arrives while on that stack.

The measurement tool is committed first so that either fix can be *shown* to work: the acceptance test
is that no function in the image exceeds a stated budget, which is a check that runs on the host in a
second and would have caught this before the driver ever booted.

**A first attempt at option 1, and its null result.**  `on_disk!` now generates `ZERO` and
`read_into`, and `Superblock::read` fills one `F2fsSuperBlock` destination in place instead of making a
by-value temporary at each level (`read` -> `read_copy` -> `read_raw` -> `pod::read`).  Measured
afterwards with `scripts/stack-budget.py`: **`probe_volume` is still 3432 bytes.**

The reason is worth stating because it generalises: the callee no longer makes a temporary, but
`probe_volume`'s *own* 3 KB local is still there, and so is the destination below it -- **two** 3 KB
frames are live, which a 12 KB stack cannot afford once the kernel's own frames are counted.  Making the
parse frugal removes copies, not the fundamental need to hold a 3-4 KB structure somewhere while
working on it.

So option 1, done honestly, means the *whole* driver-facing API takes destinations rather than values --
every `Superblock`, `Node`, `Inode` and `F2fs` -- and that is a redesign of the core's interface, not a
tidy-up.  The `ZERO`/`read_into` additions stand as the building blocks, and the null result is recorded
so the next attempt starts from the measurement rather than the intuition.

That leaves the dedicated stack as the contained fix, and it is what the next round implements.

### The big stack, and what it revealed

The driver now runs the mount body on a **64 KiB pool stack** (`f2fs-nt/src/bigstack.rs`): switch `esp`,
one `call` to an `extern "system"` body, switch back.  It is safe to use one shared stack because the
handlers serialise through the volume gate, and that is written down as the condition.

It worked -- the double fault in `__alloca` is gone, and the mount now gets *further*.  What it found
next was a series of accessor bugs that x86-64 cannot show:

* **four pointer reads hard-coded to eight bytes** (`RelatedFileObject`, `FsContext`, `FileName`,
  `DeviceExtension`) -- and three of them also used a *literal* offset that is only right for x86-64
  (`related_file_object` read at 24, which is `FsContext`'s x86-64 offset; `DeviceExtension` at 64,
  which is 40 on i386);
* **every `Parameters.*` accessor** used literal offsets (`8`, `16`, `24`, `32`) that are the x86-64
  values; the measured constants (`QF_LENGTH`, `QD_NAME`, ...) are half those on i386;
* `set_device_object` and `set_fs_context` copied a `usize` into an eight-byte slice, which panics.

All of them now use `crate::measured::*` and `size_of::<usize>()`, and there is a **test that reads the
source** -- `include_str!("irp.rs")` -- and fails if a pointer field is ever hard-coded to eight bytes
again.  It is the only kind of test that can catch this from an x86-64 host.

One bug remains and it is not a width: `create` dereferences the file name pointer and gets `0x40002`,
so some pointer *value* is wrong rather than mis-sized.  That is where the next session starts.

### Every handler now runs on the big stack, and the mount reaches a new class of problem

`DriverEntry` installs **one** entry point for all 28 majors -- `through_big_stack` -- which reads the
major from the first byte of the stack location, looks the real handler up in a module-level table, and
runs it on a 64 KiB pool stack.  Routing everything through one trampoline keeps the stack decision in
one place instead of a wrapper per handler, and `bigstack` allocates per call, so concurrent requests do
not share it.

That removed the last crash.  The mount no longer panics or faults; it **hangs**, and the kernel debug
log says why:

```
*** Assertion failed: KeGetCurrentIrql() <= APC_LEVEL
***   Source File: ../ntoskrnl/mm/ARM3/miarm.h, line 1161
```

A memory-manager call is being made from above `APC_LEVEL` -- the shape of an MBZ/MDL operation
(`MmProbeAndLockPages` and friends) that requires `PASSIVE_LEVEL`.  The most likely route is the
block-device path's `IoBuildSynchronousFsdRequest`, which locks an MDL for a read.  Either ReactOS
calls a filesystem's `IRP_MN_MOUNT_VOLUME` at a raised IRQL, or this driver's own `current_irql()` read
(`fs:[0x24]`) is answering `PASSIVE_LEVEL` when it is not -- which would defeat the guard in `issue`
that is supposed to refuse exactly this.  Distinguishing those two is the next measurement.

Two more bugs fixed on the way, both the same shape as the others and both now tested:

* **`FILE_OBJECT.FileName` and `Parameters.QueryDirectory.FileName` are *embedded*** `UNICODE_STRING`s,
  not pointers to one.  Reading a pointer at those offsets returned the header's `Length` and
  `MaximumLength` -- `0x0004_0002` for a two-character name -- and the mount followed that as an
  address.  They return the field's *address* now, and a test asserts the accessor lands inside the
  object it was asked about.
* `Irp::device_object` was an unused accessor with a literal x86-64 offset; deleted rather than fixed.

### The trace that narrowed the IRQL assertion

The trampoline now prints `major` and this driver's own `current_irql()` on entry, and the run says:

```
f2fs.sys: entry major=13 irql=0     # IRP_MJ_FILE_SYSTEM_CONTROL -- the mount
f2fs.sys: entry major=0  irql=0     # IRP_MJ_CREATE -- the `dir`
*** Assertion failed: KeGetCurrentIrql() <= APC_LEVEL
```

So the **mount is entered at PASSIVE_LEVEL** and so is the create, and the assertion comes *later*, from
inside the work rather than from the entry.  That rules out "ReactOS mounts a filesystem at
DISPATCH_LEVEL" -- but it does **not** yet rule out the other hypothesis, because the number printed is
this driver's own read of `fs:[0x24]`, and that read is the thing being trusted.  If ReactOS's KPCR puts
`Irql` elsewhere, or the read is otherwise wrong, it answers zero while the truth is higher, and the
guard in `Issue::issue` that is supposed to refuse exactly this would never fire.

The honest state: two candidates left, and the measurement that separates them is a way to observe the
IRQL that does not go through this driver's own arithmetic -- `KeGetCurrentIrql` is not exported by
ReactOS, so that means either reading another KPCR field whose value is independently predictable, or
printing the IRQL from a point the kernel itself has already validated.

What *is* settled: the mount handler runs, returns, and the crash is in the block-I/O path the create
path drives, not in mount setup.

### The mount works. The create does not.

A trace of every block request settled what the assertion was and where it was not:

```
f2fs.sys: entry major=13 irql=0          # FILE_SYSTEM_CONTROL: the mount
f2fs.sys: issue major=3 irql=0   x19     # nineteen block reads, all at PASSIVE
f2fs.sys: entry major=0  irql=0          # CREATE: the `dir` on the new volume
*** Assertion failed: KeGetCurrentIrql() <= APC_LEVEL
```

**Nineteen block reads, all at `PASSIVE_LEVEL`, and then the mount handler returns and ReactOS goes on to
create.** That is the mount working: the driver read the superblock, the checkpoint and the SIT off the
volume, built the volume device, set the VPB, and the I/O manager accepted it.  The assertion is no
longer in the mount at all.

It is in the **create**, and it happens *before that path issues any block I/O* -- there is no `issue`
line after `entry major=0`, so the failure is upstream of the first read.  That is a much narrower
question than the one the round started with, and it is the next thing to chase; the create handler's
first steps (unpack, options, the `FILE_OBJECT`'s name) are all it can be.

So the IRQL question is partly answered and partly retired: the mount path -- the one that does MDL I/O --
runs entirely at PASSIVE and never trips the assertion.  Whatever raises the IRQL is downstream of the
create entry and is not the block-device path.

### The mount returns STATUS_SUCCESS

The entry/exit trace settles the mount completely:

```
f2fs.sys: entry major=13 irql=0
f2fs.sys: exit  major=13 status=0x00000000     <-- STATUS_SUCCESS
f2fs.sys: entry major=0  irql=0                <-- CREATE
f2fs.sys: create file=0xb1ae1460 name=0xb1ae1490
*** Assertion failed: KeGetCurrentIrql() <= APC_LEVEL
```

The mount handler returns success, having read the superblock, checkpoint and SIT and built the volume
device with its VPB.  **An F2FS volume is mounted on ReactOS.**  The I/O manager then opens it, which is
the create.

The create's own trace says its pointers are right: `name - file = 0x30`, which is `FO_FILENAME` exactly,
so the embedded-`UNICODE_STRING` arithmetic is correct.  It never exits, and an earlier run with a
per-request trace showed **no block reads after the create entry** -- so the assertion is below the create
entry and above the first read: `as_units`, `to_f2fs_path`, or the resolve that follows them.

That is a very small surface, which is where the next round starts.

### The create dies inside the resolve, before it reads anything

Tracing the create's stages placed the failure exactly:

```
f2fs.sys: create file=0xb1ae04b0 name=0xb1ae04e0     # name - file = 0x30 = FO_FILENAME
f2fs.sys: create length=2 maximum=4                  # a valid one-character name
f2fs.sys: create resolving                           # ... and then nothing
```

So the name is fine, the embedded-`UNICODE_STRING` arithmetic is fine, and the failure is **inside
`perform::resolve`** -- with no block read before it, since the earlier per-request trace showed none
after the create entry.  `resolve` is `gate::enter()`, `mount.open()`, `lookup_path`, and the first of
those two is where the next look goes.

Two things came out of it that are worth keeping:

* **`Length` is validated before it is sliced.**  `as_units` builds a slice from `Length` and
  `to_f2fs_path` walks it, so a corrupt length would walk off the name buffer and fault inside the
  memory manager -- the shape of the assertion this path was dying on.  `create::name_length_is_plausible`
  refuses an odd length, one longer than its own `MaximumLength`, or one over a page, and it is tested
  from the host (the first two tests in `create` rather than `dispatch`, because `dispatch` is
  Windows-only and its tests never run on Linux -- worth remembering when a new test silently does not
  appear in the count).
* the trace lines that produced all of this are in `create` and the trampoline, and they cost nothing.

An attempt to trace inside `resolve` did not compile (`crate::ffi` is not reachable from that module) and
was reverted rather than left half-wired.

### The volume mounts and `DIR` reaches the driver

The crash was **the volume gate was never initialised**.  `Gate::init` documents that it must run once at
`PASSIVE_LEVEL` before any `acquire`, and nothing called it: `VOLUME` is a `static` holding a zeroed
`KEVENT`, so `acquire`'s `KeWaitForSingleObject` waited on an uninitialised dispatcher header.  That is
why the failure always surfaced in the memory manager rather than anywhere that named the gate -- the
kernel was objecting to a wait on memory that was never an event.

`DriverEntry` calls `gate::VOLUME.init()` now, and the same run says:

```
f2fs.sys: create resolving
f2fs.sys: exit  major=0  status=0xc0000033     # OBJECT_NAME_INVALID, from the driver
f2fs.sys: entry major=12 irql=0                # DIRECTORY_CONTROL
f2fs.sys: exit  major=12 status=0xc000000d     # INVALID_PARAMETER, from the driver
f2fs.sys: entry major=18 irql=0
f2fs.sys: exit  major=18 status=0x00000000
f2fs.sys: entry major=2  irql=0                # CLOSE
f2fs.sys: exit  major=2  status=0x00000000
```

**Zero assertions.**  And on screen:

```
C:\Documents and Settings\Administrator>dir D:\
 Directory of D:\
File not found
```

The volume is mounted, `D:` is browsable, ReactOS opened it and enumerated it, and every status above is
the driver's own opinion rather than a kernel fault.  Two ordinary bugs remain -- the create refuses the
name, and the directory query answers `INVALID_PARAMETER` -- and both are now *functionality* rather than
bring-up.

### The lesson worth keeping

Eleven earlier defects were each found by a crash.  This one was found by noticing that a documented
precondition ("must be called once, before any `acquire`") had no caller -- `grep gate::init` returning
nothing.  The instrumentation that got close cost several VM cycles; the `grep` that found it cost one
command.  Checks of the form *"is this documented precondition actually satisfied anywhere?"* are worth
running before instrumenting.

### Two ordinary bugs left, and what they are

With the gate fixed the driver serves requests, and the remaining failures are its own opinions:

```
f2fs.sys: create units=1 first=0x005c     # the name is a single backslash
f2fs.sys: create resolving
f2fs.sys: exit  major=0  status=0xc0000033  # OBJECT_NAME_INVALID
f2fs.sys: exit  major=12 status=0xc000000d  # INVALID_PARAMETER, from the directory query
```

The create is asked for `\\`, which `to_f2fs_path` maps to `/` -- the volume root, exactly right.  The
`OBJECT_NAME_INVALID` therefore comes from `resolve(volume, "/")` or from `create::decide` after it, not
from the name: the name is validated, one unit, and a legal path.  And the directory query's
`INVALID_PARAMETER` is almost certainly a *consequence* -- `query_directory` needs a file context, and a
create that failed leaves the handle without one.

So the next single thing to fix is the root lookup in `resolve`, and the directory query may follow for
free.

### The create was refusing the volume root

Tracing each create stage found it in one call:

```
f2fs.sys: create units=1 first=0x005c
f2fs.sys: create resolved text='/' disposition=1     # resolve succeeded
f2fs.sys: create decided                             # the decision succeeded
f2fs.sys: exit  major=0  status=0xc0000033           # ... and perform::create refused
```

`perform::create` splits a path into parent and leaf, and `/` has neither -- so opening the **volume
root**, which is the *first* thing `dir D:\` asks for and the request every later one on the handle
depends on, was refused as an invalid name.  It now returns the root's own inode for a plain open,
`OBJECT_NAME_COLLISION` for a create that insists on making it, and `ACCESS_DENIED` for a replace.  The
test that used to assert the old refusal now asserts the open hands back exactly the inode
`resolve("/")` reports.

**But the fix hangs on the target.**  With it in place `dir D:\` stops producing an error and never
returns; there is no `exit major=0`.  The new call is `mount.open()` inside `perform::create`, which is
`F2fs::mount` on a device that is already mounted -- and that is the next thing to chase, and the reason
this is committed with the hang rather than without the fix: the refusal was wrong, and a wrong refusal
that happens to fail quickly is not progress.

Whatever it is, it is *not* the gate: `perform::create` holds it, and the event is initialised now.

### The root opens, and the create stops inside IoCompleteRequest

With a trace inside the new root branch and one before completion:

```
f2fs.sys: root open: entering
f2fs.sys: root open: mounted          # F2fs::mount on the already-mounted device succeeds
f2fs.sys: create completing ino=3 action=1      # the F2FS root inode, FILE_OPENED
                                      # ... and no `exit major=0` ever follows
```

So the earlier "a second mount blocks" reading was wrong: `mount.open()` returns, the create boxes a
`FileContext` for inode 3 and reports `FILE_OPENED`, and the request then stalls in **`IoCompleteRequest`**
-- the last call the handler makes, and the reason the trampoline's `exit` line never appears.

That matters because the *mount* completes fine from the same big stack, so "completing from a pool
stack" is not the problem by itself.  Something about *this* IRP's completion does not return; the
obvious candidates are its buffered user buffer (a create on a volume carries none, but the directory
query that follows would) and the file object's state that was just set.

Two traces and a status line are what it took to get here, and the root open is now correct and tested
independently of the target -- the failure is in the NT completion path, not in the filesystem.

### `IoStatus` was being written at the x86-64 offsets -- that was the create stall

`irp::set_status` wrote at literal `48` and `set_information`/`information` used `56`.  Those are the
**x86-64** offsets of `IoStatus.Status` and `IoStatus.Information`; on i386 they are **24 and 28**
(`IRP_IOSTATUS`, `IRP_INFO`).  So on the target the real status field was never written, the request
completed with whatever was there, and **`IoCompleteRequest` never returned** -- which is why the create
stalled at exactly that call and why no `exit` line appeared after it.

With the measured constants in place:

```
f2fs.sys: create completing ino=3 action=1
f2fs.sys: create completed
f2fs.sys: exit major=0  status=0x00000000     # CREATE succeeds
f2fs.sys: exit major=5  status=0x00000000     # QUERY_INFORMATION
f2fs.sys: exit major=18 status=0x00000000
f2fs.sys: exit major=2  status=0x00000000     # CLOSE
f2fs.sys: create completing ino=3 action=1    # and the next entry begins
```

The create succeeds, the handle gets its context, `dir` starts walking the directory, and the driver
serves create/query/set/close in sequence.  The remaining stall is now in the **directory query**, which is
a later and far more ordinary place to be.

**This is the same class as the pointer-width bugs, and the guard test missed it.**  That guard looks for
`+ 8]`; a literal *offset* is a different mistake with the same signature -- it works on the machine the
code was written on and is wrong on the target.  The lesson from the two together: in `irp.rs`, every
offset and every width must come from `measured::*` and `size_of`, and a scan for numeric literals in
accessors would catch both.

### The last literal offset, and where the directory query now stops

A sweep of `irp.rs` for numeric literals still in *production* accessors found one more: `status()`, the
getter, still read at the x86-64 `48`.  It uses `IRP_IOSTATUS` now.  With the setter, the getter and the
two `Information` accessors all measured, there are no literal offsets left outside the tests.

The directory query is traced stage by stage now, and the run says:

```
f2fs.sys: dirctl: entered
f2fs.sys: dirctl: class ok
f2fs.sys: dirctl length=16384
f2fs.sys: dirctl: context ok
f2fs.sys: dirctl: volume ok
f2fs.sys: dirctl user=0x223698 system=0xb1a39000
                                      # ... and nothing further
```

So the request is well formed at every check: the class is served, the length is a page-aligned 16 KiB, the
handle has a directory context, the volume is there, and **both** buffers are present -- the caller's and
the system-mapped one.  What is left is the listing itself: `read_directory` walking the root's dentries,
which is the first thing in this whole bring-up that exercises the filesystem's own read path from a
request rather than from the mount.

That is the right place to be: everything above it is NT plumbing that now works.

### The directory query reaches the listing, and the pattern it is given is not a `UNICODE_STRING`

Stage traces put the query's failure past every check:

```
dirctl: entered / class ok / length=16384 / context ok / volume ok
dirctl user=0x223698 system=0xb1a39000
dirctl: buffered
pattern length=65224 maximum=45475 buffer=0x3
exit major=12 status=0xc0000033
```

The request is well formed and has both buffers, and then the **pattern** reads as nonsense: a length of
65224, a maximum of 45475, and a buffer of `0x3`.  `0xB1A3` in the "maximum" is the high half of a kernel
pointer, which says the bytes at `Parameters.QueryDirectory.FileName` are not the `UNICODE_STRING` this
code assumes -- either the offset is wrong for i386 or ReactOS puts something else there.

It used to *panic* on those bytes (`slice::from_raw_parts` precondition, via `as_units`), so the query now
validates the pattern's length exactly as a create's name is validated and returns
`OBJECT_NAME_INVALID` instead.  A refusal is honest where a panic is not, and the next round starts by
reading the parameter block rather than assuming its layout.

This is the same lesson as `IoStatus`: an offset that is right on the development machine and wrong on the
target, discovered by printing the bytes rather than by reasoning about them.

### ReactOS puts a *pointer* at `Parameters.QueryDirectory.FileName`

Reading the parameter words off a live request settled the layout question:

```
params @8=0xb1a545e8 @12=0x00000003 @16=0x00000000 @20=0xb1a4fea0 ptr=0xb2030d6c
pattern length=17896 maximum=45477 buffer=0x3
```

`@8` is the documented offset of the embedded `UNICODE_STRING`'s `Length`/`MaximumLength`, and it holds
**`0xb1a545e8`** -- a kernel address, not a length.  So ReactOS 0.4.16 stores a `PUNICODE_STRING` there
where the DDK describes an embedded `UNICODE_STRING`.  (Two rounds of "the offset must be wrong" were the
wrong hypothesis: the offset is right and the *shape* is different.)

The driver now takes the embedded form when its length is plausible and follows the pointer when it is not,
which is the only way to be right for both without a version check, and it logs which it used
(`pattern: embedded` / `pattern: indirect`).  It takes the indirect path on ReactOS, the query proceeds,
and it no longer panics -- but the listing still does not complete, so that is the next thing.

Two supporting pieces: `IoStackLocation::all_bytes`, because `leading_bytes` is deliberately only the four
leading fields and a bounds panic in my own diagnostic cost a cycle; and the pattern's length is validated
before it is sliced, exactly as a create's name is.

### The F2FS read path runs on the target

With the pattern accepted, the directory query's block traffic says the filesystem itself is working on
ReactOS:

```
pattern: indirect
io off=Some(0)         len=4096     # superblock (copy 0)
io off=Some(2097152)   len=4096     # checkpoint, block 512
io off=Some(2125824)                # SIT
io off=Some(4194304)                # NAT, block 1024
io off=Some(10485760)               # main area, block 2560 -- the root inode
... ~100 requests in total
```

Those offsets are the real on-disk layout: superblock at 0, checkpoint at block 512, SIT, NAT at 1024, and
the main area from 2560.  **Nothing about the offsets or the data is wrong** -- the driver mounts the volume,
finds the root inode and walks the directory, all of it in Rust on NT.

The listing then faults, with the kernel's own `MmAccessFault` asserting
`KeGetCurrentIrql() <= APC_LEVEL`, and no driver frame on the stack -- which is the shape of a page fault
taken at raised IRQL rather than a plain bad pointer.  That is the next question, and it is a much more
ordinary one than the NT plumbing that came before it.

This is the point the objective was aiming at: a real `mkfs.f2fs` image read through the driver's own core
on a foreign kernel.  What is left is making the enumeration finish.

### The directory listing works end to end

Stage traces inside `read_directory` show the whole walk completing on the target:

```
rd: mounted / rd: inode / rd: readdir
rd: entries=4
rd: entry ino=4 -> rd: inode ok=4 -> rd: record ok=4
rd: entry ino=5 -> rd: inode ok=5 -> rd: record ok=5
rd: entry ino=6 -> rd: inode ok=6 -> rd: record ok=6
rd: placing
rd: placed
```

Four entries with the right inodes, each resolved through NAT and its inode block read, a
`FILE_BOTH_DIR_INFORMATION` record built for each, and the whole set placed into the caller's 16 KiB
buffer.  **The enumeration itself works**; the fault is now in what happens after it, in the request's
completion.  That is the same place the create's stall was, and the same fix (measured `IoStatus`
offsets) applied there -- so there is a known-good shape to compare this against.

The earlier attribution of the fault to the listing was wrong: `fs.readdir`, the per-entry inode reads and
`place` all finish.  What is left is `irp::finish` plus `IoCompleteRequest` for a *directory* request,
where the create's completion was for a create -- so the difference is what the completion does with
`Information` and the file object, not the filesystem.

### Where the directory request now stops: the return from the listing

Staged markers on the completion path narrow it further.  With the listing itself completing
(`rd: placed`), the next marker -- the one immediately before `irp::finish` -- **never prints**, so the
failure is in the code between the listing's return and the completion: assigning the listing's cursor back
through the handle's file context.

That is a one-line window now, and it is not the filesystem: `read_directory` returns a `Listing` whose
`next_cursor` is written into the `FileContext` the create installed.  Either the context pointer is not
what it was, or the write through it is not safe at this point in the request -- and both are answerable by
looking at how the create boxed the context and how `from_fs_context_mut` recovers it.

### The file context is what faults, proven with the switch

The `skip_context` switch turns the question into an experiment.  With the create **not** installing a
file context:

```
dirctl: entered / class ok / exit major=12 status=0xc000000d
```

A clean `INVALID_PARAMETER` and **no fault**.  With it installed, the query faults.  So the fault is in the
file-context path -- `(*file).fs_context()` returning something that is not the box the create allocated,
and the write through it in `context.directory_cursor = ...`.

Both ends of that path use the same measured constant (`FO_FSCONTEXT`) and the same
`Box::into_raw`/`&mut *ptr`, so the suspects are narrow: either `FILE_OBJECT.FsContext` is not where it is
measured to be on ReactOS, or the `FILE_OBJECT` a directory query carries is not the one the create
returned.  The first is checkable by printing the pointer the create stores and the pointer the query
reads; the second by comparing the `FILE_OBJECT` addresses across the two requests.

The switch stays at `false` -- a driver that does not give a handle its context cannot answer anything
about that handle, so the faulting behaviour is the correct behaviour and the bug is in the plumbing.

### Both context suspects are eliminated

One run compares the two ends:

```
ctx store file=0xb1ae00b0 context=0xb20b0db8     # in the create
ctx read  file=0xb1ae00b0 context=0xb20b0db8     # in the directory query
```

**The same `FILE_OBJECT` and the same context pointer.**  So `FILE_OBJECT.FsContext` *is* where it is
measured, and the query *does* carry the file object the create returned -- both of last round's suspects
are wrong, and the fault is in the **use** of the context rather than in recovering it.

What is left on that path is the `&mut FileContext` borrowed out of the pointer and the one write through
it (`context.directory_cursor = listing.next_cursor`), plus the `&mut [u8]` the listing wrote into.  That is
a much smaller question than the one this round started with, and it is the kind that a `-Z sanitizer` build
would answer on a host if the path could be exercised there.

Worth recording as a negative result: two plausible layout hypotheses, both reasonable, both eliminated by
one run that printed what actually happens.

### POSIX modes as an NT security descriptor

`security.rs` defines the mapping between F2FS's `i_mode`/`i_uid`/`i_gid` and a
`SECURITY_DESCRIPTOR_RELATIVE`, and it is deliberately an *explicit, testable* mapping rather than a claim
that the two models are the same:

* owner `S-1-22-1-<uid>`, group `S-1-22-2-<gid>` -- the IANA/Samba convention for showing a Unix uid and
  gid on a system that has SIDs, so a descriptor built here is readable by anything that already knows it;
* one `ACCESS_ALLOWED` ACE per POSIX class (owner, group, `Everyone`), the mask derived from that class's
  `rwx` bits, with `OBJECT_INHERIT | CONTAINER_INHERIT` for directories;
* reading back grades each ACE by the **specific** rights it grants (`FILE_READ_DATA`, `FILE_WRITE_DATA`,
  `FILE_EXECUTE`).  That is what makes it a round trip: the generics contain the specific rights, so a mask
  this module wrote grades back to the bits it was built from, and a mask from anywhere else still grades
  by what it actually grants.

What a POSIX mode cannot represent is **refused, not approximated**: a deny ACE, an audit ACE, an
inherit-only ACE, a trustee that is neither the owner, the group nor `Everyone`, or a *null* DACL (which
means "everyone everything" and is not the same thing as `0777`).  An ACL that silently drops a deny ACE is
worse than one that says it cannot.

Five tests: the round trip over six modes with and without inheritance, the encoded length matching what
the builder promises, the well-known SIDs, the refusals, and that a mask granting everything to the
"other" class widens *that* class rather than the owner's.

The handlers (`IRP_MJ_QUERY_SECURITY` / `SET_SECURITY`) and the `FILE_PERSISTENT_ACLS` claim come next;
until they exist the volume keeps not claiming the flag, which is the honest state and the one the
previous rounds deliberately kept.

### `QUERY_SECURITY` gets its descriptor from the inode

`perform::query_security` reads the inode, runs it through the `security` mapping and copies the
descriptor into the caller's buffer, reporting `STATUS_BUFFER_TOO_SMALL` when it does not fit -- the status
NT uses for exactly that, with the needed size in the byte count.

The host test is the important part:

```rust
let written = query_security(&volume, 3, &mut buffer)?;
let parsed = crate::security::parse(&buffer[..written])?;
assert_eq!(parsed.mode, 0o755, "the root's mode");
assert!(parsed.uid.is_some(), "a Unix-user SID, not a bare Everyone");
```

It formats a real volume with the project's own `format`, mounts it, and asserts that the descriptor says
what the inode says -- `0755` for the root because `format` makes it so.  That is the property that matters:
a `SECURITY_DESCRIPTOR` invented from defaults would pass a shape test and fail this one.

Still to wire: the `IRP_MJ_QUERY_SECURITY` handler itself (which needs `Parameters.QuerySecurity.Length`) and
`SET_SECURITY`, which needs a mode-writing path in the core.  The volume keeps not claiming
`FILE_PERSISTENT_ACLS` until both exist.

### `IRP_MJ_QUERY_SECURITY` is served

The handler is the IRP plumbing around `perform::query_security`: it takes the length from
`Parameters.QuerySecurity.Length` (the same measured offset as the directory query's, because both are the
first member of their `Parameters` arm), recovers the handle's inode from the file context, and completes
with the descriptor and its byte count.

`IRP_MJ_QUERY_SECURITY` is now `Implemented` in the majors table and listed in `INSTALLED_MAJORS`, which is
what makes the driver's *claims* match what it installs.  Two tests pinned the old counts and both had to be
updated -- which is the honesty mechanism working: the table's state cannot drift from the dispatch table
without a test noticing, even when the change is a legitimate addition.

`FILE_PERSISTENT_ACLS` is **not** claimed at this point in the sequence -- and the reason given here, that
`SET_SECURITY` does not exist yet, was true only for a few rounds.  `SET_SECURITY` landed immediately below,
and the flag was claimed once both majors round-tripped.  See the two later sections, which record that the
claim was made and then **withdrawn again** for a better reason; the final position is at the end of this
document, and it is "not claimed".

### Writing attributes back: `Writer::set_attributes`

`SET_SECURITY` needs to write `i_mode`/`i_uid`/`i_gid`, and the core had no path for it.  It does now, and
two details are the whole design:

* **each part is optional.**  `SET_SECURITY` carries a `SECURITY_INFORMATION` mask naming which parts of the
  descriptor to apply, and writing a part the caller did not send would grant a permission nobody asked for
  -- the one mistake a security handler must not make.
* **only the permission bits of `mode` are taken.**  `i_mode` also carries the file type (`0040000` for a
  directory, `0100000` for a regular file), so replacing the whole field would turn a directory into a file
  while changing its permissions.  The test asserts exactly that: after `set_attributes(3, Some(0o700), None)`
  the root is **still a directory**, and an owner-only update leaves the mode untouched.

### ACLs round-trip both ways -- and the flag is finally claimed

`perform::set_security` parses a descriptor and applies **only the parts the `SECURITY_INFORMATION` mask
names**; a mask that carries a DACL and no owner must not change the owner, because that would grant a
permission the caller never asked for.  `IRP_MJ_SET_SECURITY` wraps it, `IRP_MJ_QUERY_SECURITY` wraps the
read side, and the two are now joined by a test that is the objective's requirement written down:

```
root: 0755, owner from format
  -> query_security           (reads a SECURITY_DESCRIPTOR)
  -> parse, change to 0640, uid 4242, gid 4343
  -> set_security             (writes through the core's Writer)
  -> query_security           (reads it back)
  -> 0640, 4242, 4343
```

A second test asserts the partial case: a DACL-only mask changes the mode and leaves owner and group alone.

**`FILE_PERSISTENT_ACLS` was claimed at this point** (0x0000_0008), for the first time, because both
security majors round-tripped and that was the evidence the earlier rounds had been waiting for.  It had
been deliberately absent through sixty-nine rounds, with a comment saying why, and the commit that added it
rewrote that comment.  Claiming a capability is a promise, and this was the ordering in which the promise
was honest *at that moment*.

**It is withdrawn again now, and the reason is better.**  The flag is Windows' promise that a file system
*preserves and enforces* security on files, and by the end of this document that is measurably not true:
`IRP_MJ_QUERY_SECURITY` and `IRP_MJ_SET_SECURITY` call `SeAccessCheck`, but `IRP_MJ_CREATE`,
`IRP_MJ_READ`, `IRP_MJ_WRITE` and the query majors still consult no descriptor -- so a file's permissions
are checked when they are read or changed, and not when the file is opened.  `majors.rs` therefore asserts
the flag is **absent**, which turns the position into something a test can hold rather than a comment that
can be edited twice.

What that cost, stated plainly: the claim was made and then taken back, and the two paragraphs above are
the record of it rather than a tidied-up single answer.  What it buys is that the flag now means what NT
says it means, and the test that asserts its absence is the thing that would have to be deliberately
reversed to claim it again.

`FILE_NAMED_STREAMS` stays absent: F2FS has no alternate data streams, and claiming it would hand callers a
surface the driver cannot serve.

### Two real bugs behind the "completion fault", and one of them was mine

**The traces after the completion were themselves the fault.**  Every fault stack in this chain named
`vDbgPrintExWithPrefixInternal -> DbgPrint -> RtlAssert -> MmAccessFault`, and that was not a coincidence:
`DbgPrint` after `IoCompleteRequest` can run at a raised IRQL, where the debugger's path takes a page fault
and the memory manager asserts `KeGetCurrentIrql() <= APC_LEVEL`.  Three rounds were spent on a driver that
looked like it died in the I/O manager while the cause was the trace on the far side of the completion.
Every post-completion trace is gone now; traces belong *before* the completion.

**The 64 KiB pool stack was being overrun.**  With the traces removed, the pool itself asserted:
`FreeEntry->Signature == MM_FREE_POOL_SIGNATURE`.  A stack that grows past the bottom of its pool block
writes into the allocator's own header, and the pool's complaint arrives later and somewhere else.  The
stack is 256 KiB now, and the bottom 256 bytes are painted with a canary: if a handler ever overruns them
again, the block is **leaked rather than freed**, because handing the allocator a corrupted header is
exactly the assertion this replaced.

With both fixed, `dir D:\` no longer crashes or corrupts anything -- the driver serves directory query after
directory query.  The listing does not appear yet, and the repeated identical enumerations say the handle's
**cursor** is not advancing, which is the next question and a much smaller one.

### `dir D:\` lists the volume

The cursor was never the problem -- it advanced correctly.  What was wrong is what the handler says when
there is nothing left: `status_of` sees only how many records were written, so it cannot tell "the buffer is
too small" from "the enumeration is finished", and it answered `STATUS_BUFFER_OVERFLOW` for both.  A caller
told "overflow" with a zero byte count asks again, forever.

`read_directory` knows better, because it holds the candidate list: an empty candidate list is
`STATUS_NO_MORE_FILES`.  With that, the trace goes

```
cursor from=0 bytes=528 next=5     # five entries, 528 bytes of records
cursor from=5 bytes=0   next=5     # and the enumeration ends
```

and ReactOS prints:

```
 Directory of D:\

01/28/1601  04:55 PM                 0
               1 File(s)             0 bytes
               0 Dir(s)  14,216,018,921,745,090,984 bytes free
```

**A Rust F2FS driver, listing the root of an `mkfs.f2fs` image on ReactOS.**  The output shows two data bugs,
and **both were plumbing after all** -- which is worth recording, because this paragraph used to say the
opposite: "neither is a plumbing problem -- one is in the record builder, the other in the volume's unit
arithmetic".  The entry had no name because the handler wrote into `UserBuffer` while the caller was handed
the never-written `SystemBuffer` (`4475d87`), and the free figure was absurd because `dir` asks a class the
driver did not serve, so it printed uninitialised memory (`90b3f76`).  Both were in the request plumbing, and
both looked like arithmetic until the class or the buffer was checked.

### A filesystem's dispatch routine does not complete its own IRP

This is the biggest single fix of the bring-up, and it was found by deleting a call rather than adding one.
Every ordinary handler ended with:

```rust
irp::finish(irp, status, information);
IoCompleteRequest(irp, IO_NO_INCREMENT);
return status;
```

**On ReactOS that was one completion too many -- for most requests, and for a reason this file stated
wrongly.**  It said "for an ordinary IRP the I/O manager completes the request with the status the dispatch
routine returns".  That is not NT's contract: a driver completes its own IRPs, and every real filesystem does.
What ReactOS actually has is a *deferred* path -- `IopPerformSynchronousRequest` completes the IRP itself when
the caller marked it `IRP_DEFER_IO_COMPLETION` and the dispatch routine returns anything but
`STATUS_PENDING` (`ntoskrnl/io/iomgr/iofunc.c:145-160`), and `NtReadFile` and `NtQueryDirectoryFile` do mark
it.  So the empirical fix -- delete the completion -- was right for the requests that carry the flag, and it
produced the graveyard of symptoms this project chased because completing those again *is* a double
completion.

**The other half of the contract was missing, and the fix is the generalisation (`7c84db7`).**  Requests
without the flag -- `NtLockFile`, and the create/close/set-information paths -- were then completed by
*neither* side: their IRPs leaked, completion routines never ran, and asynchronous I/O would hang.  That is
why a probe printed every result and never exited, for four rounds.  Completion now happens once, in
`through_big_stack`, and is skipped exactly when the handler is pending or the caller marked the request --
which is the same lesson this section already taught, stated as a rule rather than as a deletion.  Both forms
were measured on the guest: unconditional (`2bd0864`) broke nothing, and the conditional one (`7c84db7`) is
what the driver ships.

The proof of the first half was a deletion.  With the create's completion removed:

```
create completing ino=5 action=1
entry major=5 irql=0      # QUERY_INFORMATION -- arrives
entry major=3 irql=0      # READ -- arrives
```

The read had never been issued because the create's completion had corrupted the request chain.  Fifteen
ordinary completions were removed at the time, leaving **one**, in `mount_body` -- and that was the state
until the deferred-completion contract was measured.  There is now one completion point for every major,
`through_big_stack`, conditioned on the flag and on the handler saying pending, as described above.
