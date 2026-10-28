## 2026-10-28, the torture round: copy in, reboot, copy out, and a write path that stops at a segment boundary

This is the section to insert into `docs/vm-evidence.md`.  It reports two things: the entry-bar
round that **passes** (a subset, both ends verified twice, both volumes clean), and the run of the
**full** dataset that **found a defect in the write path** and could not finish because of it.

### (1) What was run

`scripts/torture/` now builds and sequences the whole round: `make-dataset.py` (existing),
`build-media.sh` (new), `guest/torture.c` (new), `run.sh` (new).  Three pieces of media per run,
all built from one dataset directory:

| media | what it is |
| --- | --- |
| `src.iso` | ISO9660/Joliet CD, `xorriso`; the read-only source, mounted by the guest as `E:` |
| `d.img` | 256 MiB MBR disk, one partition at LBA 2048, `mkfs.f2fs`-formatted, empty; the volume under test |
| `e.img` | the same, empty; the "external storage" the data is copied off to |

The boot sequence is one system disk (the installed ReactOS 0.4.16-i386 image) plus those three:
boot, `torture in`, clean shutdown via `system_powerdown`, boot again, `torture out`, clean
shutdown, then extract both partitions with `dd` and verify them on the host with `f2fsnt`.

Three deviations from the README's diagram, all **measured** rather than assumed:

* **The drive letters are not `X:`/`D:`/`E:`.**  An installed ReactOS assigns `C:` to the system,
  `D:` to the first F2FS disk, `E:` to the **CD-ROM**, and `F:` to the second F2FS disk — the same
  ordering trap 8 describes.  The guest probes all 26 letters and logs the census; the round's own
  log line is `RESOLVE src-cd=E:\ (auto)` / `RESOLVE dst-volume=D: (auto)`, and phase 2 uses `D:`
  and `F:`.  Nothing in the harness hard-codes a letter: the source is found by `index.txt` on the
  CD, the copy-in target as the empty fixed drive that is not the system drive, and the copy-out
  source as the fixed drive that carries the copied tree.
* **The driver is demand-start, not boot-start.**  The installed image's service key reads
  `Type=2`, `Start=3`, `ImagePath=System32\drivers\f2fs.sys` (read from `SYSTEM` with a hive
  reader, not guessed).  So the startup script starts it with `sc start f2fs`, which answers
  `STATE : 4 RUNNING` and `SC EXIT 0`, and the serial log shows
  `Loading: \SystemRoot\System32\drivers\f2fs.sys` then
  `f2fs.sys: registered as a filesystem; majors=17 handlers=15`.
* **COM1 is not available to the guest probe** (`CreateFileW("COM1")` → win32=2): with
  `DEBUGPORT=COM1` the kernel debugger owns the port.  The transcript therefore goes to a file on
  `C:` and the host finds the completion line by scanning the raw system image for a per-run token
  (`TORTURE-DONE phase=in token=<run>-in result=ok`).  The token is load-bearing: a grep for
  `TORTURE-DONE phase=in` alone matched the injected `TORTURE.EXE` binary at t=0, measured.

**Why the source carries an index.**  The dataset's names cannot exist on ISO9660: a directory
record is at most 255 bytes in total, so the 255-byte name does not fit at all; Joliet stops at
64 (103 with `-joliet-long`); the primary tree is one case.  The CD therefore carries short data
names (`data/f00001.bin`) plus `index.txt`, written on the host from the manifest, which maps each
data file to the name it must have on the volume.  The copy-in direction walks the CD's tree with
`FindFirstFile`/`FindNextFile` and translates each file through the index; the copy-out direction
walks the F2FS volume and needs no translation, because by then the names are real.

### (2) The full dataset: the write path stops at a segment boundary

The first run used the whole 326-file, 9,711,785-byte dataset.  It ran for 13.5 s and then **could
not continue**, and the volume it left behind cannot be opened by either our reader or the
reference checker.

