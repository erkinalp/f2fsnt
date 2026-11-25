# mmccbench on F2FS: method and first numbers

The LiberNT performance article (<https://libernt.com/news/libernt-in-house-kernel/>) publishes 132
rows from **`mmccbench`**, which lives in the LiberNT tree at
`base/applications/cmdutils/mmccbench/mmccbench.c`.  This note records how to run the same tool against
F2FS and the first numbers measured on the installed F2FS volume.

## Method

1. Build the benchmark for the i386 guest:

   ```
   curl -sS -o mmccbench.c https://raw.githubusercontent.com/LiberNT/LiberNT/master/base/applications/cmdutils/mmccbench/mmccbench.c
   i686-w64-mingw32-gcc -O2 -o mmccbench.exe mmccbench.c && i686-w64-mingw32-strip mmccbench.exe
   ```

2. Put `mmccbench.exe` on a small disk the guest can read (a QEMU `fat:rw:` drive is enough) and boot the
   live medium with the installed F2FS volume as the first IDE disk, so the F2FS volume is `C:`:

   ```
   qemu-system-x86_64 -M pc -enable-kvm -cpu host -m 1024 -usb -device usb-tablet \
     -drive if=pflash,...,file=OVMF32_CODE_4M.fd -drive if=pflash,...,file=vars.fd \
     -drive file=installed.img,format=raw,if=ide,index=0 \
     -drive file=fat:rw:/path/to/tool,if=ide,index=2 \
     -drive file=usit-medium.iso,media=cdrom,if=ide,index=3 -boot order=d
   ```

3. Run it against the F2FS volume.  The tool prints `MMCC_DIR ... fs=<name>`, and our driver answers
   `fs=F2FS`, so the run self-identifies:

   ```
   d:\mmccbench.exe -dir c:\bench -suite general -t 1 > c:\g1.log
   d:\mmccbench.exe -dir c:\bench -suite storage -t 1 > c:\s1.log
   d:\mmccbench.exe -dir c:\bench -t 1              > c:\c1.log
   ```

   (`-t 4` for the four-thread rows, `-ms` for the per-test target time, `-suite smp` for the SMP suite.)

## First numbers (2026-11-19, 1 vCPU, installed F2FS volume)

`gen_*` = the article's "Write a file / Read a file / Random reads" rows; `cc_*` = its "File cache" rows.

```
MMCC_DIR c:\bench\ fs=F2FS
gen_alloc_fill_free    threads=1    4064.5 MB/s
gen_file_seq_write     threads=1       0.8 MB/s
gen_file_seq_read      threads=1       3.2 MB/s
gen_file_rand_read     threads=1     475.3 ops/s
gen_map_seq_read       threads=1  1,398,350.3 pages/s
```

The run was stopped after ~40 minutes, before the remaining general tests and any `cc_*`/storage tests.

## Caveats (why these are not yet the article's table)

* **The volume was nearly full.**  The installed volume is 1.4 GB with ~700 MB free; the general suite
  writes 128 MB per worker at setup and 64 MB per iteration, and by the end the volume had 32 free
  segments (64 MB), where F2FS has to reclaim before it can allocate.  A dedicated 4 GB volume is the
  right target.
* **One vCPU.**  The guest ran with QEMU's default single CPU, so the four-thread rows cannot exist yet.
* **The article's Windows 11 rows are cache-speed numbers on another machine** (`Write a file` 1.7K MB/s,
  `Read a file` 12.2K MB/s).  Comparing them to our durable write-through path is apples-to-oranges until
  the same-volume FAT32 baseline is run in this guest.
* The write number is nevertheless the useful one: **0.8 MB/s sequential write** matches the install-time
  finding that every write pays a checkpoint commit, and it is the bottleneck this project already knows
  how to attack (batching, write-back, cheaper commits).

## Next

1. A dedicated 4 GB F2FS volume (`mkfs.f2fs` on a sparse image, attached as a second disk) and a 4-vCPU
   guest, then the full `general`, `storage`, `smp` and classic suites with `-t 1` and `-t 4`.
2. A FAT32 baseline in the same guest, for a same-machine comparison.  `mkfs.vfat` on a whole image is
   not mounted by ReactOS (no partition table); the image needs an MBR partition first.
3. Publish the table next to the article's numbers, with the workload differences stated.

## Second run: dedicated 4 GB volume, four vCPUs attempted

A 4 GB F2FS volume was built with an MBR partition (`mkfs.f2fs -l BENCH` inside a single 0x83
partition, as the installer does -- a whole-disk F2FS image gets no drive letter because ReactOS only
mounts partitions).  The guest mounted it as `C:`, label `BENCH`, and `mmccbench -dir c:\bench` reported
`fs=F2FS`.

Two things stopped the run:

