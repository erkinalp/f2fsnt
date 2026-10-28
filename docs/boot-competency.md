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

Since both of our halves agree with each other and disagree with the reference, the next question is not about
counters at all: **does this driver write the SIT to the blocks and copies the reference reads?**  `sit_addr` takes
the checkpoint's per-block copy bit; a wrong bit, a wrong block index, or a wrong `SIT_ENTRY_PER_BLOCK` would make
our writer's SIT invisible to `fsck` while remaining self-consistent to our own reader -- the consistent-but-wrong
pair this project keeps meeting.  That comparison (our `sit_addr` against the reference's, on a volume where the
two differ) is the next measurement, and it is a one-file experiment rather than a guest round.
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