What the guest asked for: 1,372 driver entries, 746 `create` requests, **255 creates completed**
(largest inode 253), 251 valid inodes in the checkpoint.  What it got:

```
FILE FAIL rel=boundary/size-0.bin stage=create-dst win32=3      <- 241 of these
...
FILE FAIL rel=many/small-0297.txt stage=mkdir-parent win32=1392 <- and 82 of these
```

`win32=1392` is `ERROR_FILE_CORRUPT`.  In the trace, the last create to complete is
`create completing ino=253 action=2`; after it, every further create reaches `create resolving` and
stops — no `create decided`, no completion — while the guest's next 82 files fail at their first
operation (`mkdir-parent`) with `ERROR_FILE_CORRUPT`.  (The first
241 failures are a bug in **that run's guest program**, not the driver: the parent-creation loop
also fired on the terminating NUL and made a directory with every file's own name.  That is why the
trace's inodes are directories, and why that run's file count is not evidence — the checkpoint
below is.)

**The checkpoint is what the driver published.**  The layout was decoded with the field offsets
this repository measured (`cur_node_blkoff` at 68, `ckpt_flags` at 132, `checksum_offset` at 164).
The two packs, oldest first:

| pack | `checkpoint_ver` | `cur_node_blkoff[0]` | `valid_block_count` | `valid_inode_count` |
| --- | --- | --- | --- | --- |
| One (block 512) | `0x6de22341` | **510** | 505 | 251 |
| Two (block 1024) | `0x6de22342` | **512** | 507 | 252 |

`blocks_per_seg` is 512.  The newest pack says the current node segment has **no block left**
(`blkoff == blocks_per_seg`) instead of having moved to a new segment — the last commit published
an out-of-range current-segment offset.  Both checkers refuse it, each in its own words:

```
$ f2fsnt info d-after-phase1.img
f2fsnt: corrupt filesystem: ERROR_INVALID_CURSEG

$ fsck.f2fs -f d-after-phase1.img
Info: CKPT version = 6de22342
[f2fs_do_mount:3644] Checkpoint is polluted
```

Our reader's refusal is exactly the `cur_node_blkoff[i] >= blocks_per_seg` check
(`crates/f2fs-core/src/checkpoint.rs`); the reference checker reports the same checkpoint as
polluted.  **This is the round's finding**: a write-through session cannot survive the current node
segment filling.  It takes about 255 commits on a freshly `mkfs.f2fs`-formatted 255 MB volume —
each write-through commit costs two blocks in the hot node log.

To say what the volume held at its last *valid* commit, the older pack was copied over the newer
one in a **copy of the image** (forensic only, clearly labelled): it lists 251 inodes, 238 of them
directories and 2 files — the directories are that run's guest bug, as above.  No data was lost
from the finding: the invalid checkpoint is the one the driver wrote at shutdown, and it is the one
both checkers reject.

### (3) The completed round: a subset, both ends verified twice

Because the write path cannot take the full set, the completed round ran a **subset** and says
exactly what it ran: `make-dataset.py --many 30 --max-size 65537` — 53 files, 247,377 bytes, the
boundary files up to and including 65,537 bytes, 30 `many/` files, the awkward names, the deep
paths and the case pair.  The 1 MiB and 4 MiB boundary files were left out on purpose: at 4 KiB
requests they alone would exceed the commit budget the defect above allows.

Two boots, both clean (`system_powerdown` → `f2fs.sys: clean shutdown; volume marked clean` →
`Entering sleep state S5`), no assertion in either serial log.

| | copy in | copy out |
| --- | --- | --- |
| requests | 64 KiB read / 64 KiB write | 4 KiB read / 4 KiB write |
| guest summary | `files=53 ok=53 failed=0 dirs_ok=14 bytes=247377 seconds=3.764` | `files=53 ok=53 failed=0 dirs_ok=14 bytes=247377 seconds=6.598` |
| boot wall clock | 41 s | 40 s |
| driver loaded | yes | yes |
| clean shutdown | yes | yes |
| assertion in serial | 0 | 0 |