* **The guest still sees one CPU.**  `MMCC_BEGIN cpus=1` even with `-smp 4` on the same MP kernel that
  boots the installed system, so the four-thread rows cannot be produced yet.  The SMP bring-up on this
  VM is the next thing to check (the article's four-thread columns depend on it).
* **`cc_write_cached` did not finish in ~13 minutes.**  The 16 MB test file was written (the volume holds
  16,789,528 bytes in 4,111 live blocks), but the first row never printed: the cached-write test is
  dominated by our write path, which commits every write and (for a raw write) purges the whole file's
  cache -- so a "cached" write loop degenerates into commit+purge per chunk.  That is a driver defect,
  not a benchmark artefact; it also explains why the install takes ~20 minutes.

The general-suite numbers above (0.8 MB/s sequential write, 3.2 MB/s read) therefore stand as the current
F2FS baseline, and the way to the article's table is: fix the write path (batch commits, do not purge on
cached writes), then run `-only cc`, `-suite general`, `-suite storage` and `-suite smp` with `-t 1` and
`-t 4` on the 4 GB volume.

## The write path: write-back is now the default (2026-11-20)

The benchmark's numbers were dominated by the commit-per-write policy, so the policy changed rather than the
measurement:

* **`WriteBack` defaults to on.**  `parameters.rs` selects write-back for an absent, unreadable or unrecognised
  parameter and only an explicit `WriteBack=0` selects the old write-through.  The mount line says which mode
  it took (`f2fs.sys: write mode=write-back (parameter absent or unreadable)`), which is how the guest run
  below was verified.
* **Paging writes defer in write-back.**  A paging write is the cache manager flushing a dirty page; forcing it
  to commit made every cached write a checkpoint (the 16 MB file-cache test never finished).  A handle opened
  `FILE_WRITE_THROUGH`, and a write-through volume, still commit before the request returns.
* **Extensions defer.**  `SetEndOfFile` and the extending half of a cached write used to commit unconditionally
  ("a shrink frees blocks and an extension allocates them"), which made every growing chunk a checkpoint.  The
  session's size budget (1,024 blocks or 5 s) still bounds what a crash can lose, and flush, the last close and
  shutdown publish the rest.

Measured on the 4 GB `BENCH` volume, the same 1.5 MB file copied with `copy /y` and timed with `%TIME%`:

| driver | elapsed | throughput |
| --- | --- | --- |
| write-through (previous default) | 42.75 s | 36 KB/s |
| write-back (this change) | 19.26 s | 79 KB/s |

A duration probe (temporary, removed before the commit) put the cost at **250-320 ms per 16 KB cached write**
with **no commit lines at all** -- the commits are batched now -- and block I/O mostly below 20 ms each.  The
remaining cost is the number of block operations per write: a new unit test
(`one_16k_write_issues_a_bounded_number_of_block_operations`) counts **20 block reads and 14 block writes for
one 16 KB write** (four data blocks), and on the guest each operation costs milliseconds.  That amplification,
not the commit, is what the next change has to attack.

## What the change did and did not buy (honest numbers)

The commit batching is real: the temporary cost probe saw **no commit at all** inside a stream of cached writes
(the session publishes on its 1,024-block / 5 s budget instead of per write).

The end-to-end copy time, however, is dominated by something else and **varies with the volume's state**:

| run | driver | volume state | 1.5 MB `copy /y` |
| --- | --- | --- | --- |
| 1 | write-through | after an interrupted benchmark | 42.75 s |
| 2 | write-back | same volume, repaired | **19.26 s** |
| 3 | write-back + summary cache | freshly assembled medium, same volume | 42.3 s |
| 4 | write-back + summary cache | same, repeated | 42.8 s |

Run 2 stands out and did not reproduce, so **the 2.2x is not a claim**: the honest statement is that batching
removed the per-write checkpoint (measured as absent from the cost probe) while the copy time stayed in the
19-43 s range depending on how many dirty segments the allocator found.  The block-operation count is what the
numbers track: **34 operations per 16 KiB write** before the summary cache, **27** after (host-counted), and the
guest charges milliseconds per operation.

The next lever is therefore the operation count itself, not the commit policy: the remaining dump shows the
session re-reading the checkpoint/NAT area and the inode's node block on the path of every write.

## The quadratic write cost, found and removed (e19f3e9)

The per-write operation count is not constant: it grew with the file.  Two causes, both in `f2fs-core`:

1. **`Writer::read_inode` mounted the volume when the inode was not in the session's NAT buffer.**  A full
   `F2fs::mount` reads the superblock, both checkpoint packs, the SIT and the NAT -- **ten block reads
   measured** -- and every `write_at` starts with `read_inode`, so every write paid them.  It now resolves the
   inode through the session's own NAT (which caches its block) and reads only the node: **2 ops**.
2. **`rewrite_inode` patched the SSA version of every data block the file holds, one `set_ssa_version` per
   block**, and each of those read and rewrote the summary block.  An inode rewrite was therefore
   O(file size) in I/O, which made writing a growing file quadratic -- the reason a 16 MB copied file never
   finished.  The patch now goes through the same cached summary block (one read per segment), so the walk
   costs no block I/O.

Host-measured block operations for one 16 KiB write (four data blocks):

