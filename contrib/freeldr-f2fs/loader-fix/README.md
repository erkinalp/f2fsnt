# FreeLoader Linux boot: relocating a >1 MiB kernel through the second stage

Status: **fixed, verified end to end.** Journey
`10-f2fs-happy-big-payload` passes with the payload's own
`E2E:F2FS:PAYLOAD:CHECKSUM:OK` marker; journeys 09, 01 and 02 stay green.

* patch: [`loader-fix.patch`](loader-fix.patch) (2 files, +149/−23)
* evidence: [`evidence/`](evidence) (before/after serial logs, run output, control run)
* helper: [`run-10-unparked.sh`](run-10-unparked.sh) — historical, see "The harness parking" below

This patch is **only** the loader half.  The driver lives in
[`../glue/freeldr-f2fs.patch`](../glue/freeldr-f2fs.patch) (7 files), and the two are disjoint: applying both
to a clean `4d1717400d8` reproduces the scratch tree file-for-file.  They were previously *both* the same
nine-file export, so each README described something narrower than its own file — and applying both would
have failed on the overlap.  Minimal patches, verified by composition, are cheaper than the trust they save.

Journey 10 is unparked as of `f1bb0b3`, so the documented command runs and passes directly
(§6); `scripts/e2e/f2fs-boot.sh all` reports `passed: 01 02 09 10`, `pending: 11 12 13 14 15`,
`failed: none`.  Re-measured 2026-10-27 against a rebuild of the PR branch: **10 passed, 0 pending,
0 failed**, i.e. the suite has since grown to all ten and stays green.

---

## 1. Symptom

A 13 MiB payload read from f2fs mounts, opens (`ino 4, size 13633024`) and is read
completely — all 104 × 128 KiB chunks, indirect node levels included — and then QEMU
triple-faults: `Exception 0D`, `EIP` inside the second stage loader. The FAT control run
fails identically, so the f2fs reader is not involved.

## 2. Measurement

The journey's own note (`load=0x245000`) and the bisect (an image ending at 0x200000 is
entered, one ending at 0x220000 is not) both fit one layout, which I measured directly by
dumping the loader's page map from `LinuxReadKernel` (temporary instrumentation, removed
from the final patch; the full log is
[`evidence/before-fix-serial.log`](evidence/before-fix-serial.log)):

```
E2E-MEM: image=&__ImageBase=00200000 ...            <- rosload.exe is loaded at 0x200000
00000000-00001000 FirmwarePermanent
00001000-00008000 FirmwareTemporary
00008000-0000f000 OsloaderStack                 <- 32-bit loader stack (survives)
0000f000-0006a000 LoadedProgram                 <- freeldr.sys, the FIRST stage
0006a000-0007b000 FirmwareTemporary             <- page lookup table
0007b000-0007d000 SystemCode
0007d000-0009f000 Free memory
0009f000-000f0000 FirmwarePermanent
000f0000-00100000 SpecialMemory
00100000-00200000 OsloaderHeap                  <- 1 MiB default heap
00200000-00245000 LoadedProgram                 <- rosload.exe, the SECOND stage (0x45000)
00245000-00fff000 Free memory
00fff000-01000000 SpecialMemory
E2E-MEM: kernel allocated at 00245000 (0xd00000 bytes), end 00F45000
```

Two facts follow, and they are the whole bug:

1. `MmAllocateMemoryAtAddress(13 MiB, 0x100000)` fails because the 13 MiB has to be
   contiguous and free: `[0x100000, 0x200000)` is the loader's heap and
   `[0x200000, 0x245000)` is **the second stage loader itself** (this tree loads
   `rosload.exe`, `SizeOfImage = 0x45000`, at 0x200000, and it imports `Mm*`/`Fs*` from the
   first stage). The first free 13 MiB run therefore starts exactly at 0x245000 — which is
   why the fallback address in the journey note is `0x245000` and not something round.
