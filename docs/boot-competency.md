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
| `fsck.f2fs` reports `valid_block_count matching with CP [Fail] [0x75]` | a boot volume that a checker calls inconsistent is a volume whose repair path runs at every mount, or fails | `fsck.f2fs` on the extracted image, write-back **and** write-through, zero not-ok lines |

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

That attempt hit a second defect, and it is on the critical path for Phase D: **`f2fsnt install` lays out a disk
and formats a volume, and the volume it produces has no F2FS superblock at its own printed offset** -- `f2fsnt
info` and `fsck.f2fs` both say so after extracting bytes `0x2200000..0xfe00000` from the image it just built, and
its own `--verify` reported "no superblock copy carries the F2FS magic" before that.  `install` is the host tool
that builds and populates a boot volume, so it cannot be left in that state, and until it is fixed it cannot serve
as the host-side reproducer either.

Order of work in Phase A is therefore: fix `install`'s volume (it formats at the wrong offset or loses the write),
use it to reproduce `[0x75]` against `fsck`, fix the SIT persistence, then the attributes and the full dataset.
| DOS attributes stored or refused | `COPY`/installers set them; silently dropping one is the class of defect that lands on the OS author | probe: `SetFileAttributes` → `GetFileAttributes` round trip |
| the full dataset (326 files, ~10 MB) completes | a system volume holds far more than the 26-file subset | `scripts/torture/run.sh` without `--many`, `verify.py` pass |

## Phase B -- byte-range locks

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| `IRP_MJ_LOCK_CONTROL` via the FsRtl `FILE_LOCK` package, one table **per inode** (fastfat's FCB), enforced in read/write with the file object and the requesting process | services and installers that lock before rewriting a file fail without it | probe `LockFileEx`/`UnlockFileEx`, and a second handle's write conflicting |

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

## Phase D -- the boot itself

| item | why it blocks a boot | how it is measured |
| --- | --- | --- |
| `f2fs.sys` loaded as a **boot driver** from the volume | the loader maps boot drivers itself (`peloader.c:407`), so this works without sections -- and it is what makes the rest possible | the guest's serial log showing `f2fs.sys: registered as a filesystem` before `smss` |
| a real image boots from the volume | everything above is a prerequisite, not a substitute | `scripts/e2e/f2fs-boot.sh all --boot-files ...`, reaching a user session |
| crash consistency on a boot volume | a power cut must not make the machine unbootable | kill the VM mid-write, reboot, `fsck` clean and the system starts |

## What this plan does not claim

- **Pagefile on the volume** needs sections too (the memory manager maps it), so it stays elsewhere until Phase C.
- **Executables on the volume** need Phase C; until then the volume holds data and a split boot partition only.
- **Windows** is not claimed at any point: the measurements are on ReactOS, and where a behaviour is ReactOS's
  implementation rather than NT's, `docs/vm-evidence.md` says so.