The host's verdicts, each `verify.py --image` run **twice** (the rule from the README: a single
mismatch is a re-read, not a verdict) and `f2fsnt check` twice:

| volume | `verify.py --image` | `f2fsnt check` | `fsck.f2fs -f` |
| --- | --- | --- | --- |
| `D:` after phase 1 | **pass / pass** | pass / pass | — |
| `D:` after phase 2 (after the reboot) | **pass / pass** | pass / pass | **state 105**, 10 checks all `[Ok..]` |
| `E:` after phase 2 (copy out) | **pass / pass** | pass / pass | **state 105**, 10 checks all `[Ok..]` |
| pristine `mkfs.f2fs` volume (control) | — | — | state 185, `Corrupted valid nat_bits` |

`E:` after phase 1 held **0** files, which is the control that phase 2 is what fills it.  Both
volumes hold 53 files and 14 directories (68 inodes, which is `0x44` in the fsck counters, matching
`valid_inode_count`); the sizes sum to 247,377 bytes at each end.  Every extracted partition was
`cmp`-verified against its disk's partition range before it was checked, and `fsck.f2fs` did not
rewrite either input (`fsck_input_changed_* = no`), so 105 is the volume the guest left, not a
repaired one.

The awkward part is not the numbers, it is that **every file's SetEndOfFile was refused and the
files are still right**.  In both phases, all 53 files logged:

```
FILE WARN rel=boundary/size-4096.bin stage=set-eof win32=87 size_query=ok answered=0 written=4096
```

win32=87 is `ERROR_INVALID_PARAMETER`; the size query on the same handle answers **0**, the size the
file had when it was created, not the size the writes gave it.  The write path sets `i_size` itself,
so the bytes are on the volume and the host's verification is what says so.  The copy uses the four
calls the brief asks for — `CreateFileW`, `ReadFile`, `WriteFile`, `SetEndOfFile`, plus
`SetEndOfFile`'s companion size query — and the measurement is that this driver refuses
`SetEndOfFile` on every file and answers the query with a stale size.  That is a finding, and it is
reported rather than papered over.

### (4) What this round found, in order of severity

1. **The write path cannot survive its own current segment filling.**  ~255 write-through commits
   on an empty 255 MB volume, then `cur_node_blkoff[0] == blocks_per_seg`, every later request
   `STATUS_FILE_CORRUPT_ERROR`, and a volume that `fsck.f2fs` calls *"Checkpoint is polluted"*.
   (Full run above; commit `7a5562c5f9`, image `d2f6dd96…`, 1,065,443 bytes.)
2. **`SetEndOfFile` is refused (`STATUS_INVALID_PARAMETER`, win32=87) after a write**, and the
   `FileStandardInformation` query on the same handle reports the create-time size (0) instead of
   the live size.  The copy is still byte-exact because the write path updates `i_size`.
   Measured 53/53 in each direction; `f2fsnt stat` on the volume shows the true sizes.
3. **A 64 KiB read request against a 65,535-byte file on the ReactOS CDFS source fails with
   `ERROR_NOACCESS` (998)** — the first subset run lost exactly that one file to it.  The harness now
   bounds each read by the source's own size (queried once with `GetFileSizeEx`), which also checks
   the source against the index.
4. **A lowercase `i` in a file name created by a Win32 program on this guest becomes `_`.**  The
   program's log, `tort-i?.log`, landed on the FAT volume as `tort-_.log` / `tort-_t.log`, so the
   host could not find it by the name it asked for.  (The same Turkish-locale character mapping bit
   the ISO build on the host: `xorriso` under `tr_TR` wrote `MAN_FEST.SHA256` and `_NDEX.TXT` into
   the primary tree.)  The harness now uses upper-case, no-`i` names, and falls back to cmd's
   redirected stdout, which carries the same transcript.