2. The destination is not negotiable: a `LOAD_HIGH` kernel must end up at 0x100000, so
   `BootLinuxKernel` copies `[0x245000, 0xF45000)` down to `[0x100000, 0xF45000)` — and
   the range being overwritten *contains the code performing the copy* (rosload at
   0x200000..0x245000, together with its `REGS` block, its import table and the
   `_Relocator16Boot` thunk). `rep movsd` destroys the instruction it is executing about
   1 MiB into the copy; the heap at 0x100000..0x200000 dies too, but harmlessly.

The bisect is explained by the same layout: an image ending at 0x200000 writes
`[0x100000, 0x200000)` (heap only), one ending at 0x220000 writes 0x200000..0x220000
(rosload's `.text`).

## 3. Why "reserve rosload's image" is not a fix

Reserving rosload's image in the page map changes nothing about the fault: the image at
0x200000 is *already* marked `LoadedProgram`, which is precisely why the 13 MiB allocation
fails and gets staged elsewhere. The page map decides **where the staging copy goes**; it
cannot move the **destination**, which the Linux boot protocol fixes at 0x100000. Any fix
that only changes the staging placement (or the loader's load address) just moves the
collision to a different kernel size — it is a workaround with a size-shaped hole in it.

The real invariant that is broken is: *the code performing the relocation must not be
inside the range it is relocating over.* ReactOS's original comment in `linux.S` says the
copy is safe "because this code executes between 0000:8000 and 0000:FFFF" — true when
FreeLoader was one image below 1 MiB, false since this tree grew a second stage at
0x200000.

## 4. The fix

`LinuxReadKernel` now allocates **one page more** than the kernel, and `BootLinuxKernel`'s
downward path moves the copy loop plus the real-mode hand-off into that page and jumps
there:

* the stub page is `ROUND_UP(source + KernelSize, PAGE)`, i.e. inside the loader's own
  allocation and **above** the end of the write range (`max(source, target) + KernelSize`,
  with `target < source` here). So the stub cannot overwrite itself, for any kernel size;
* the stub is position independent and touches only registers: `ESI`/`EDI`/`ECX` = source/
  target/size, `EBX` = the `REGS` block (also copied into the page at
  `LINUX_STUB_REGS_OFFSET`), `EBP` = the address of `Relocator16Boot`, read *before* the
  copy from the import slot (`__imp__Relocator16Boot`, not the thunk — the thunk is in the
  image that is about to disappear). `Relocator16Boot` itself lives in the first stage
  below 1 MiB and survives, which is what makes the hand-off possible at all;
* `reloc_up` (a non-`LOAD_HIGH` kernel, target 0x10000) is untouched — see §8.

The stub is **54 bytes** of the 256 (`LINUX_STUB_REGS_OFFSET`) available in its page, measured with
`check-stub-size.sh` against the built object.  It grew from 38 bytes when both directions were folded into
one stub page.

The size is **not** checked by the assembler.  An earlier version used
`.if (LinuxRelocationStubEnd - LinuxRelocationStub) > LINUX_STUB_REGS_OFFSET` / `.error`, which fails with
"non-constant expression" once the stub spans the direction branch — and it fails the same way with a plain
literal bound, so the cause is the labels rather than the `HEX()` macro.  `check-stub-size.sh` measures the
exported labels from the built object instead, and a check outside the assembler cannot be defeated by its
constant folding.

Files:

| file | change |
|---|---|
| `boot/freeldr/freeldr/linuxboot.c` | allocate `LinuxKernelSize + PAGE_SIZE` (both the preferred-address and the fallback allocation), with the reason |
| `boot/freeldr/freeldr/arch/i386/linux.S` | `reloc_down` builds and enters the stub; stub + its size check added; the stale "we can overwrite low memory" comment replaced by the actual invariant |

Both are applied to the scratch tree `/var/tmp/libernt-src` and exported as
`loader-fix.patch` (`git apply -p1` from the tree root). Nothing else in that tree was
touched.

### The file is assembled twice, and the first version only compiled under one of them

`arch/i386/linux.S` is fed to **`as`** (GCC and clang) *and* to **MASM (`ml`)** in the MSVC jobs.  The
dialect is therefore the intersection of the two, and the tree's `asm.inc` exists to widen that
intersection: it maps `PUBLIC` to `.global`, defines `HEX()`, and so on.  Constructs outside the
intersection compile everywhere the developer looks and fail only in CI:

| GNU-only construct | why it broke | portable spelling |
|---|---|---|
| `jbe 1f` | MASM reads `1f` as a malformed number (`A2048: nondigit in number`) | a named label |
| `.balign 16` | not a MASM directive (`A2008`) | dropped — the stub is byte-copied, nothing needs it |
| `.backward:` / `.handoff:` | a leading `.` makes MASM read a directive (`A2008`) | plain label names |
| `.globl X` | GNU-only; the tree spells it `PUBLIC X` | `PUBLIC X` |

Measured: PR #103 run 40543238046, job `build-msvc (i386, amd64_x86)`.  That job was the **only** failure
among ten — the nine gcc and clang jobs all passed — which is exactly why a single-compiler local build
cannot find this class of bug.  After the port, the GCC build is unchanged in behaviour (`all`: 10 passed,
0 pending, 0 failed, journey 10 still green) and the stub still measures 54 bytes; the MASM side is
necessarily verified by CI rather than here, because this host has no `ml`.

## 5. Build

```sh
cd /var/tmp/libernt-src/output-GCC-i386-debug && ninja freeldr rosload
```

(no work to do on a clean tree; after applying the patch the last lines are)

```
[6/10] Linking C executable boot/freeldr/freeldr/rosload.exe
[7/10] Linking C static library boot/freeldr/freeldr/libfreeldr_common.a
[8/10] Linking C executable boot/freeldr/freeldr/freeldr_pe.exe
[9/10] Generating freeldr.sys
```

## 6. Boot

`run 10-f2fs-happy-big-payload`, the documented command (journey 10 is unparked as of
`f1bb0b3`, see §9):

```sh
cd /home/erkinalp/f2fsnt
scripts/e2e/f2fs-boot.sh run 10-f2fs-happy-big-payload \
    --boot-files /var/tmp/libernt-src/output-GCC-i386-debug/boot/freeldr/freeldr
```

Output ([`evidence/after-fix-journey10-documented.out`](evidence/after-fix-journey10-documented.out)):

```
[e2e] step 1/4 build fixture (10-f2fs-happy-big-payload)
wrote /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/payload.img: 96 MiB f2fs, label E2EF2FS, populated from /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/volume
[e2e] step 2/4 boot FAT16 partition (16 MiB, VBR from fat.S)
wrote /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/boot.fat: 16777216 bytes, FAT16, 512-byte clusters, 32478 clusters, 3 file(s), 1414 cluster(s) used, 15532 KiB free
[e2e] step 3/4 assemble disk (p1 FAT16 16 MiB @2048, p2 f2fs 96 MiB @34816, mbr from dosmbr.S)
[e2e]   p1 active type=0x06 start_lba=2048 count=32768 offset=1048576 bytes
[e2e]   p2        type=0x83 start_lba=34816 count=196608 offset=17825792 bytes
[e2e] step 4/4 boot QEMU (accel kvm, hard timeout 180s, stop on marker)
[e2e]   note     : all 2 soft marker(s) present

[e2e] PASS 10-f2fs-happy-big-payload (FreeLoader reads a >11.56 MiB payload from f2fs (indirect node levels))
[e2e]   serial log: /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/serial.log
[e2e]   qemu cmd : /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/qemu.cmd
[e2e] artifacts: /home/erkinalp/f2fsnt/target/e2e/runs/10-f2fs-happy-big-payload/serial.log (image removed; pass --keep to retain it)
```

## 7. Serial evidence — the payload alive, and byte-perfect

Last three lines of
[`evidence/after-fix-journey10-serial.log`](evidence/after-fix-journey10-serial.log)
(104 × `read 131072 bytes` precede them — the whole 13 MiB, read before the relocation):

```
(/boot/freeldr/freeldr/lib/fs/f2fs.c:346) trace: F2FS: read 131072 bytes at 0xce0600
E2E:F2FS:PAYLOAD:ALIVE
E2E:F2FS:PAYLOAD:CHECKSUM:OK sum=0x9da60000
```

`CHECKSUM:OK` is the payload's verdict on itself: it checksums every dword of the image it
was handed **at 0x100000**, folding each dword with its own address. The number is
independently reproducible from the pattern generator alone:

```
$ python3 -c 'import struct
n=13*1024*1024; t=0
for i in range(n//4): t=(t+(((i*2654435761)&0xFFFFFFFF)^(0x100000+i*4)))&0xFFFFFFFF
print("0x%08x"%t)'
0x9da60000
```

So the image really is at 0x100000, in order, complete: not "the loader got further".

The fix is structural, not tuned to 13 MiB — the same run with a 24 MiB payload
(generated with `scripts/e2e/payloads/linux-probe.py --kernel-bytes $((24*1024*1024))`,
pass 2 of the run in this session) also passes:

```
E2E:F2FS:PAYLOAD:ALIVE
E2E:F2FS:PAYLOAD:CHECKSUM:OK sum=0x53d00000
```

which is the generator's own expected value for that payload.

## 8. Regressions

[`evidence/regressions.out`](evidence/regressions.out), same build, same harness:

```
[e2e] PASS 09-f2fs-whole-file-payload (FreeLoader reads a whole file from f2fs and enters it)   rc=0
[e2e] PASS 01-fat-payload-probe (FreeLoader reads a file from partition 2 (FAT) and jumps to it) rc=0
[e2e] PASS 02-harness-detects-a-dead-payload (Harness detects a payload that never runs)         rc=0
```

and the whole suite ([`evidence/all-summary.out`](evidence/all-summary.out)):

```
[e2e] passed : 01-fat-payload-probe 02-harness-detects-a-dead-payload 09-f2fs-whole-file-payload 10-f2fs-happy-big-payload
[e2e] pending: 11-f2fs-mixed-case-config 12-f2fs-unsupported-feature 13-f2fs-bare-mkfs 14-f2fs-crashed-volume 15-f2fs-subdir-inline-data
[e2e] failed : none
```

Journey 09 matters beyond "still green": its 768 KiB kernel is *also* staged at 0x245000
and relocated down to 0x100000, i.e. it now exercises the stub path with a small image
(and still checksums `sum=0x49e68000`).

Not fixed, unchanged, pre-existing: the `reloc_up` path (a non-`LOAD_HIGH` kernel loaded at
0x10000) still copies in place and would also clobber the stage-2 image for an image larger
than ~1.9 MiB. Such kernels cannot exist in practice (16-bit real-mode kernels are bounded
by low memory; `LOAD_HIGH` has been universal since 2.6), the file already carries a
`FIXME` about it, and the stub cannot be reused there because for an upward move the page
above the source is *inside* the destination. It is out of scope here and is called out
rather than silently left.

## 9. The harness parking (now removed, by the harness owner)

While this bug was open, journey 10 carried a `JOURNEY_PENDING_REASON`, and `cmd_run`
therefore printed `[e2e] PENDING …` and returned 77 **without building or booting** (measured:
the documented command exited 77 in 13 ms). That file belongs to the harness workstream, so
this patch never touched it; the evidence for this fix was produced with
`run-10-unparked.sh`, which loads the shipped harness byte-for-byte and only clears the
parking marker in memory.

The harness owner removed the parking in `f1bb0b3` and verified the documented command
independently (same checksum, `0x9da60000`, recomputed from the byte stream on that side).
`run-10-unparked.sh` is kept only as a record of how the evidence was gathered and is no
longer needed; it can be deleted at any time.

## 9b. Control: the extra page alone is not the fix

To show that the relocator — and not the allocator, the extra page, or luck — is what makes
this pass, `reloc_down` was reverted to the pristine `rep movsd`-in-place loop while keeping
the `LinuxKernelSize + PAGE_SIZE` allocation, rebuilt, and run against the same journey:

```
[e2e] FAIL 10-f2fs-happy-big-payload ...
[e2e]   missing  : /E2E:F2FS:PAYLOAD:ALIVE/ /E2E:F2FS:PAYLOAD:CHECKSUM:OK/
```

The serial log again ends with the 104 reads and no payload output — the same failure as
before the fix. Restoring the stub and rebuilding (byte-identical to `loader-fix.patch`)
turns it green again. So the load-bearing change is the copy no longer executing inside the
range it rewrites; reserving memory, allocating more, or moving the staging copy cannot
substitute for it.

## 10. Real fix, or a workaround for this tree's allocator?

**A real bug fix, and specifically not an allocator workaround.** The allocator is behaving
correctly: it refuses to hand out memory that the second stage's image occupies, and
`MmAllocateMemoryAtAddress` failing at 0x100000 is a true statement about the machine, not a
defect. The defect is in `BootLinuxKernel`, which assumed it could perform the relocation
from inside the destination range — an assumption left over from the single-image layout and
contradicted by the tree's own memory map. The patch removes that assumption at its source
(the copy no longer executes from the region it rewrites, for any kernel size), and it does
not touch the allocator, the page map, the loader's load address, or the boot protocol's
0x100000 rule. Nothing in it is size-tuned: the stub page is derived from the actual
allocation, and the 24 MiB run above confirms it.

The one thing it deliberately relies on is the two-stage architecture it lives in: the
hand-off calls `Relocator16Boot` through the loader's import slot, because that function
stays resident below 1 MiB in the first stage. That is why `EXTERN
__imp__Relocator16Boot:DWORD` is used instead of `offset _Relocator16Boot` (the thunk is in
the image being overwritten).

## 11. Reverting / re-applying

```sh
# revert
cd /var/tmp/libernt-src
git apply -R /home/erkinalp/f2fsnt/contrib/freeldr-f2fs/loader-fix/loader-fix.patch

# or re-apply onto a pristine main-nt10 checkout
cd /var/tmp/libernt-src
git apply /home/erkinalp/f2fsnt/contrib/freeldr-f2fs/loader-fix/loader-fix.patch

cd output-GCC-i386-debug && ninja freeldr rosload
```

(The scratch tree had no other modification to either file, so `git checkout` on those two
paths is equivalent to reverting.)

## Checking the stub's size (the guard the assembler would not do)

`check-stub-size.sh <build-dir>` measures the relocation stub in the built object and fails if it has grown
past `LINUX_STUB_REGS_OFFSET` (256), the offset inside its scratch page where the REGS block for
`Relocator16Boot` lives.  Overrunning that offset would overwrite the very block being handed to real mode,
and the symptom would be "the kernel does not start", a long way from the cause.

The assembly-time guard (`.if (End - Start) > LIMIT` / `.error`) cannot be used any more: since the stub
gained its direction branch the expression reports **"non-constant expression"**, with a literal bound as
well as the `HEX()` macro, so the cause is the labels rather than the macro.  The labels are therefore
`.globl` and measured from outside:

```
$ contrib/freeldr-f2fs/loader-fix/check-stub-size.sh /var/tmp/libernt-src/output-GCC-i386-debug
stub size: 54 bytes of 256 (0xd0..0x106)
```

A guard that runs outside the assembler cannot be defeated by the assembler's constant folding, which is the
only reason it is a shell script and not an `.if`.