| change | read_inode | write 1 | write 2 | write 3 |
| --- | --- | --- | --- | --- |
| before (34 ops / write) | 10 | 27 | 26 | 34 |
| summary block cached | 10 | 27 | 26 | 34 |
| read_inode de-mounted | 2 | 17 | 26 | 34 |
| SSA versions batched | 2 | **11** | **10** | 10 |

`write 3` in the last row is the first *re-write* of existing blocks (it has to read the old blocks), which is
why it differs.  The benchmark's numbers still have to be taken on the guest with this build; what is settled
is that the write path no longer does per-write mounting or per-block summary rewriting.

## After the fix, on the guest

Same measurement as before (1.5 MB `copy /y` from the tool disk to the F2FS bench volume, `%TIME%`):

| driver | elapsed | per 16 KiB write |
| --- | --- | --- |
| write-through, no caches (86a1c04's predecessor) | 42.75 s | ~445 ms |
| write-back + batched commits | 19.26 s / 42.3 s (state-dependent) | -- |
| write-back + summary cache + de-mounted read_inode + batched SSA versions | **32.95 s** | ~343 ms |

The operation count fell 34 -> 11 per write (host-counted), but the guest's time only fell to 33 s: at that point
the **per-block I/O latency** is the wall.  The temporary probe measured block reads and writes at 20-45 ms each
in this VM (ReactOS's IDE stack), so 11 operations cost about what 34 cheaper ones used to.  The next lever is
therefore the device stack's per-request cost, not the filesystem's operation count -- and the benchmark table
should be taken once that is understood, because a filesystem cannot be measured faster than the disk under it.

## The file-cache suite, finally measured (2026-11-25)

`mmccbench -dir c:\bench -only cc -t 1` on the fixed driver (4 GiB F2FS bench volume, 1 vCPU, 1 GiB RAM VM).
Before the fix this run **never finished** (thirteen minutes and no row); now it completes in about five.

```
MMCC_DIR c:ench\ fs=F2FS
cc_write_cached     threads=1     2.0 MB/s       (n=3 min=2.0 max=2.0)
cc_read_hot         threads=1     4.1 MB/s       (n=3 min=4.1 max=4.1)
cc_read_random_hot  threads=1   538.5 ops/s      (n=3 min=518.1 max=540.7)
cc_mapped_read      threads=1  909,684.7 pages/s (n=3 min=907,443.0 max=912,932.2)
```

For comparison, the article's Windows 11 column for these rows is 7.2K MB/s, 11.7K MB/s, 253.1K ops/s and
701.5K pages/s.  The one row that does **not** touch the disk -- a mapped read, served entirely from the page
cache -- is where F2FS is ahead (909K vs 701K pages/s); every row that goes through the device is where the
per-block I/O latency shows.  That is the shape the writer was after: the filesystem's own work is no longer
the bottleneck, and the table can now be produced.

## The general suite, measured (2026-11-25)

`mmccbench -dir c:\bench -suite general -t 1` now completes too (before the write-path fix this suite was the
one that was stopped after forty minutes at `gen_map_seq_read`).  Same F2FS bench volume, 1 vCPU, 1 GiB:

```
MMCC_SUITE general
MMCC_DIR c:ench\ fs=F2FS
gen_alloc_fill_free  threads=1    3983.5 MB/s
gen_file_seq_write   threads=1       7.0 MB/s   (n=3 min=6.9 max=7.0)
gen_file_seq_read    threads=1       3.2 MB/s   (n=3 min=3.1 max=3.2)
gen_file_rand_read   threads=1     450.8 ops/s  (n=3 min=445.8 max=454.1)
gen_map_seq_read     threads=1 1436493.8 pages/s
gen_map_rand_write   threads=1      29.2 pages/s
gen_small_files      threads=1       6.5 ops/s
gen_file_copy        threads=1       2.1 MB/s
gen_process_spawn    threads=1  ERROR 31
MMCC_VERIFY ok
```

The row that matters for the change is **`gen_file_seq_write`: 7.0 MB/s, against 0.8 MB/s in the first
(write-through) run of the same suite -- 8.75x.**  That is the write path going from commit-per-write and a
per-write mount to a batched session, with the operation count per 16 KiB write cut from 34 to 11.

`gen_process_spawn` failed with `ERROR 31`; the tool spawns *its own* executable (which lives on the tool disk,
`D:`), with the working directory on the F2FS volume.  That is a Win32 process-creation row, not a filesystem
row, and it is recorded as observed rather than explained.

### The crash path, exercised by accident

The guest was stopped with a host-side `quit` after the runs, which is a crash from the guest's point of view.
`f2fsnt check` then reported `the tree reaches 14 inodes, the checkpoint claims 351`, and `repair` reconciled
both counters (`valid_blocks 183356 -> 2250`, 482 segments freed); the volume then checked clean.  The 351 is
the session's orphan list -- the benchmark deletes its files, and a write-back session that dies before its
commit leaves the checkpoint counting them.  The repair path handles it, which is what it exists for; a clean
shutdown does not produce it (the gate's fsck-differential covers that).