5. **`verify.py --image` had two defects of its own**, both in this directory and both fixed:
   its extra-file audit split every `f2fsnt ls -R` line on the last space, so a name containing a
   space was silently dropped from the audit; and it counted the listing's **directories** as files,
   so every subdirectory on a volume came back as `EXTRA` and no volume with one could pass.  The
   first was measured on a host-built volume; the second on the same one (13 directories reported
   as extras).

### (5) What the round did not do, and why

* **The full 326-file dataset did not complete**, and the reason is (4.1), not time: the write path
  stops at ~255 commits.  The subset is the largest round the current driver can finish; it is 53
  files and 247,377 bytes, exactly as written above.
* **`--big` (the 12 MiB indirect-node file) was not attempted.**  It cannot get past the same
  boundary — it would need ~190 commits of writes alone — and a run that measured the defect twice
  more would not add to (4.1).
* **No Windows kernel.**  ReactOS 0.4.16-i386 under QEMU/KVM is the only kernel this has run on.
* **The corrupt volume was not repaired.**  `f2fsnt repair` was not run and `fsck.f2fs -f` was
  only used on copies, so the invalid checkpoint is preserved in
  `/var/tmp/torture-work/run-20261028T101335Z/` (the volume images themselves were deleted for
  space; the checkpoint values, the serial trace, both checkers' verdicts and the last-valid-pack
  listing are kept).
* **One boot in an earlier run (10:19Z) exited 25 s in with no panic text**, and per the round's
  runbook note it is now known that a `pkill -9 -f '^qemu-system-i386'` from a concurrent round
  kills every QEMU on the box.  That exit is recorded as an external kill, not as a driver finding;
  the run was repeated (three later runs completed both phases).

### Artifacts

Everything is under `/var/tmp/torture-work/`; the passing run is `run-20261028T104046Z/` and the
full-dataset run that found the defect is `run-20261028T101335Z/`.  Each directory has a generated
`README.md` and a `hashes.txt`; the small files are the evidence and the large images are
regenerable (`run.sh` rebuilds all of it).

* the built driver: `build-driver.log` (`DRIVER IMAGE OK`, 17 `ntoskrnl` imports),
  commit `7a5562c5f96021f019760b9c2db1441b8733f88f`, `F2FS.SYS` 1,065,443 bytes,
  sha256 `d2f6dd96330614afa4f1f096d2e3069a62b1f25a4ef44173c004bbbbc960d016`;
* the guest probe: `TORTURE.EXE` 281,733 bytes,
  sha256 `fcd9f3096105bd243e3b7a6e35ad826ff88bca45444c441f962da4b15b9b8dcc`;
* the media: `src.iso` 720,896 bytes sha256 `f27edeee…`, `d.img` / `e.img` with their pristine
  partition hashes in `facts.tsv`;
* the verdicts: `verify-d-after1-{1,2}.txt`, `verify-e-after2-{1,2}.txt`,
  `verify-d-after2-{1,2}.txt`, `check-*.txt`, `fsck-pristine.txt`, `fsck-d-after2.txt`,
  `fsck-e-after2.txt`, `ls-d-after2.txt`, `ls-e-after2.txt`, `info-*.txt`;
* the guest's own transcripts: `guest-startup-in.log`, `guest-startup-out.log` (cmd's redirected
  stdout, which is the full transcript on this guest), and the driver's trace in `serial-in.log`
  (1,717 lines) and `serial-out.log` (3,979 lines);
* the defect run: `facts.tsv`, `serial-in.log` (5,817 lines, 746 creates, 255 completions),
  `verify-*.txt` (`MISSING` × 326), `fsck-d-after2.txt` (`Checkpoint is polluted`),
  `checkpoint-decoding.txt` (both packs, field by field, with the verified offsets and the method),
  `forensic-last-valid-ls.txt` / `-info.txt` (the older pack's view of the volume).
