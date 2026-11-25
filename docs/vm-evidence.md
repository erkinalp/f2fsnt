# Runtime evidence: the driver on ReactOS

Every claim in [STATUS.md](../STATUS.md) about the *kernel driver* rests on observations in this file.  The
host suites verify the core; this is what verifies the NT side, and it is deliberately a transcript rather
than a summary.

The setup is in [vm-runbook.md](vm-runbook.md): ReactOS 0.4.16-i386 on QEMU, the driver copied to
`C:\ReactOS\system32\drivers\f2fs.sys`, loaded with `sc start f2fs`, an F2FS image made by `mkfs.f2fs` +
`sload.f2fs` attached as a second IDE disk with an MBR partition.  Kernel messages come over a serial port
(`/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200`).

## The driver loads and registers

```
Loading: \SystemRoot\System32\drivers\f2fs.sys at AE98E000 with f6 pages
f2fs.sys: registered as a filesystem; majors=17 handlers=11
```

and `sc start f2fs` reports `STATE: 4 RUNNING`.  Getting this far cost the decorated stdcall imports, the
`dlltool -k` flag, and an inline replacement for the `KeGetCurrentIrql` that ReactOS does not export.

## A volume is offered, and the mount succeeds

```
f2fs.sys: entry major=13 irql=0                 # IRP_MJ_FILE_SYSTEM_CONTROL, IRP_MN_MOUNT_VOLUME
f2fs.sys: exit  major=13 status=0x00000000      # STATUS_SUCCESS
```

Nineteen block reads precede that exit, at offsets that are exactly the on-disk layout: 0 (superblock),
2097152 (checkpoint, block 512), 2125824 (SIT), 4194304 (NAT, block 1024), 10485760 (main area, block
2560).  All at `PASSIVE_LEVEL`.

## `dir D:\` lists the volume

```
f2fs.sys: cursor from=0 bytes=528 next=5        # five entries in 528 bytes of records
f2fs.sys: cursor from=5 bytes=0   next=5        # the enumeration ends
```

```
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

01/28/1601  04:55 PM                 0
               1 File(s)             0 bytes
               0 Dir(s)  14,216,018,921,745,090,984 bytes free
```

**Two defects are visible in that output**, and both are recorded in STATUS.md: the name is blank and the
free-space figure is impossible.  The records themselves are *correct*, which the host test
`the_listing_records_carry_name_inode_and_type` establishes by finding `dir` by name in a listing built from
a volume this project formatted -- so the blank name is between the record and ReactOS's display.

## A file opens, with the right inode

```
f2fs.sys: create resolved text='/hello.txt' disposition=1
f2fs.sys: create decided
f2fs.sys: create completing ino=5 action=1
```

`hello.txt` *is* inode 5 in that image (the host's `ls` says `ino=5`), so the name resolves correctly and the
create is about to complete with `FILE_OPENED`.  **No read IRP follows** -- there is no `entry major=3` --
which is the last defect on the path and is where the next session should start.  The difference to look at
is that a *directory* create (the root, `ino=3`) completes and its requests follow normally.

*That was true of the build under test then.  The round of 2026-10-27/28 below is that "next session": the
read IRP now arrives and completes, and the bytes it delivers are wrong.*

## The ACL round trip is a host test, not a VM one

`security_round_trips_through_the_nt_layer` drives `query_security` and `set_security` -- the same two
functions the `IRP_MJ_QUERY_SECURITY`/`SET_SECURITY` handlers wrap -- over a volume the project formatted, and
asserts `0755 -> 0640, uid 4242, gid 4343` reads back.  The handlers themselves have been built and linked
into both driver images but **not exercised on ReactOS**; that is stated in STATUS.md rather than implied.

## 2026-10-27/28: a write is refused, so "a write survives a remount" is not reachable

`docs/roadmap.md` names the next piece of evidence as a write recorded through the driver, flushed,
remounted, and read back.  This round attempted exactly that and ended in a **negative result with a measured
cause**: every write-intent operation through `f2fs.sys` fails with `STATUS_NOT_IMPLEMENTED`, so no file
write is ever recorded, so there is nothing for a remount to have to preserve.

The driver under test was built from commit `18564fc` with `OPT_LEVEL=0 scripts/build-driver.sh i686`
(992659 bytes, sha256 `83a9f7134998a96b44371ebbcf7a54a75d89145fcd8129b9889797303fe82bc8`;
`check-driver-image.py` OK, 17 `ntoskrnl.exe` imports).  `git diff --stat 18564fc..HEAD -- crates/` checked
at the end of the run, when HEAD was `3dbb9fe`, showed nothing in `crates/f2fs-nt/src` or
`crates/f2fs-core`, so the image and the trace below are one thing.

### The volume, and why it has two kinds of file

A fresh volume was made for this round, carrying one inline file and one file with data blocks, because the
read path has to be exercised before a read-back can prove anything:

```
truncate -s 267386880 fs.img
mkfs.f2fs -f -l VMVOL fs.img
printf 'F2FS-ON-NT hello\n' > seed/hello.txt                          # 17 bytes
python3 -c "open('seed/big.txt','wb').write(b'0123456789ABCDEF'*400)"  # 6400 bytes
sload.f2fs -f seed -t / fs.img
```

The host confirms the split: `hello.txt` is ino 5 with `inline: data=true`, `big.txt` is ino 4, 6400 bytes,
`inline: data=false`.  The image went at LBA 2048 of a 256 MB MBR disk (type 0x83) and was attached as
`ide0-hd1`; the installed ReactOS image carries the service key from the previous round, so the driver is
started with `sc start f2fs` after the new image is copied over `C:\ReactOS\system32\drivers\f2fs.sys`.

```sh
qemu-system-i386 -enable-kvm -M pc -m 1024 -smp 1 \
  -hda reactos.img -hdb disk.img -cdrom drv3.iso -boot c \
  -serial file:serial.log -display none -vnc 127.0.0.1:4 \
  -monitor unix:mon.sock,server=on,wait=off -no-reboot
```

The guest-side probe is a scratch C program on the data CD (`vmprobe3.exe`, not repository code).  It finds
the volume by opening `hello.txt` on each letter, reads both files with byte-level output, and then attempts
the three write-intent operations, printing `GetLastError` and `RtlGetLastNtStatus` for each failure.

### The mount is fine, and the reads are not

```
Loading: \SystemRoot\System32\drivers\f2fs.sys at AE82A000 with bb pages
f2fs.sys: registered as a filesystem; majors=17 handlers=15
f2fs.sys: entry major=13 irql=0
...
f2fs.sys: create resolved text='/hello.txt' disposition=1
f2fs.sys: create decided
f2fs.sys: create completing ino=5 action=1
...
f2fs.sys: entry major=3 irql=0
f2fs.sys: read: handler entered
f2fs.sys: read length=65536 offset=0
f2fs.sys: read: ino=5
f2fs.sys: read: mounted
f2fs.sys: read: inode
f2fs.sys: read: done
```

`sc start f2fs` reports `STATE: 4 RUNNING`, access that does not go through a directory enumeration works,
and the probe's own output is:

```
=== f2fs vmprobe3 (probe) ===
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=275
  head: 00 00 00 00 00 00 00 00 00 00 00 33 4d 52 41 00
  tail: 00 00 00 33 4d 52 41 00
[R2] big.txt (data blocks): n=6400 sum=15469
  head: 00 00 00 00 00 00 00 00 00 00 00 33 4d 52 41 00 10 90 b0 00 00 00 00
00 00 00 00 00 00 00 00
  tail: 00 00 00 00 00 00 00 00
```

The counts are the files' sizes, and the bytes are not the files' bytes.  `hello.txt` should sum to 1256 and
start `46 32 46 53` (`F2FS`); `big.txt` should sum to 372000 and start `30 31 32 33` (`0123`).  The same
`big.txt` read again after a reboot (below) returned `sum=16529`, so the delivered bytes are not a
consistently-wrong block either: they differ between boots.  The read IRP is issued and completes with
`read: done`; what it delivers into the caller's buffer is wrong.  That is why the read-back half of the
target cannot be a proof today even in principle.

### Every write-intent operation returns STATUS_NOT_IMPLEMENTED

```
[A] CreateFile CREATE_ALWAYS: FAILED err=1 ntstatus=0xc0000002
[B] CreateFile GENERIC_WRITE big.txt: handle=0000007c
[B2] WriteFile: FAILED err=1 ntstatus=0xc0000002
[B3] FlushFileBuffers: ok
[C] CreateDirectory: FAILED err=1 ntstatus=0xc0000002
[R3] read back vmprobe.txt: FAILED err=2 ntstatus=0xc0000034
```

`0xC0000002` is `STATUS_NOT_IMPLEMENTED`; it is **not** `0xC00000A2` `STATUS_MEDIA_WRITE_PROTECTED`, so the
mount is read-write and the refusal is the writer's.  `err=1` is `ERROR_INVALID_FUNCTION`, ReactOS's DOS
mapping of that status.  `0xC0000034` for the read-back is `STATUS_OBJECT_NAME_NOT_FOUND`: the file was
never created.

The serial log places the refusal.  A create-for-write resolves and decides, and then nothing follows -- no
context stored, no completion:

```
f2fs.sys: create resolved text='/vmprobe.txt' disposition=5
f2fs.sys: create decided
f2fs.sys: entry major=0 irql=0            # the next request: no ctx store, no create completing
```

A directory create has the same shape, so the earlier reading that "a directory create does work" does not
survive this run: `disposition=2` reaches `create decided` and never completes, and the probe's
`CreateDirectoryA` returns FALSE with `0xC0000002`.  What *does* work is opening an existing file with
`GENERIC_WRITE`: that is a `Step::Open`, it completes, and then `IRP_MJ_WRITE` *is* reached and refused
inside the handler:

```
f2fs.sys: create resolved text='/big.txt' disposition=1
f2fs.sys: create decided
f2fs.sys: create completing ino=4 action=1
f2fs.sys: entry major=4 irql=0             # IRP_MJ_WRITE
f2fs.sys: entry major=9 irql=0             # IRP_MJ_FLUSH_BUFFERS
```

so `IRP_MJ_WRITE is never reached` is true only for the create-for-write path, and `[B3] FlushFileBuffers:
ok` is not a durability result: it flushed a device that had no writer and nothing pending.

### The cause, isolated on the host

The mechanism was narrowed on the host, with the same `f2fs-core` the driver links, over a copy of a volume
formatted the same way (the previous round's `vol-fs.img`; `/var/tmp/vm-work/hostprobe`, scratch code, three
modes):

```
$ hostprobe probe-clean.img control
control: created ino=8 and committed
control: read back after remount: "HOST-WRITE-OK\n"

$ hostprobe probe-dirty.img mount
mount: open_repairing + checkpoint(false) done (volume now 'in use')

$ hostprobe probe-dirty.img writer
writer: Writer::open -> Err(Unsupported { what: "volume was not cleanly unmounted; the repairing entry point
replays its journals" }) ...
```

The control shows the core's create/commit/remount path is intact.  The other two modes replay what the
driver does: `perform::mount_and_repair` (`perform.rs`) calls `writer.checkpoint(false)` on **every** mount,
which marks the volume "in use"; `Writer::open` (`mutate.rs`, `open_with`) refuses a volume whose checkpoint
is not cleanly unmounted (`was_dirty && !repair`), and **every** write path (`create`, `write`,
`set_end_of_file`, `remove`, `set_security`) opens its writer with `Writer::open`.  `Error::Unsupported`
maps through `volume::ntstatus_for` to `STATUS_NOT_IMPLEMENTED`, which is the `0xC0000002` the guest prints.
The mount and the first write therefore disagree with each other: the mount declares the volume in use, and
the write path is written to refuse exactly that state.  **The tests already pin both halves separately and
never join them**: `perform.rs:1130` asserts `Writer::open(&dev).is_err()` with the message `"mounting marks
the volume dirty"`, and the comment beside it says a clean shutdown is what makes the volume openable
strictly again -- but no host test mounts a volume and then writes a file through `perform::create`.

**No `WriteMode` was exercised.**  `WriteMode::default()` is `WriteThrough`, but `perform::write` reads
`state.volume.write_mode` *after* it opens the writer, and the writer never opens; no write reached
`write_at`, so neither mode was exercised and this round says nothing about either.

### What did persist: the mount's and the shutdown's checkpoints

The one kind of write the driver does perform is its own checkpoint, and those are durable across a reboot.
(They are writes the driver *issues* to the disk device through `IrpBlockDevice`; they are not
`IRP_MJ_WRITE` requests arriving at `f2fs.sys`.)  The host reads the same volume at each step:

| when | checkpoint version | state |
| --- | --- | --- |
| made by `mkfs.f2fs`/`sload.f2fs` | 1171274375, pack One | cleanly unmounted, trimmed |
| after mount + clean shutdown in the guest | 1171274377, pack One | cleanly unmounted, compacted summaries, trimmed |
| after the next boot's mount, then the stop at the attribute fault | 1171274378, pack Two | compacted summaries, trimmed (in use) |

`system_powerdown` over the monitor shut the guest down cleanly, and the driver's own shutdown handler ran:

```
f2fs.sys: entry major=16 irql=0
f2fs.sys: clean shutdown; volume marked clean
```

The reboot then mounted version 1171274377 and wrote 1171274378, which is a block write, through the
driver's `IrpBlockDevice`, that a fresh boot read back.  The files on the volume are byte-identical before
and after the session (`f2fsnt cat | sha256sum` for both files), and `vmprobe.txt`/`vmprobe-dir` are absent
on the remount (`0xC0000034`), which is the honest other half of the negative result.

That checkpoint is *not* fsck-clean, though.  `fsck.f2fs -f` on a copy of the post-shutdown partition,
in the order it printed:

```
Info: CKPT version = 45d03a89
Info: Corrupted valid nat_bits in checkpoint
Info: Write valid nat_bits in checkpoint
Info: checkpoint state = 185 :  trimmed nat_bits compacted_summary unmount
[FSCK] valid_block_count matching with CP             [Ok..] [0x6]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x3]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x3]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x3]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] other corrupted bugs                           [Ok..]
```

Every counter agrees; the `nat_bits` the checkpoint declares valid do not, and fsck rewrites them before it
prints the state line.  The control is the same check on the pristine image, which passes without the
`nat_bits` line (`Info: checkpoint state = 181 :  trimmed nat_bits unmount`), so the disagreement is
introduced by what the driver wrote rather than inherited from `mkfs.f2fs`.  It is *not established*
whether it is new: the earlier `fsck-states.txt` filtered its output through `grep` for `[FSCK]` and
`checkpoint state`, so an `Info:` line about `nat_bits` would not have shown there either way.

### Two more defects met on the way

**The directory buffer trips ReactOS's own invariant.**  `dir D:\` on a volume holding one file,
`hello.txt` (the driver's trace reports `entries=3`):

```
f2fs.sys: cursor from=0 bytes=312 next=3
*** Assertion failed: DirInfo.FullDirInfo->NextEntryOffset == 0
***   Source File: ../dll/win32/kernel32/client/file/find.c, line 902
```

which then drops the console into KDB.  The invariant is that the last record terminates the chain; 312
bytes came back for three entries.  `STATUS.md` carries this as an open question rather than a solved one,
and this run adds only the numbers, not a cause.

**A plain `GetFileAttributesA` page-faults the kernel.**  Reproduced in a clean boot, *before* any assertion,
with a two-line probe (`attrtest.exe`, `GetFileAttributesA("D:\\hello.txt")`):

```
Entered debugger on last-chance exception (Exception Code: 0xc0000005) (Page Fault)
Memory at 0x00234000 could not be accessed
Eip:
<ntoskrnl.exe:1b6e91 (sdk/lib/crt/mem/i386/memmove_asm.s:58 (memmove))>
Frames:
<ntoskrnl.exe:6dde7 (ntoskrnl/io/iomgr/file.c:1274 (IopParseDevice))>
<ntoskrnl.exe:127177 (ntoskrnl/ob/obname.c:1001 (ObpLookupObjectName))>
<ntoskrnl.exe:11f031 (ntoskrnl/ob/obhandle.c:2612 (ObOpenObjectByName))>
<ntoskrnl.exe:6b42e (sdk/include/vcruntime/mingw32/intrin_x86.h:724 (IopQueryAttributesFile))>
<ntoskrnl.exe:708b0 (ntoskrnl/io/iomgr/file.c:3980 (NtQueryAttributesFile))>
```

`file.c:1274` is the `RtlCopyMemory(OpenPacket->BasicInformation, FileBasicInfo, ReturnLength)` of the
`QueryOnly`/basic-info path.  The driver's `BasicInformation` is 40 bytes and `serve` reports 40, so the
mechanism is **not** established here; what is established is that the fault is reproducible without the
directory assertion first, on the `NtQueryAttributesFile` path, and that it takes the machine down into KDB.

### What this round proves

* the driver built from `18564fc` loads, registers, and mounts the volume read-write on ReactOS; names
  resolve, an existing file opens for writing, and `IRP_MJ_READ`, `IRP_MJ_WRITE` and `IRP_MJ_FLUSH_BUFFERS`
  all arrive;
* every write-intent operation returns `STATUS_NOT_IMPLEMENTED` (`0xC0000002`), and the refusal is
  `Writer::open` against the volume `mount_and_repair` itself marked in use -- shown in the guest by the
  status and the missing completion, and isolated on the host by a control that works and a replay that
  refuses;
* a read delivers the right length and the wrong bytes, and the wrong bytes differ between boots;
* the checkpoint writes the driver does perform are durable across a clean shutdown and a reboot, read back
  by the next boot as a higher version; the volume's other contents are byte-identical; and that checkpoint
  fails one `fsck` check (`nat_bits`).

### What it does not prove

* **that a write survives a remount** -- none was recorded; the claim is not untested, it is unreachable;
* the mechanism of the read defect (the bytes are wrong; where they came from is not established);
* the mechanism of the `GetFileAttributesA` fault, or whether it is the same defect as the directory assert;
* whether the `nat_bits` complaint is new;
* anything about `WriteMode::WriteBack`, which no run has ever selected.

### Artifacts

All under `/var/tmp/vm-work/`, on the `run3/` copies of the images:

* `run3/serial-run3-session1-full.log` -- the mount, the probe, the clean shutdown (this section's quotes);
* `run3/serial-run3-after-reboot.log` -- the remount, the read-back, and the `GetFileAttributesA` fault;
* `run3/probe3.png`, `run3/probe3-crop.png` -- the probe's output on screen;
* `run3/probe3-readback.png` -- the same probe after the reboot;
* `run3/attrtest.png` -- the screen at the fault;
* the images, with their hashes:
  `run3-fs.img` (`sha256 1e72ddd4ca9098827be83e400b03ce1939e2c715af054830fdefc9b1db45be86`), the volume
  before the guest;
  `run3/vol-after-shutdown.img` (`sha256 3f0d3ebb7c8d24eff22c8bce77f7708d20a693d486f3e4f779d09bb7d6df75f2`),
  the partition after the clean shutdown;
  `run3/vol-after-reboot-crash.img`
  (`sha256 de3db05c5c3667f31cec8f9f5ffa93e6ac3a40f5062f7fd64ea2cd963db33a60`), the partition after the
  reboot's mount and the stop;
  `run3/disk.img` (`sha256 a3d3e8329b6e200aeb9fad0732afcbff0d1b0c3a923dd718721029189ca424aa`) and
  `run3/reactos.img` (`sha256 e6df445cef43adf86ae3d140871d66e2419ed20a5edafd7fa705bd4eb3b68a2d`), the two
  disks the last boot ran on;
* `run1/serial-phase1-assert-fault.log` -- the directory assertion;
* `hostprobe/` -- the host reproduction, and `probe-src/` -- the C probes.

### The same refusal on the earlier image (`11a6296`)

The refusal was met before `18564fc`, on an image built from `11a6296` (2026-10-27 21:39): 985,515 bytes,
sha256 `14c417da60211856e69c0430b7ef61ec5a6f6e261e0834d606032310bcc4407c`, `check-driver-image.py` OK.
The volume was the fresh 255 MiB `mkfs.f2fs -l VMVOL` + `sload.f2fs` image kept as `vol-fs.img` -- the one
the host reproduction above uses -- in an MBR partition at LBA 2048 of a 256 MB disk, mounted through the
installed ReactOS after `sc start f2fs` (`registered as a filesystem; majors=17 handlers=15`).  The guest was
a stock command prompt, so this is the symptom rather than a probe's status code:

```sh
OPT_LEVEL=0 scripts/build-driver.sh i686     # 985,515 bytes, sha256 14c417da...
qemu-system-i386 -enable-kvm -M pc -m 1024 -smp 1 \
  -drive file=reactos-work.img,format=raw,if=ide,index=0 \
  -drive file=vol-disk-clean.img,format=raw,if=ide,index=1 \
  -drive file=drv3.iso,media=cdrom,if=ide,index=2 \
  -boot c -serial file:serial-final.log -display none \
  -vnc 127.0.0.1:2 -monitor unix:mon.sock,server=on,wait=off -no-reboot
```

```
C:\Documents and Settings\Administrator>echo F2FS-WRITE-1 > D:\hello.txt
Can't redirect to file D:\hello.txt
C:\Documents and Settings\Administrator>mkdir D:\newdir
Incorrect function.
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

34/31893/30152  12:64 AM                 0
               1 File(s)             0 bytes
               0 Dir(s)  14,216,018,921,745,090,984 bytes free
```

The serial stops at the same place and no `IRP_MJ_WRITE` is issued (`grep -c 'major=4' serial-final.log` is
`0`):

```
f2fs.sys: create resolved text='/hello.txt' disposition=5
f2fs.sys: create decided
```

*Incorrect function.* is Win32 `ERROR_INVALID_FUNCTION` (1), the DOS spelling of `STATUS_NOT_IMPLEMENTED` --
the same status the probe above prints as `0xc0000002` -- and on this image it is what `mkdir`'s
`CreateDirectory` answers too, so the refusal is not specific to a file create.

The dirty state was measured directly on this image, without a probe: `fsck.f2fs` on the clean volume says
`checkpoint state = 181 : trimmed nat_bits unmount`; after **one** mount of a fresh copy of it, with QEMU
killed before any shutdown, the same partition says `184 : trimmed nat_bits compacted_summary
sudden-power-off`; and a clean shutdown through the monitor writes `185 : ... unmount` and prints
`f2fs.sys: clean shutdown; volume marked clean`.  That is one mount, one kill, one clean shutdown -- the
checkpoint half of the table above, independently of the `18564fc` run.

Artifacts: `/var/tmp/vm-work/serial-final.log`, `final-write-fail.png`, `final-mkdir.png`, `final-dir.png`,
`fsck-states.txt`, `vol-fs.img` (`sha256 e1e7de66...`), `f2fs-11a6296.sys` (the built image,
`sha256 14c417da...`; `target/` has been rebuilt since, so this copy is the one that ran),
`vol-part-final.img` (after the clean shutdown), `vol-part-dirtytest.img` (after one mount and a kill).  The
run proves the same refusal, not durability: no write reached the writer, so there was nothing for a remount
to preserve.

## 2026-10-28: the writes land, and the volume they land on does not survive them

The previous section ended with `STATUS_NOT_IMPLEMENTED` on every write and named the cause: the mount
dirties the volume with `checkpoint(false)`, and every write path then called `Writer::open`, which refuses
exactly that state.  Commit `683158e` added `open_writer` (`perform.rs:970`), which opens through
`Writer::open_repairing`.  This round asked the two questions that fix existed to answer, and the answers
came out different from each other:

* **every write-intent operation now succeeds except `DeleteFile`** -- `CreateFile` with `CREATE_ALWAYS`,
  `WriteFile` of 6400 bytes, `FlushFileBuffers`, `WriteFile` of 24 bytes into an existing file, and
  `CreateDirectory` all report success, and `IRP_MJ_WRITE` and `IRP_MJ_FLUSH_BUFFERS` arrive;
* **the bytes a write produced do survive a clean shutdown and a reboot** -- the host's own reader returns
  the 6400-byte file byte for byte (`sha256` match) from the partition extracted after the reboot, and the
  in-place overwrite of a second file is there too, with its untouched tail intact;
* **but the volume the writes leave behind is not consistent**, `f2fsnt check` reports three problems on it,
  `fsck.f2fs -f` asserts on four counts, the `nat_bits` complaint of the previous round is unchanged, and a
  *second* write session on the same volume destroys the root inode so thoroughly that the next boot cannot
  open `D:\hello.txt` at all.

So "a write survives a remount" is true of the **data** and false of the **volume**, and the volume is what
the next mount has to read.  The damage is not a VM artefact: it reproduces on the host, deterministically,
from the same sequence of `f2fs-core` calls that the NT layer makes, with no driver in the loop (below).

### The image under test

Built from the tree at `683158e` (`git status --porcelain -- crates/` was empty at build time) with the
documented command, and the check afterwards printed what it is supposed to:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 993524 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 3409a0814ab413c038902da76ae51d4761509fd91bcfc7d163c51e676ed57672`.  That file went to the guest by
copying it off a data CD over the installed system's `C:\ReactOS\system32\drivers\f2fs.sys`, and the
console's own `dir` reports **993,524 bytes** afterwards -- the same byte count -- so the image that ran is
the image that was built.  Two more things say `open_writer` is the code in it: the image's symbol table
still names `perform11open_writer` (three references, `open_repairing` beside them), and the behaviour
below is what that helper exists to allow, a write that reopens the volume the mount itself dirtied.

One correction to `docs/vm-runbook.md` that cost a round here: on an **installed** ReactOS the letters are
`C:` system, **`D:` the second disk -- the F2FS volume -- and `E:` the data CD**, not `D:` for the CD as in
the live-CD round.  `copy D:\f2fs.sys ...` answers *"The volume does not contain a recognized file system"*,
which is correct: that is the F2FS volume, unclaimed until the driver runs.  The probe was run from `E:`.
No `dir D:\` and no `GetFileAttributes` were used; the two guest-killing defects of the previous round did
not appear.

**The tree moved while this was being measured.**  `HEAD` was `95b97de` by the end of the session, four
commits past the image, one of them (`4475d87`) a fix for the wrong read bytes.  `crates/f2fs-core` and
`crates/f2fs-host` are unchanged between `683158e` and `95b97de`, so the writer defect below is still
there -- the host reproduction was re-run against the current tree and fails identically -- while the wrong
read bytes quoted here are a property of the image that ran, not of `HEAD`.  Everything in this section is
the `683158e` image unless it says otherwise.

### What the guest printed, on a fresh volume

A fresh volume was made the same way as last round, one inline file and one file with data blocks, and put
at LBA 2048 of a 256 MB MBR disk (type 0x83):

```
truncate -s 267386880 fs.img
mkfs.f2fs -f -l VMVOL fs.img
printf 'F2FS-ON-NT hello\n' > seed/hello.txt                          # 17 bytes
python3 -c "open('seed/big.txt','wb').write(b'0123456789ABCDEF'*400)"  # 6400 bytes
sload.f2fs -f seed -t / fs.img
```

The driver was started (`sc start f2fs` -> `STATE : 4 RUNNING`), and the probe -- `vmprobe3.c` from the
previous round, extended with a write whose content the host can regenerate byte for byte -- was run once:

```
=== f2fs vmprobe4 (write) ===
payload: len=6400 sum=627105
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=275
[R2] big.txt (data blocks): n=6400 sum=16254
[A] CreateFile CREATE_ALWAYS: handle=0000007c
[A2] WriteFile: ok 6400 bytes
[A3] FlushFileBuffers: ok
[B] CreateFile GENERIC_WRITE big.txt: handle=00000080
[B2] WriteFile: ok 24 bytes
[B3] FlushFileBuffers: ok
[C] CreateDirectory: ok
[D2] DeleteFile: FAILED err=87 ntstatus=0xc0000003
[R3] read back vmprobe.txt: n=6400 sum=153241
[R4] read back big.txt: n=6400 sum=213011
=== done ===
```

Every `FAILED ... ntstatus=0xc0000002` of the previous round is gone.  The payload's sum is computed in the
guest (`627105`) and independently on the host from the same formula, and they agree, so what the guest
believes it wrote is known.

The driver's trace shows the writes arriving, for the first time in this project:

```
f2fs.sys: create resolved text='/vmprobe.txt' disposition=5
f2fs.sys: create completing ino=6 action=2
f2fs.sys: entry major=4 irql=0              # IRP_MJ_WRITE
f2fs.sys: entry major=9 irql=0              # IRP_MJ_FLUSH_BUFFERS
f2fs.sys: entry major=18 irql=0             # IRP_MJ_CLEANUP
...
f2fs.sys: create resolved text='/big.txt' disposition=1
f2fs.sys: create completing ino=4 action=1
f2fs.sys: entry major=4 irql=0
f2fs.sys: entry major=9 irql=0
...
f2fs.sys: create resolved text='/vmprobe-dir' disposition=2
f2fs.sys: create completing ino=7 action=2
...
f2fs.sys: create resolved text='/vmprobe-tmp.txt' disposition=5
f2fs.sys: create completing ino=8 action=2
f2fs.sys: entry major=4 irql=0
f2fs.sys: create resolved text='/vmprobe-tmp.txt' disposition=1
f2fs.sys: create completing ino=8 action=1
f2fs.sys: entry major=5 irql=0              # IRP_MJ_SET_INFORMATION -- the delete
```

`action=2` is `FILE_CREATED` and `action=1` is `FILE_OPENED`, so ino 6, 7 and 8 are new inodes the driver
created on the volume, and the write and flush IRPs follow them.

### What `DeleteFile` is refused by

`0xC0000003` is `STATUS_INVALID_INFO_CLASS`, and `err=87` is its DOS spelling.  The handler serves
`FILE_DISPOSITION_INFORMATION` (class 13) and answers everything else with `classes::unserved_class()`,
which is exactly this status (`classes.rs:117`).  ReactOS's `DeleteFile` therefore sends a class this driver
does not serve; which class it sends is **not measured** here, because the driver does not log the class it
refused.  Reading a class number off the ReactOS source would be an external claim and is not made.

### The process never comes back to the prompt

After the last line of the probe the console never prints its prompt again, in every run of the write probe
(one on a fresh volume, two on the volume of the first session).  The guest is idle while it happens -- one
CPU tick in five seconds, nothing further in the serial log -- and the shutdown at the end of the session
lists it: `VMPROBE4.EXE is still RUNNING (00000314)`.  A read-only run of the same probe *does* return to
the prompt, so the difference is the writes.  On the two-run volume the second run went further and ReactOS
said what it thought of it:

```
f2fs.sys: create length=16 maximum=18
f2fs.sys: create resolving                   <- /big.txt, and no "resolved" follows
f2fs.sys: entry major=0 irql=0
... four more creates, each stopping at "create resolving" ...
(ntoskrnl/io/iomgr/irp.c:1200) Broken driver did not complete!
```

so at least one request was left uncompleted and the requests behind it never ran.  **No mechanism is
established** for either form of the stall; what is established is that it needs a write to happen, that it
is reproducible, and that a clean shutdown still completes around it (below).

### The host on the partition the shutdown produced

`system_powerdown` over the monitor ran the driver's shutdown handler, and the checkpoint it wrote is the
one the host reads:

```
f2fs.sys: entry major=16 irql=0
f2fs.sys: clean shutdown; volume marked clean
(drivers/bus/acpi/osl.c:937) Entering sleep state S5.
```

```
dd if=disk2.img of=vol3-after-session.img bs=512 skip=2048 count=522240
checkpoint : version 1290024070 in pack Two, 10 live blocks, 4 nodes, 4 inodes
state      : cleanly unmounted, compacted summaries, trimmed
```

That checkpoint is nine versions past the pristine one (`1290024061`), so the writes went through the
checkpoint machinery rather than sitting in some cache.  And the file the guest wrote is there, byte for
byte:

```
$ f2fsnt cat vol3-after-session.img /vmprobe.txt > cat-vmprobe.txt
$ python3 payload.py cat-vmprobe.txt
len 6400 sum 627105 sha256 475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc
file cat-vmprobe.txt len 6400 sum 627105 sha256 475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc
MATCH
```

and so is the in-place overwrite of `big.txt`, with the rest of the file untouched:

```
00000000: 4f56 4552 5752 4954 452d 4f4b 2d32 3032  OVERWRITE-OK-202
00000010: 362d 3130 2d32 380a 3839 4142 4344 4546  6-10-28.89ABCDEF
00000020: 3031 3233 3435 3637 3839 4142 4344 4546  0123456789ABCDEF
```

**This is the first time in this project that a write issued by the guest has been read back by the host
and agreed.**  It is also the only trustworthy half of the round: the guest's own read of the same file
returns `n=6400 sum=153241`, which is the read defect of the previous section, unchanged -- the length is
right and the bytes are not.  The host's answer is the one to believe, because the host reads through
`f2fs-core` against the raw image with nothing in between, and its `sha256` is compared against bytes
regenerated from the formula the guest used.

### The remount

The same partition was booted again (`-hdb disk2.img`, same driver already installed on `C:`) and the
read-only probe asks what the volume looks like now:

```
=== f2fs vmprobe4 (read) ===
payload: len=6400 sum=627105
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=275
[R2] big.txt (data blocks): n=6400 sum=16047
[R3] vmprobe.txt: n=6400 sum=14449
[R4] big.txt after the overwrite: n=6400 sum=15250
[R5] open vmprobe-dir: absent
=== done ===
```

So after a reboot the volume **mounts**, `D:` serves `hello.txt`, and the file that was written in the
previous boot is **there with the right length** -- its inode and its size survived.  `vmprobe.txt` did not
exist before the write, so `[R3] n=6400` cannot be anything but the file the guest created.  `[R5]` is the
first sign of the damage: the directory that `[C] CreateDirectory: ok` claimed to create cannot be opened.

A second clean shutdown, extracted again, says the write is still byte-exact after two boots
(`sha256 475121a5...`), and the checkpoint advanced by two more versions (`1290024072`), so the remount and
the second shutdown neither damaged the data nor fixed the inconsistency.

### What the writes cost the volume

`f2fsnt check` on the post-shutdown partition, and `fsck.f2fs -f` on a copy of it, in the order they
printed:

```
$ f2fsnt check vol3-after-session.img
problem: /: "vmprobe-dir" points at inode 7, which does not exist
problem: root: link count is 3, the tree implies 2
problem: the tree reaches 5 inodes, the checkpoint claims 4
checked 5 inodes, 16923 bytes, 10 live blocks in 119 segments
3 problem(s) found
```

```
Info: CKPT version = 4ce43486
Info: Corrupted valid nat_bits in checkpoint
Info: Write valid nat_bits in checkpoint
Info: checkpoint state = 185 :  trimmed nat_bits compacted_summary unmount
[ASSERT] (sanity_check_nid: 492)  --> SIT bitmap is 0x0. blk_addr[0x1806]
[ASSERT] (fsck_chk_inode_blk:1042)  --> ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
[ASSERT] (sanity_check_nid: 429)  --> nid[0x7] nat_entry->ino[0x7] footer.ino[0x8]
[ASSERT] (fsck_chk_inode_blk:1108)  --> ino: 0x3 i_links: 3, real links: 2
NID[0x7] is unreachable, blkaddr:0x1805
[FSCK] Unreachable nat entries                        [Fail] [0x1]
[FSCK] SIT valid block bitmap checking                [Fail]
[FSCK] valid_block_count matching with CP             [Ok..] [0xa]
[FSCK] valid_node_count matching with CP (de lookup)  [Fail] [0x5]
[FSCK] valid_node_count matching with CP (nat lookup) [Fail] [0x6]
[FSCK] valid_inode_count matched with CP              [Fail] [0x5]
[FSCK] free segment_count matching with CP            [Ok..] [0x6f]
[FSCK] other corrupted bugs                           [Fail]
```

Two entries point at ino 7, and ino 7 is the directory.  Ino 8 -- the file `[D]` created -- has no dentry
at all and does not appear.  The root's link count counts the directory it cannot find.

**The nat_bits defect persists, unchanged.**  The control is the pristine volume, which says the opposite
word about the same field:

```
Info: CKPT version = 4ce4347d
Info: Checked valid nat_bits in checkpoint
Info: checkpoint state = 181 :  trimmed nat_bits unmount
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
... every [FSCK] line [Ok..], "other corrupted bugs [Ok..]"
```

`Checked` versus `Corrupted` is the whole comparison, and it is the same one the previous round made: the
pristine image passes, the driver's checkpoint does not, and nothing about `683158e` changed that.

### The damage is in the writer, not in the VM: reproduced on the host in one command

The same sequence of `f2fs-core` calls the NT layer makes, driven from a scratch program against a copy of
the same formatted image, with no driver and no ReactOS in the loop.  Two models of `perform`'s writer
lifetime, and the difference between them is the finding:

| model | result |
| --- | --- |
| every operation opens its own writer and commits (`open_repairing` each time) | `f2fsnt check`: *no problems found*; 6 inodes, `vmprobe.txt` 6400 bytes, the directory and the temp file all present |
| `perform::write`'s cached writer, kept in `DeviceState`, plus per-request writers for create and mkdir | the **same three problems the guest produced**, including `"vmprobe-dir" points at inode 7, which does not exist` |

The second model is the guest's real ordering, not an approximation: `perform.rs:504` installs one writer in
`DeviceState` on the first `IRP_MJ_WRITE` and keeps it; `perform::create` opens its **own** writer
(`perform.rs:367`, `:556`, `:563`) and commits it; and the flush handler commits the **cached** one
(`perform.rs:619`).  So while the probe's `[D]` writes ten bytes into the file the create path just made,
that write goes through a writer whose NAT and SIT predate the file, and the commit it triggers publishes a
checkpoint from that stale state -- the inode is dropped while the dentry, written into a directory block the
cached writer also rewrites, stays.  In the reproduction the stale write *succeeded* (`cached write_at(8):
ok 10`), which is what makes this silent.

`perform::cleanup` (`perform.rs:617`) exists to commit on `IRP_MJ_CLEANUP` but the handler does not call it
-- `dispatch.rs:401` completes the request without touching the writer -- so the commit-on-close the roadmap
describes does not happen; with write-through that changes nothing, because every write has already
committed, and it is not what breaks this volume.

The **severity depends on the run**, which is why two sessions are reported.  On the one-run volume the
root survives and only the last two creates are lost.  On the two-run volume -- the second run being the one
whose creates stalled with *"Broken driver did not complete!"* -- the root inode itself is gone, and the
next boot cannot open `D:\hello.txt`:

```
=== f2fs vmprobe4 (read) ===
payload: len=6400 sum=627105
volume: NO drive letter carries hello.txt
=== done ===
```

with the host agreeing on the same partition:

```
$ f2fsnt check vol-after-session1.img
problem: /: inode 3 unreadable: corrupt filesystem: ERROR_INCONSISTENT_FOOTER
$ fsck.f2fs -f
[ASSERT] (sanity_check_nid: 429)  --> nid[0x3] nat_entry->ino[0x3] footer.ino[0x6]
NID[0x3] is unreachable, blkaddr:0x1806
NID[0x4] is unreachable, blkaddr:0x1804
NID[0x5] is unreachable, blkaddr:0x1801
NID[0x6] is unreachable, blkaddr:0x1806
NID[0x7] is unreachable, blkaddr:0x1805
NID[0x8] is unreachable, blkaddr:0x1807
```

The root's NAT entry points at the block that carries ino 6's node, so the volume's own root inode reads as
`vmprobe.txt`'s.  That is the same stale-checkpoint mechanism one step further along, and it is **not**
isolated to a single call here; what is measured is the state, not the commit that produced it.  The mount
attempt on the next boot then fails: the driver prints `create resolving` for `/hello.txt` and no
`create resolved`, returns a failure to every letter the probe tries, and **logs no reason of its own** --
the remount refusal is silent, which is itself worth fixing.

### What this round proves

* `683158e` works for what it was for: with the driver built from it, `CreateFile` with `CREATE_ALWAYS`,
  `WriteFile` (6400 bytes and 24 bytes), `FlushFileBuffers` and `CreateDirectory` all succeed, and
  `IRP_MJ_WRITE` and `IRP_MJ_FLUSH_BUFFERS` are reached and complete;
* a file written through the driver is **on the medium**: after a clean shutdown, and again after a reboot
  and a second shutdown, the host's `f2fsnt cat` returns 6400 bytes whose `sha256` is the payload's, and an
  in-place 24-byte overwrite is present with its untouched tail intact;
* the volume that carries it is **not consistent**: three problems from `f2fsnt check`, four `fsck`
  assertions, and the `nat_bits` corruption of the previous round, unchanged, against a pristine control
  that is clean;
* the inconsistency has a **host-side cause that needs no VM**: one cached writer for `IRP_MJ_WRITE` plus
  per-request writers for create and mkdir, committed in that order, reproduces the same three problems
  deterministically; the same operations with one writer each do not;
* a second write session can leave the volume unreadable to itself, and its mount then refuses silently.

### What it does not prove

* **that a write survives a remount on a volume that stays usable** -- the data survives, the volume does
  not, and until the writer lifetime is fixed the two cannot be separated;
* which commit loses which inode in the guest: the host model matches the damage exactly, but it is a model
  of `perform`'s call order, not a trace of the driver's;
* the mechanism of the stall (the process that never exits, the create that never resolves) or whether it
  is the same defect as the lost inodes;
* which information class ReactOS's `DeleteFile` sends, and therefore why class 13 is not it;
* anything about `WriteMode::WriteBack`: `dispatch.rs:1407` still builds the volume with
  `WriteMode::default()`, the only assignments of `WriteBack` are in `perform.rs`'s tests, and there is no
  registry value or IOCTL that selects it.  **This round exercised write-through only**, so the six
  write-back ordering tests still have no VM behind them.

### Where the next person should start

Fix the writer lifetime, not the write path.  One writer per mounted volume -- or invalidate the cached one
on every other write operation -- and a test that mounts a volume, creates a file through a *second*
writer, then commits through the cached one and asserts the created inode still resolves.  That test fails
today on the host in one command, which is what makes it worth writing before another VM boot:

```
cp fs.img h.img
hostrepro h.img faithful     # mount, create, cached write, flush, cached write, flush, mkdir, create, cached write
f2fsnt check h.img           # -> "vmprobe-dir" points at inode 7, which does not exist
```

Only after that is the remount question answerable, because a volume whose checkpoint drops inodes cannot
distinguish a write that was lost from one that was never published.  The reproduction is unchanged at
`95b97de` -- `crates/f2fs-core` is byte-identical between the two commits -- so the fix belongs in
`perform`'s writer ownership, not in the core.

### Artifacts

All under `/var/tmp/vm-work2/`; `disk*.img` are the two 256 MB MBR disks, and each `vol*.img` is the
partition extracted with `dd bs=512 skip=2048 count=522240`.

* `serial-session3.log` -- the single write session: mount, the probe, the clean shutdown (this section's
  first quotes);
* `serial-session4-remount.log` -- the reboot, the remount, the read-back, the second clean shutdown;
* `serial-session1.log` -- the two-run session, the stalled creates, *"Broken driver did not complete!"*;
* `serial-boot2-remount.log` -- the boot that could not open `D:\hello.txt`;
* `probe4-write.png`, `boot3-probe-write.png`, `boot3-after-probe.png` -- the write probe's output on
  screen; `boot4-remount-read.png` -- the read after the reboot; `boot2-probe-read.png` -- the volume that
  would not mount; `sc-start.png` -- `sc start f2fs` and `dir ...\f2fs.sys` showing 993,524 bytes;
* the images, with their hashes: `fs.img`
  (`sha256 145c88734a378404deb729b2283b041339b749018dd4d365f7ffa96f6734f5d2`, the pristine volume),
  `disk2.img` (`b6c9f606ce07b5d208e2452eae7ca7a862d7122a454d7f7f33affaeca4880549`, the disk the write
  session ran on), `vol3-after-session.img`
  (`cbe9df31efeb1f18bd084c1d94f45004a7f0b0fd943be6b8064dcfb4899df333`, after the clean shutdown),
  `vol4-after-remount.img` (`dd602d3d979d1177f8ba0072763f0309ef9d3c2c2c6dd0d22072d24d944d047c`, after the
  reboot and second shutdown), `disk.img` / `vol-after-session1.img`
  (`2ed4729bab1117d522395e47c14318e9b91f22ece1ceef0c9e58938964ecd254`) and `vol-after-boot2.img`
  (`a49870238886b26318020c954219debc04f610e9b66c68f9de379e3ee4b28b9a`) from the two-run session;
* `cat-vmprobe.txt` (`sha256 475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc`) and
  `cat-big.txt` -- what the host read out of `vol3-after-session.img`;
* `host-check-results.txt` and `host-repro-results.txt` -- every `f2fsnt check` and `ls` quoted above;
  `fsck-pristine.txt`, `fsck-vol3-after-session.txt`, `fsck-session1.txt` -- the three `fsck` transcripts;
* `vmprobe4.c`, `vmprobe4.exe` (`42bacca9b937636c1f5f716c2808dcc0a60251e8ff96d86e226a880f1d9e77f3`),
  `payload.py` -- the probe and the payload the host regenerates from it; `drv.iso` and `drv2.iso` -- the
  data CDs (`F2FS.SYS` plus the probe);
* `hostrepro/` -- the scratch Rust program that reproduces the damage from `f2fs-core` alone (modes
  `mount`, `full`, `cached`, `faithful`).

## 2026-10-28, the same night: the reads return the file, the volume survives the writes, and `DeleteFile` is refused before it is ever a delete

The previous two sections ended with two fixes, both host-tested and neither confirmed on a guest:
`4475d87` (a read filled `UserBuffer` while the caller was given the never-written `SystemBuffer`) and
`ffe1241` (one cached writer published a checkpoint that omitted the create path's entries).  This section
is the guest run that was owed.  Both hold, and the volume now survives not one but two write sessions.
The third thing this round found is that `DeleteFile`'s refusal is **not** what the previous section
inferred: the delete never reaches the driver at all, because `DeleteFile` first asks a *query* class the
driver does not serve, and gives up when it is refused.

### The two images, and the tree moving underneath the run

Two images were built and run, because `HEAD` moved while this was being measured (the Lead commits; this
run does not).  Both were built from a clean `crates/` (`git status --porcelain -- crates/` empty at build
time) with the documented command, and both printed what the check is for:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 994039 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

| image | commit | bytes | sha256 |
| --- | --- | --- | --- |
| the two fixes | `df36d68` | 994,039 | `57aeed7d47138a6d88f4d992b88e2f0578879874eef6865633b9bc629b417135` |
| later `HEAD` | `aef3fe8` | 995,646 | `c0ce2f26943ccd790acd6e12dbe8f7bb119eadb94255a780fc97f72fcb78baed` |

`df36d68` is `ffe1241` plus two `STATUS`/docs commits, so it carries both fixes and nothing else that
matters.  `aef3fe8` is seven commits further and adds `a914c1f` (serve the disposition class `DeleteFile`
supposedly sends) and `1ed1771` (stop claiming a NAT bitmap the checkpoint never updates), both of which
the Lead had marked "not yet guest-confirmed".  This run confirms one of them and refutes the other's
premise (below).

The image that ran is the image that was built: each was copied over `C:\ReactOS\system32\drivers\f2fs.sys`
from the data CD and the guest's own `dir` reports the byte count -- `994,039 f2fs.sys` in the first
session, `995,646 f2fs.sys` in the later one -- and the read fix demonstrably changes behaviour, which a
stale module could not do.

Two volumes were used, each a fresh 255 MB F2FS formatted at LBA 2048 of a 256 MB MBR disk (type 0x83),
seeded the same way (`mkfs.f2fs -f -l VMVOL`, `hello.txt` 17 bytes, `big.txt` = `0123456789ABCDEF` x 400 =
6400 bytes, `sload.f2fs -f seed -t /`).  Guest: ReactOS 0.4.16-i386 under QEMU/KVM, installed on
`-hda`, the F2FS disk on `-hdb`, the data CD as `E:`; the driver started with `sc start f2fs` ->
`STATE : 4 RUNNING`.  No `dir D:\` and no `GetFileAttributes` were used anywhere in this round.

### The reads: the file comes back, and the host agrees byte for byte

`df36d68`, first session, the same probe as last round -- `vmprobe4`, taken from `/var/tmp/vm-work2/`
unchanged (`sha256 42bacca9b937636c1f5f716c2808dcc0a60251e8ff96d86e226a880f1d9e77f3`) so that the two rounds
differ in the driver and nothing else:

```
=== f2fs vmprobe4 (write) ===
payload: len=6400 sum=627105
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=1256
  head: 46 32 46 53 2d 4f 4e 2d 4e 54 20 68 65 6c 6c 6f 0a
  tail: 54 20 68 65 6c 6c 6f 0a
[R2] big.txt (data blocks): n=6400 sum=372000
  head: 30 31 32 33 34 35 36 37 38 39 41 42 43 44 45 46 30 31 32 33 34 35 36 37
        38 39 41 42 43 44 45 46
  tail: 38 39 41 42 43 44 45 46
```

and the host, reading the same two files out of the untouched pristine volume with its own reader:

```
$ f2fsnt cat fs3.img /hello.txt | sha256sum
335f880fdc6043279c652eab9fa360954c68e58686a0e19ab6eb90179b3153cc      (17 bytes, sum 1256)
$ f2fsnt cat fs3.img /big.txt   | sha256sum
8ae82475582bbaccbd0690029ace58b910210550cd67e828a66ca1350085d86c      (6400 bytes, sum 372000)
```

The 17-byte inline file sums to **1256** where the previous round measured 275; the 6400-byte file sums to
**372000** where it measured 15469 in one boot and 16529 in the next.  372000 is the sum of the bytes the
host wrote into the image with `sload`, so the guest is now handing back the file rather than uninitialised
pool.  The driver's own trace names the branch that made the difference:

```
f2fs.sys: read: handler entered
f2fs.sys: read length=65536 offset=0
f2fs.sys: read: buffered          <- buffer_of chose SystemBuffer, on IRP_BUFFERED_IO
f2fs.sys: read: ino=5
f2fs.sys: read: done
```

The head and tail nibbles are also the ones to check for a *rotation* or a *shift*: `46 32 46 53` is
`F2FS`, and the tail of the 6400-byte file is `38 39 41 42 43 44 45 46` = `89ABCDEF`, i.e. both ends of the
file are at the ends of the buffer, not somewhere else in it.

### The writes, and the volume they leave

Same session, after the reads: `CreateFile(CREATE_ALWAYS)` -> handle, `WriteFile` 6400 bytes,
`FlushFileBuffers`, an in-place 24-byte overwrite of `big.txt`, a flush, `CreateDirectory`, and a
create-then-`DeleteFile`:

```
[A] CreateFile CREATE_ALWAYS: handle=0000007c
[A2] WriteFile: ok 6400 bytes
[A3] FlushFileBuffers: ok
[B] CreateFile GENERIC_WRITE big.txt: handle=00000080
[B2] WriteFile: ok 24 bytes
[B3] FlushFileBuffers: ok
[C] CreateDirectory: ok
[D2] DeleteFile: FAILED err=87 ntstatus=0xc0000003
[R3] read back vmprobe.txt: n=6400 sum=627105
[R4] read back big.txt: n=6400 sum=372118
```

`system_powerdown` ran the shutdown handler -- `f2fs.sys: clean shutdown; volume marked clean`, then
`Entering sleep state S5` -- and the partition was extracted with the documented `dd bs=512 skip=2048
count=522240`.  **`f2fsnt check` reports no problems**, which is this fix's specific claim:

```
$ f2fsnt check vol3-after-session1.img
checked 6 inodes, 21019 bytes, 12 live blocks in 119 segments
no problems found
```

against the previous round's same session, which reported three:

```
problem: /: "vmprobe-dir" points at inode 7, which does not exist
problem: root: link count is 3, the tree implies 2
problem: the tree reaches 5 inodes, the checkpoint claims 4
```

The directory that could not be found now resolves, and so does the temp file that had no dentry:

```
$ f2fsnt ls vol3-after-session1.img /
-rw-rw-r--         6400 ino=4      links=1   /big.txt
-rw-rw-r--           17 ino=5      links=1   /hello.txt
-rw-r--r--         6400 ino=6      links=1   /vmprobe.txt
drwxr-xr-x         4096 ino=7      links=2   /vmprobe-dir
-rw-r--r--           10 ino=8      links=1   /vmprobe-tmp.txt
```

and the bytes are the bytes the host can regenerate from the probe's own formula:

```
$ f2fsnt cat vol3-after-session1.img /vmprobe.txt > cat-vmprobe.txt
$ python3 payload.py cat-vmprobe.txt
len 6400 sum 627105 sha256 475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc
file cat-vmprobe.txt len 6400 sum 627105 sha256 475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc
MATCH
```

The overwrite is present with its untouched tail, checked against the file the host rebuilds itself:

```
00000000: 4f56 4552 5752 4954 452d 4f4b 2d32 3032  OVERWRITE-OK-202
00000010: 362d 3130 2d32 380a 3839 4142 4344 4546  6-10-28.89ABCDEF
   host: len 6400 sum 372118 sha256 2c0edd57...   guest: n=6400 sum=372118   MATCH
```

`hello.txt` is still `sha256 335f880f...`, the bytes `sload` put there, so the session did not disturb a file
it was not asked to touch.

**The checker is not blind**, which is the control that makes "no problems found" mean something: the same
binary, on last round's damaged volume, still says:

```
$ f2fsnt check /var/tmp/vm-work2/vol3-after-session.img
problem: /: "vmprobe-dir" points at inode 7, which does not exist
problem: root: link count is 3, the tree implies 2
problem: the tree reaches 5 inodes, the checkpoint claims 4
3 problem(s) found
```

### The remount

The same disk booted again with the same driver still installed, read-only probe:

```
=== f2fs vmprobe4 (read) ===
payload: len=6400 sum=627105
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=1256
[R2] big.txt (data blocks): n=6400 sum=372118
[R3] vmprobe.txt: n=6400 sum=627105
[R4] big.txt after the overwrite: n=6400 sum=372118
[R5] open vmprobe-dir: present
```

Every sum is the host's sum, checked independently after that boot's clean shutdown: `vmprobe.txt` is still
`sha256 475121a5...`, `big.txt` still `2c0edd57...`, and `f2fsnt check` still says `no problems found`
(6 inodes, 21019 bytes, 12 live blocks).  `[R5]` is the sharpest single line in the round: the previous
image answered `absent` for the very directory whose `CreateDirectory` had reported success.

**Where the two readings are trusted:** the guest is trusted for "the driver served this content to a
caller", because that is the path under test and the probe prints what it received; the host is trusted for
"this is what is on the medium", because it reads the raw image through `f2fs-core` with nothing in
between.  They agree in this round on every file, which they never did before.

### The second write session -- the previous round's worst case

The same volume, a third boot, another full write probe (create-with-content of the same file, the
in-place overwrite again, a directory create that must now collide, create-then-delete):

```
[R1] hello.txt (inline): n=17 sum=1256
[R2] big.txt (data blocks): n=6400 sum=372118
[A] CreateFile CREATE_ALWAYS: handle=0000007c
[A2] WriteFile: ok 6400 bytes
[A3] FlushFileBuffers: ok
[B] CreateFile GENERIC_WRITE big.txt: handle=00000080
[B2] WriteFile: ok 24 bytes
[B3] FlushFileBuffers: ok
[C] CreateDirectory: FAILED err=183 ntstatus=0xc0000035
[D2] DeleteFile: FAILED err=87 ntstatus=0xc0000003
[R3] read back vmprobe.txt: n=6400 sum=627105
[R4] read back big.txt: n=6400 sum=372118
```

`err=183` is `ERROR_ALREADY_EXISTS` (`0xC0000035`, `STATUS_OBJECT_NAME_COLLISION`) and is the *correct*
answer for a directory that is already there -- a refusal of the second create, not of the session.  Every
create resolved (`create resolving` followed by `create resolved` ten times, zero
*"Broken driver did not complete!"*), and the create of the already-existing temp file completed
`action=3` (`FILE_OVERWRITTEN`) rather than `action=2`.

After the clean shutdown, on the extracted partition:

```
$ f2fsnt check vol3-after-session2.img
checked 6 inodes, 21019 bytes, 12 live blocks in 119 segments
no problems found
$ f2fsnt cat ... /vmprobe.txt | sha256sum     -> 475121a5...   (the payload)
$ f2fsnt cat ... /big.txt     | sha256sum     -> 2c0edd57...   (the overwrite)
$ f2fsnt cat ... /hello.txt   | sha256sum     -> 335f880f...   (untouched)
```

and a fourth boot served all of it to the guest again (`[R3] sum=627105`, `[R5] present`).  **This is the
case that destroyed the root inode last round** (`f2fsnt check`: `/: inode 3 unreadable ... 
ERROR_INCONSISTENT_FOOTER`, six `fsck` `NID[x] is unreachable` lines, and a boot that could not open
`D:\hello.txt`).  It does not happen now.

A third session on the same volume -- the delete-class probes below, which create four files and delete one
-- left it at `checked 9 inodes, 21019 bytes, 15 live blocks` and `no problems found`, with the deleted
name gone and the three it could not delete still listed.

### `nat_bits`: unchanged at `df36d68`, and gone at `aef3fe8`

`fsck.f2fs -f` on a **copy** of the partition, in the order the two images were run.  There are two
controls, and they disagree with each other, which is the point:

| volume | `nat_bits` line | checkpoint state | `[FSCK] other corrupted bugs` |
| --- | --- | --- | --- |
| `mkfs.f2fs` alone, never mounted (`mkfs-only.img`) | `Corrupted valid nat_bits in checkpoint` | `185 : trimmed nat_bits compacted_summary unmount` | **`[Ok..]`, exit 0** |
| `mkfs.f2fs` + `sload.f2fs`, no driver write (`fs3.img`) | `Checked valid nat_bits in checkpoint` | `181 : trimmed nat_bits unmount` | `[Ok..]`, exit 0 |
| `df36d68`, after session 1 | `Corrupted valid nat_bits in checkpoint` | `185 : ...` | `[Fail]` |
| `df36d68`, after the remount | `Corrupted valid nat_bits in checkpoint` | `185 : ...` | `[Fail]` |
| `df36d68`, after session 2 | `Corrupted valid nat_bits in checkpoint` | `185 : ...` | `[Fail]` |
| `aef3fe8`, after its session | *no `nat_bits` line at all* | `105 : trimmed compacted_summary unmount` | `[Fail]` (the extent assert below) |

The first row is a correction to how this complaint should be attributed, and it was measured because the
last paragraph of this file warns that `mkfs` alone is not a valid control.  It is not: a bare `mkfs`
volume, which no driver has ever touched, prints the same `Corrupted valid nat_bits` and lands on the same
checkpoint state (`185`) as a volume the driver wrote -- and `fsck` still exits **0** with every `[FSCK]`
line `[Ok..]`, i.e. the flag describes a bitmap nobody refreshed and fsck repairs it without calling it a
fault.  The `sload` in the second row is what makes it `Checked` (`181`), because `sload` writes a
checkpoint of its own.

So the honest attribution is narrower than "the driver corrupts `nat_bits`": the flag is inherited from the
`mkfs` lineage, our writer never refreshes the bitmap behind it, and a driver checkpoint therefore carries
`185` exactly as `mkfs`'s own did.  Either way it belongs to **neither of the two fixes under test** -- it
is identical before and after the first write, on a volume whose data is intact, and it does not appear in
`f2fsnt check`.  At `aef3fe8` the checkpoint sets no `nat_bits` flag at all (`state 105`, `1ed1771`), so
`fsck` has nothing to check and says nothing -- the guest side of a commit that was host-only until now.

### The one `fsck` assert that is left is the core's in-place overwrite, not NT

Every `fsck` run on a volume this driver has written still prints exactly one assertion:

```
[ASSERT] (fsck_chk_inode_blk:1042)  --> ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
```

ino 4 is `big.txt`, the file the probe overwrites in place.  Before that write its data blocks are
`[6656, 6657]`; after it, `f2fsnt stat` reads `[7170, 6657]` -- the first block was relocated -- while the
inode's inline extent cache still names `6656`.  That is what "wrong ext" is complaining about, and it is
in `f2fs-core`'s `write_at`, not in the NT layer, because the same sequence through `f2fs-core` alone
produces the same three things:

```
$ hostrepro h-full.img full
mount: open_repairing ok, changed=false
create /vmprobe.txt: ok, committed
write /vmprobe.txt 6400: ok, committed
write /big.txt 24 @0: ok, committed
mkdir /vmprobe-dir: ok, committed
create /vmprobe-tmp.txt: ok, committed
$ f2fsnt check h-full.img
checked 6 inodes, 21009 bytes, 12 live blocks in 119 segments
no problems found
$ fsck.f2fs -f
Info: Corrupted valid nat_bits in checkpoint
[ASSERT] (fsck_chk_inode_blk:1042)  --> ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]
[FSCK] other corrupted bugs                           [Fail]
```

21009 against the guest's 21019 is the 10 bytes the guest's `[D]` writes into `vmprobe-tmp.txt`, which the
host model does not; nothing else differs.  So the guest's `fsck` transcript is now **exactly** what the
host produces with no driver in the loop, which is the strongest statement this comparison can make: the
driver adds no inconsistency of its own, and the two complaints that remain (`nat_bits` at `df36d68`, the
stale extent cache at both) are older and elsewhere.

### `DeleteFile`: the refusal is a query, not a disposition -- and `a914c1f` cannot be the fix

The previous section said ReactOS's `DeleteFile` "sends a class this driver does not serve" and closed
with "which class it sends is not measured".  It is measured now, and the inference was wrong in an
interesting way: **no `IRP_MJ_SET_INFORMATION` arrives at all** when `DeleteFile` fails.  Both images were
run with a probe that calls the syscall directly, and the driver logs every major it receives:

```
=== f2fs vmprobe5 (delete classes) ===              [df36d68]
T1 FileDispositionInformation (13): class=13 len=1 -> ntstatus=00000000 file=GONE
T2 FileDispositionInformationEx (64): class=64 len=4 -> ntstatus=0xc0000003 file=still there
T3 Ex with ON_CLOSE (64, 0x9): class=64 len=4 -> ntstatus=0xc0000003 file=still there
T4 DeleteFileA: FAILED err=87 ntstatus=0xc0000003 file=still there
```

and on `aef3fe8`, which *does* serve class 64, byte-identical output -- `T2` and `T4` still
`0xc0000003`.  The driver's log for that run contains **one** `entry major=6` (`IRP_MJ_SET_INFORMATION`),
and it is T1's; T2, T3 and T4 produce none.  Class 13, sent through the same syscall, deletes the file for
real -- `f2fsnt ls` on the extracted partition has no `/del13.txt` and `f2fsnt check` is clean -- so the
driver's delete path works and the refusal happens above it.

The control is ReactOS's own volume, same three operations on `C:` (fastfat, not this driver) and `D:`:

```
-- C: (fastfat, not this driver) --
C class=13: ntstatus=00000000 file=GONE
C class=64: ntstatus=0xc0000003 file=GONE
C DeleteFileA: ok, GONE
-- D: (f2fs.sys) --
D class=13: ntstatus=00000000 file=GONE
D class=64: ntstatus=0xc0000003 file=still there
D DeleteFileA: FAILED err=87 ntstatus=0xc0000003 file=still there
```

Class 64 is refused by the guest's syscall layer on **both** volumes -- serving it in the driver changes
nothing, which is why `a914c1f` produced identical output -- while `DeleteFileA` works on `C:` and fails on
`D:`.  So the refusal is specific to our volume but not specific to the disposition call at all.  One line
in that transcript is left unexplained on purpose rather than tidied away: `C class=64` reports
`0xc0000003` and a file that is already `GONE`.  That call never touches this driver, so it says something
about ReactOS's own `NtSetInformationFile`, and nothing in this round establishes what.

What it is, measured rather than guessed: the guest's own `kernel32.dll`, pulled out of the installed
ReactOS image with a 40-line FAT32 reader (`sha256 5156d78f...`, PE32 i386), and disassembled.
`DeleteFileA` at `rva 0x2b293` is a wrapper that calls `0x7c60ae20` (`DeleteFileW`), which opens the file
and then, before any disposition:

```
7c60af58: mov DWORD PTR [esp+0x10],0x23      ; FileInformationClass = 0x23 = 35
7c60af60: mov DWORD PTR [esp+0xc],0x8        ; Length = 8
7c60af7c: call DWORD PTR ds:0x7c6717c8       ; NtQueryInformationFile
7c60af89: js 0x7c60b086
7c60b086: cmp eax,0xc0000002                 ; STATUS_NOT_IMPLEMENTED
7c60b08b: je 0x7c60b1b7                      ; -> tolerate, carry on to the delete
7c60b091: cmp eax,0xc000000d                 ; STATUS_INVALID_PARAMETER
7c60b096: je 0x7c60b1b7                      ; -> tolerate, carry on
7c60af8f: test BYTE PTR [ebp-0x4f],0x4       ; FILE_ATTRIBUTE_REPARSE_POINT (0x400), high byte
7c60af99: cmp DWORD PTR [ebp-0x4c],0xa0000003 ; ReparseTag vs IO_REPARSE_TAG_MOUNT_POINT
                                             ; anything else is returned to the caller
```

`0x23` is 35, `FileAttributeTagInformation` (the mingw enum in `winternl.h`/`ddk/wdm.h`, anchored by its
own `FileShortNameInformation = 40`), an 8-byte `FILE_ATTRIBUTE_TAG_INFORMATION`.  `DeleteFileW` asks for
it to see whether the file is a reparse point before deciding how to delete it.  And what the two volumes
answer, with the access mask `DeleteFileW` actually uses (`DELETE | FILE_READ_ATTRIBUTES`, 0x10080):

```
C: access=0x10080 class=35: ntstatus=0xc000000d info=0    <- tolerated, delete proceeds
D: access=0x10080 class=35: ntstatus=0xc0000003 info=0    <- returned as DeleteFile's error
```

`f2fs-nt/src/classes.rs:84` `query_for` serves eleven `FILE_INFORMATION_CLASS` values and answers
everything else with `unserved_class()` -- `STATUS_INVALID_INFO_CLASS`, which is exactly the status above
and exactly the one `DeleteFileW` refuses to tolerate.  So the chain is: `DeleteFile` -> open ->
`NtQueryInformationFile(35)` -> our query dispatch has no arm for 35 -> `STATUS_INVALID_INFO_CLASS` ->
`DeleteFile` returns err 87 before it ever sets a disposition.  Serving class 64 was answering a question
the guest never asked.

### What is still broken, measured this round

* **`DeleteFile` still fails on both images** (`err=87`), for the reason above.  A fix means serving
  `FileAttributeTagInformation` (35) in the query dispatch -- 8 bytes, `FileAttributes` then `ReparseTag`,
  both of which this driver already knows how to compute from the inode's mode and its reparse mapping --
  and then a guest run to see the disposition call finally arrive.  That is a code change and was **not**
  made here.
* **The console still never comes back to the prompt after a write probe.**  `=== done ===` is the last
  thing printed, an `Enter` changes nothing, and the shutdown names it: `VMPROBE4.EXE is still RUNNING
  (00000310)` in the first session and `(00000300)` in the second, and again on `aef3fe8`.  A read-only
  run of the same probe *does* return to the prompt.  It needs a write, it is reproducible, it is not
  either of the two fixes (they changed nothing about it), and **no mechanism is established**.
* **The extent cache is stale after an in-place overwrite** (above): `fsck` fails one assertion for
  `big.txt`, `f2fs-core`'s own write does it with no driver in the loop, and `f2fsnt check` does not look
  for it.

### What this round proves

* `4475d87` works on the guest: a 6400-byte file read through the driver sums to **372000** and a 17-byte
  inline file to **1256**, which are the host's sums for the same files, where the previous image gave
  15469/16529 and 275 -- and the driver's trace shows the `IRP_BUFFERED_IO` branch being taken;
* `ffe1241` works on the guest: after a write session and a clean shutdown, `f2fsnt check` on the
  extracted partition reports **no problems** (6 inodes, 21019 bytes, 12 live blocks) where the same
  session previously reported three, and the directory and temp file the create path made are both
  reachable;
* the volume **survives a remount and a second write session**: the files read back byte-exact in the
  guest and on the host, the second session's creates all resolve, and the root inode -- destroyed by
  this exact sequence last round -- is intact;
* `nat_bits` was unchanged at `df36d68` (byte-identical complaint before and after the first write, and a
  bare `mkfs` volume shows the same one, so it is nobody's regression), and is gone from the checkpoint at
  `aef3fe8` -- `state 105`, no flag, no line -- so `1ed1771` holds in the guest;
* the remaining `fsck` assertion is `f2fs-core`'s, reproduced with no driver and no VM;
* `DeleteFile`'s refusal is a **query** class (35, `FileAttributeTagInformation`) refused above the
  delete, not a disposition class the driver does not serve -- measured from the guest's own
  `kernel32.dll` and from the driver's IRP log, which shows no `IRP_MJ_SET_INFORMATION` at all for it.

### What it does not prove

* **That the directory listing works.**  `dir D:\` still cannot be run (it trips ReactOS's own
  `NextEntryOffset` assertion and kills the console), so the names, the zero timestamp and the 312-byte
  buffer are exactly as untested as they were -- and the one handler that shared `buffer_of` with the read
  path is still unmeasured on the guest.
* **That either fix touched the console stall** -- it did not; the stall is still there.
* **Anything about `WriteMode::WriteBack`**: only write-through was exercised, as before.
* **That `DeleteFile` would work if class 35 were served.**  It is the next thing to measure, not a result:
  `DeleteFileW` may ask for more than one class before it sets a disposition.
* **Anything about the security handlers**, unchanged from the previous section.

### Where the next person should start

Serve `FileAttributeTagInformation` in `query_for` (`crates/f2fs-nt/src/classes.rs:84`, with a
`Query::AttributeTag` arm and an 8-byte encoder beside the others in `serve.rs`), then run `vmprobe4` and
`DeleteFile` on a fresh volume and watch for the `entry major=6` that has never appeared for a guest
delete.  The evidence for the class is in this round's scratch tree: `vmprobe8.c`, the disassembly of
`guest-kernel32.dll` at `rva 0x2ae20`, and `probe8`'s two status lines.

### Artifacts

All under `/var/tmp/vm-work3/`, which is this round's own directory; `/var/tmp/vm-work/` and
`/var/tmp/vm-work2/` were read but not written.  `disk*.img` are the 256 MB MBR disks (`reactos3.qcow2`
is a qcow2 overlay on last round's installed system, so `reactos.img` itself was never written), each
`vol*.img` is the partition extracted with `dd bs=512 skip=2048 count=522240`.

* the two images: `F2FS.SYS`
  (`57aeed7d47138a6d88f4d992b88e2f0578879874eef6865633b9bc629b417135`, `df36d68`) and `F2FS-HEAD.SYS`
  (`c0ce2f26943ccd790acd6e12dbe8f7bb119eadb94255a780fc97f72fcb78baed`, `aef3fe8`), with
  `build-driver.log` / `build-driver-head2.log` and `build-commit.txt` / `build-commit-aef3fe8.txt`;
* the volumes, with their hashes: `fs3.img`
  (`78eab4b56229f3e5de493681be52cbb7caad9b079621f5371057945b452ec5f6`, the pristine F2FS used for the
  first image), `disk3.img` (`b07fa4d4a999457e20e58ca1f772d946582f0dd5e16ae3792228f2bf3e5cd843`,
  final state after five boots), `vol3-after-session1.img`
  (`6dbaf8b061f9738a1c442c686167dcd0f74f3d8e9e8f21c435f887e8aae333f8`),
  `vol3-after-remount1.img` (`052dd91713a1952b7c21a9b7e5f875bb5472a640a0635841a3979333c18ef2c9`),
  `vol3-after-session2.img` (`4ff4fb76a22d18870b42da4ff4b2c3d9f638665514a7bb68cd39b91ab1530ef9`),
  `vol3-after-remount2.img` (`4ca47251b35e098fde5536fb1ea55ea2cb945de86a3f414e06b41da5545d2ea9`),
  `vol3-after-delete.img` (`2decc61171683c81c435d321bb5e7bd19967ec598156df4c3cdbd62623debac0`),
  `mkfs-only.img` (the bare-`mkfs` `nat_bits` control, with `fsck-mkfs-only.txt`), and the
  second image's `fs4.img` (`e71f3147981da429b2491f8839d330ec9cef498d319173b15b3e72978dbdbc8e`),
  `disk4.img` (`513f2780b27f577ebd9b4c05a8e1ca0c9f300256658df9c70e8dbf72689d211f`),
  `vol4-after-session1.img` (`871c279596af61e887801455117fab9a72a432f8e9c6d3b931d009e1f437edb7`);
* what the host read out: `cat-vmprobe.txt`
  (`475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc`),
  `cat-big-after-overwrite.txt` (`2c0edd5785e58f04e5d2d0a4db76f03b9d92e7263ee11e85aaad26e1d55f0d36`),
  `cat-hello.txt`, `host-hello.txt`, `host-big.txt`;
* every verdict: `host-check-pristine.txt`, `host-check-session1.txt`, `host-check-after-remount1.txt`,
  `host-check-session2.txt`, `host-check-after-remount2.txt`, `host-check-head-session1.txt`,
  `host-ls-session1.txt`, and the `fsck-*.txt` transcripts (pristine, session 1, remount, session 2,
  `h-full` for the host reproduction, `head-session1`);
* the guest's traces, one per boot: `serial-boot1.log` (write session on `df36d68`), `serial-boot2.log`
  (remount), `serial-boot3.log` (second write session), `serial-boot4.log` (remount after two sessions),
  `serial-boot5.log` (delete-class probe on `df36d68`), `serial-boot6.log` (the `aef3fe8` session);
* the screenshots quoted: `boot1-t45.png`, `dir-driver.png`, `sc-start.png`, `probe1-write.png`,
  `probe1-after.png`, `probe1-enter.png`, `boot2-read.png`, `boot2-scstart.png`, `boot3-write2.png`,
  `boot4-read.png`, `boot5-probe5.png`, `boot6-probe5.png`, `boot6-probe6.png`, `boot6-probe7.png`,
  `boot6-probe8.png`, `boot6-write2.png`;
* the probes, all scratch and not repo code: `vmprobe4.c` (last round's, reused unchanged),
  `vmprobe4.exe` (`42bacca9b937636c1f5f716c2808dcc0a60251e8ff96d86e226a880f1d9e77f3`), `vmprobe5.c` /
  `vmprobe5.exe` (`481ff67ace8380f1976c28fa2599006696875e418f0e8d13724ccaa49b797452`, delete classes),
  `vmprobe6.c` / `vmprobe6.exe` (`4ea5a5aaac97f189612018b0f0a2cab16663935e63a5e468afbbcae8d6e79372`,
  `C:` against `D:`), `vmprobe7.c`, `vmprobe8.c` / `vmprobe8.exe`
  (`024597fe79302b8b01b138b82c0fce7d12983a8e0b3cf00957e99390bbdc432b`, class 35 with `DeleteFile`'s
  access mask); `payload.py`, `drive.py`;
* the evidence for the delete diagnosis: `guest-kernel32.dll`
  (`5156d78fd00ccec43395480229184bc19aaea320371fb09c6c69de6579acd95f`, extracted from the installed
  ReactOS image), `fat32.py` (the reader that extracted it), and the data CDs `drv3.iso`, `drv5.iso`,
  `drv6.iso`, `drv7.iso`, `drv8.iso`, `drv9.iso`, `drv10.iso`.

## 2026-10-28, the third round: the delete lands, the names were never the problem, and the assert is ours

Three changes had landed since the last guest round and none had been confirmed on ReactOS: `7fd323a`
served `FileAttributeTagInformation`, the *query* `DeleteFileW` makes before it deletes anything;
`4475d87` made a read fill the buffer the caller actually receives, which the directory listing shared;
and `03ef3ad` made `rewrite_inode` drop the cached extent that went stale on an in-place overwrite.
This round asked one question per change, on the guest, with the host's own reader as the arbiter of
what reached the medium -- and the three answers came out differently from each other:

* **`DeleteFile` works.**  `DeleteFileW` queries class 35 and is answered in eight bytes, the delete
  produces an `IRP_MJ_SET_INFORMATION` from `DeleteFile` for the first time in this project (the previous
  round saw one only from a raw `NtSetInformationFile`), and the file leaves the medium with the volume
  still clean.  So does a raw `NtSetInformationFile` class 13.
* **The listing's names were right, and the assert is not ReactOS's fault.**  Asked directly, the
  driver returns every name with the right attributes, sizes, name lengths in bytes and per-inode
  timestamps.  But `FindFirstFile` asks for **one** record (`ReturnSingleEntry`) and the driver hands it
  five, so ReactOS's own `ASSERT(DirInfo.FullDirInfo->NextEntryOffset == 0)` fires -- correctly.  The
  flag is read nowhere in this driver, and the fix is ours, not the guest's.  Behind it sits a second
  one: the DOS wildcards ReactOS rewrites every pattern into (`<`, `>`, `"`) match nothing here, so the
  flag is necessary and not sufficient for `dir`.
* **The stale extent cache is gone.**  Before the overwrite `dump.f2fs` reads `i_ext: fofs:0
  blkaddr:1c00 len:2`; after it `fofs:0 blkaddr:0 len:0`, the block really did move (`0x1c00` ->
  `0x1a01`), and `fsck.f2fs -f` prints **no assertion at all** -- not the extent one, not any other.

One thing found on the way is worse than any of the three questions: **a directory query can panic the
driver**, and it did (`irp.rs:479`, killed guest).  That is a fourth defect, measured once, unfiled.

### The image under test

Built from the tree with `HEAD` at `6bc8d01` (`git status --porcelain -- crates/` was empty; `dd23588`,
which touches `docs/roadmap.md` only, was `HEAD` by the time the image was recorded, so every crate in
the image is the tree at `6bc8d01`):

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 996251 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 1cea388d80db99461bee3da703351416f1e549b9ec6e1bfa255e7b8f7b9bc1c6`.  It was copied over
`C:\ReactOS\system32\drivers\f2fs.sys` from a data CD in every boot, and the guest's own `dir` reported
**996,251 bytes** each time (`boot1-dir.png`; repeated in `boot2`, `boot3`, `boot4`), so the image that
ran is the image that was built.  `sc start f2fs` -> `STATE : 4 RUNNING` in every session.

Two fresh 255 MB F2FS volumes, byte-identical at the start (`fs5.img` == `fs6.img`,
`sha256 479628dd...`), formatted with `mkfs.f2fs -f -l VMVOL` and seeded with `sload.f2fs -f seed -t /`:
`hello.txt` 17 bytes, `big.txt` 6400 bytes, `sub/one.txt` 8, `sub/two.txt` 20 -- so **`/big.txt` is
inode 4**, the inode the previous round's `fsck` assertion named.  `f2fsnt check` on the seed:
`checked 6 inodes, 14637 bytes, 10 live blocks`, no problems.  Guest: ReactOS 0.4.16-i386 under
QEMU/KVM, installed system on a qcow2 overlay of the shared `reactos.img` (never written), F2FS disk on
`-hdb`, probes on a data CD (`E:`).  No `dir D:\` and no `GetFileAttributes` anywhere in the round.

### (1) `DeleteFile` works, and the delete IRP arrives for the first time

One probe, three measurements: the class-35 query with the access mask `DeleteFileW` uses
(`DELETE | FILE_READ_ATTRIBUTES`, `0x10080`), `DeleteFileA` itself, and a raw
`NtSetInformationFile` class 13 so a failure could be attributed to the right layer.  Guest's words:

```
=== f2fs vmprobe9 (delete) ===
Q query35 class=35 len=8 access=0x10080 -> ntstatus=00000000 info=8 attrs=00000020 tag=00000000
T1 DeleteFileA: ok file=GONE
T2 set class=13 len=1 -> ntstatus=00000000 file=GONE
=== done ===
```

`attrs=00000020` is `FILE_ATTRIBUTE_ARCHIVE`, `tag=0` is "not a reparse point", and `info=8` is the
eight bytes the class is defined to be.  The premise of `7fd323a` is therefore measured, not inferred:
this is what `DeleteFileW` asks, and it is now answered instead of refused.

The trace shows the delete arriving.  `major=6` is `IRP_MJ_SET_INFORMATION`, and the previous round saw
one only from a raw `NtSetInformationFile`; `DeleteFile` had never produced one:

```
f2fs.sys: create resolved text='/delapi.txt' disposition=1
f2fs.sys: create decided
f2fs.sys: ctx store file=0xb18d24b8 context=0xb1973790
f2fs.sys: create completing ino=10 action=1
f2fs.sys: entry major=5 irql=0              # the class-35 query
f2fs.sys: entry major=6 irql=0              # the disposition, from DeleteFileA
f2fs.sys: entry major=18 irql=0
...
f2fs.sys: create resolved text='/del13.txt' disposition=1
f2fs.sys: create completing ino=10 action=1
f2fs.sys: entry major=6 irql=0              # the raw class-13 call
```

`grep -c 'entry major=6'` on the whole session is **2**, and both are the two deletes: one open, one
query, one disposition, one cleanup for the kernel32 path; one disposition for the raw path.  That is
exactly the shape the previous round predicted, and the `major=5` before the `major=6` is the query that
used to end the attempt.

The host, on the partition extracted after a clean shutdown (`system_powerdown` -> `clean shutdown;
volume marked clean` -> `Entering sleep state S5`):

```
$ f2fsnt ls vol5-after-delete.img /
-rw-rw-r--         6400 ino=4      links=1   /big.txt
-rw-rw-r--           17 ino=5      links=1   /hello.txt
drwxr-xr-x         4096 ino=6      links=2   /sub
-rw-r--r--            0 ino=9      links=1   /del-q.txt
$ f2fsnt check vol5-after-delete.img
checked 7 inodes, 14637 bytes, 11 live blocks in 119 segments
no problems found
```

`/delapi.txt` and `/del13.txt` are **gone from the medium** -- not merely "the API returned success".
The one file the probe only *queried* (`/del-q.txt`, ino 9) is still there, so the delete removed its own
file and nothing else, and the volume is clean.  The probe process exited too: `VP9.EXE` is not in the
shutdown's list of processes still running, which the write probe below cannot say for itself.

**What this proves.**  `DeleteFile` works end to end on ReactOS: the query that used to refuse it is
answered, an `IRP_MJ_SET_INFORMATION` reaches the driver from a `DeleteFile` for the first time, and the
name leaves the medium with the volume consistent.  Both layers are attributable separately: kernel32's
`DeleteFileA` and the raw class-13 call each deleted their own file.

**What it does not prove.**  Anything about deleting a *non-empty directory*, about a file with the
read-only attribute, or about a reparse point (the tag is always zero because this filesystem creates
none); nothing about concurrent handles on the file being deleted; and nothing about `SET_SECURITY`,
which is still untested on the target.

### (2) The names come back; the assert is the driver ignoring `ReturnSingleEntry`

The previous round could not test the listing because `dir D:\` kills the console, and it offered the
read-buffer defect as the candidate cause for both symptoms.  This round asked the same question through
`FindFirstFileA` rather than `dir`, and the console died the same way -- but this time with a reason
attached, and the reason is not ReactOS's fault:

```
=== f2fs vmprobe10 (listing) ===
-- FindFirstFileA("D:\*.*")
```

and the serial log, immediately after the driver placed the records:

```
f2fs.sys: dirctl length=16384
f2fs.sys: dirctl: buffered
f2fs.sys: params @8=0xb18d7528 @12=0x00000003 @16=0x00000000 @20=0xb18e0858 ptr=0xb1e624b4
f2fs.sys: pattern: indirect
f2fs.sys: rd: readdir
f2fs.sys: rd: entries=5
f2fs.sys: rd: placed
f2fs.sys: cursor from=0 bytes=528 next=5
f2fs.sys: qdir: finishing

*** Assertion failed: DirInfo.FullDirInfo->NextEntryOffset == 0
***   Source File: ../dll/win32/kernel32/client/file/find.c, line 902

Break repeatedly, break Once, Ignore, terminate Process or terminate Thread (boipt)?
kdb:>
```

That is ReactOS's own `ASSERT`, in its own `kernel32`, and the console never comes back.  The call it
sits behind, from the guest's `kernel32` source (external -- `reactos/reactos` 0.4.16,
`dll/win32/kernel32/client/file/find.c`, fetched for this round, `sha256 3656cfd7...`):

```c
Status = NtQueryDirectoryFile(hDirectory, NULL, NULL, NULL, &IoStatusBlock,
                              DirInfo.DirInfo, sizeof(DirectoryInfo),
                              FileBothDirectoryInformation,
                              TRUE, /* Return a single entry */
                              &FilePattern, TRUE);
...
ASSERT(DirInfo.FullDirInfo->NextEntryOffset == 0);
```

`TRUE` is `ReturnSingleEntry`: the caller asks for **exactly one** record, and the contract is that that
record's `NextEntryOffset` is zero because it is the only one it will see.  The driver logs
`bytes=528 next=5` -- it placed all five records it found.  So the assert is a correct check on a reply
that does not honour the request, and the string `ReturnSingleEntry` appears **nowhere** in this
repository (`grep -rn 'ReturnSingleEntry\|single_entry' --include=*.rs --include=*.md .` -> no matches):
`dispatch.rs`'s `query_directory` reads the length, the class, the pattern and the handle's cursor, and
hands the whole buffer to `perform::read_directory`.

The names themselves are fine, and this is measured by asking the same syscall directly and walking the
records in the probe rather than letting kernel32 walk them.  Guest output, verbatim -- written by the
probe to `C:\vp13.txt`, pulled off the installed system's FAT32 partition with `fat32.py`, so no
transcription sits between the driver and this quote:

```
=== f2fs vmprobe13 (listing, compact) ===
D:\ "*.*" single=TRUE st=0 info=424 recs=4 first_next=96 NOT-SINGLE
D:\ "*" single=TRUE st=0 info=528 recs=5 first_next=96 NOT-SINGLE
D:\sub "*" single=TRUE st=0 info=424 recs=4 first_next=96 NOT-SINGLE
D:\ "*" single=FALSE st=0 info=528
 [0] .            attrs=00000010 size=4096 nlen=2 next=96 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [1] ..           attrs=00000010 size=4096 nlen=4 next=104 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [2] big.txt      attrs=00000020 size=6400 nlen=14 next=112 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [3] hello.txt    attrs=00000020 size=17 nlen=18 next=112 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [4] sub          attrs=00000010 size=4096 nlen=6 next=0 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 5 record(s)
D:\sub "*" single=FALSE st=0 info=424
 [0] .            attrs=00000010 size=4096 nlen=2 next=96 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [1] ..           attrs=00000010 size=4096 nlen=4 next=104 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [2] one.txt      attrs=00000020 size=8 nlen=14 next=112 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 [3] two.txt      attrs=00000020 size=20 nlen=14 next=0 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 4 record(s)
D:\ "h*.txt" single=FALSE st=0 info=112
 [0] hello.txt    attrs=00000020 size=17 nlen=18 next=0 cr=01dd6663:d27a2a80 wr=01dd6663:d27a2a80
 1 record(s)
=== done ===
```

Every name the volume holds is there, with the sizes `sload` gave them (6400, 17, 8, 20), `attrs=0x10`
(`FILE_ATTRIBUTE_DIRECTORY`) on the two directories and `0x20` (`ARCHIVE`) on the files, `nlen` in
**bytes** (14 for `big.txt`, 18 for `hello.txt`, 6 for `sub` -- 2x the character count, which is the
unit trap this file has recorded before), and the record lengths are `96 + 104 + 112 + 112 + 104 = 528`
-- `align8(94 + name_bytes)` for each -- with the last record's `next=0` terminating the chain exactly
where `info=528` says the buffer ends.  The wildcard matches one file out of five, and the timestamps
are non-zero, per-inode, and identical for the four
entries `sload` created (`01dd6663:d27a2a80`) -- the listing's "zero timestamp" defect of earlier rounds
is gone with the same fix.

Both readings of the same call are in one output, which is the point: `single=TRUE` (what kernel32 asks
for) returns `info=528 recs=5 first_next=96` and `NOT-SINGLE`; `single=FALSE` (what this probe asks for)
returns the same 528 bytes and the records above.  The driver ignores the flag, so the difference between
the two calls is nothing at all, where NT's contract says it is one record.

**The pattern kernel32 sends is one the matcher does not implement.**  ReactOS does not forward the
caller's pattern: its `find.c` rewrites `*.*` to `*` and translates the rest into the legacy DOS
wildcards -- `*` before a `.` becomes `<`, `?` becomes `>`, and a `.` before either becomes `"`.  This
driver's own `perform::matches` says of the three: *"are not implemented, and a pattern containing one
matches literally.  That is a deliberate gap rather than an oversight"*.  The two statements together
predict an empty listing for anything kernel32 sends with a `*` in front of a dot; the probe that asked
with those exact strings, in a fifth boot on the same volume, measured it:

```
=== f2fs vmprobe15 (patterns) ===
pat="*" st=0 info=528 recs=5 [.,..,big.txt,hello.txt,sub]
pat="<.txt" st=0x80000006 info=0 recs=0 []
pat="h<.txt" st=0x80000006 info=0 recs=0 []
pat="*.txt" st=0 info=224 recs=2 [big.txt,hello.txt]
pat="h*.txt" st=0 info=112 recs=1 [hello.txt]
pat=">" st=0x80000006 info=0 recs=0 []
pat="\"txt" st=0x80000006 info=0 recs=0 []
=== done ===
```

`0x80000006` is `STATUS_NO_SUCH_FILE`.  So: the patterns as the caller *writes* them work (`*.txt` finds
both, `h*.txt` finds one), and the patterns as ReactOS *sends* them find nothing -- measured, not
inferred.  This is behind the assert and therefore not reachable from `FindFirstFile` today; it becomes
the next thing that stops `dir` once `ReturnSingleEntry` is honoured, and it is a second entry in the same
handler's fix list.  One more measurement in the same table: a literal `*.*` returns four of the five
records, omitting `sub` because the name has no dot after it -- which kernel32 never asks for (it rewrites
`*.*` to `*` first), but a direct `NtQueryDirectoryFile` caller can.

**One thing that is worse than the question asked.**  Eighteen directory queries were issued in the boot
that followed the assert, and the last of them -- from a differently shaped probe (`vmprobe14`, same
syscall, same pattern `*`, a 65536-byte buffer) -- took a different branch inside the driver and killed
the guest:

```
f2fs.sys: dirctl length=65536
f2fs.sys: params @8=0xb18e0f80 @12=0x00000003 @16=0x00000000 @20=0xb18e4c88 ptr=0xb198152c
f2fs.sys: pattern: embedded
f2fs.sys: PANIC -- panicked at crates/f2fs-nt/src/irp.rs:479:18:
unsafe precondition(s) violated: slice::from_raw_parts requires the pointer to be aligned and non-null,
and the total size of the slice not to exceed `isize::MAX`
```

The seventeen earlier queries all logged `pattern: indirect`; the panicking one logged
`pattern: embedded` and then built a slice in `UnicodeString::as_units` from what that branch said
`Buffer` was (`grep -c 'pattern: indirect'` = 17, `grep -c 'pattern: embedded'` = 1).  The
parameter slot logged the **same** address for the panicking call and the five before it
(`ptr=0xb198152c`), so the branch was decided by what that address held, not by the slot -- and this
round did not establish what put those bytes there.  It is recorded because the failure mode is a dead
guest from an ordinary read, and because `dispatch.rs`'s comment claims the plausibility guard means
"neither guess can make the driver walk memory": it did.

**What this proves.**  The listing *content* was fixed by `4475d87`: names, attributes, sizes, name
lengths and timestamps all arrive, and the chain terminates.  The kernel32 assertion is **not** ReactOS
mis-walking a correct buffer -- the request asks for one record (`ReturnSingleEntry`, in ReactOS's own
source) and the reply carries four to seven, so the check at `find.c:902` is a correct check on a reply
that is wrong.  Two more defects live in the same handler and are measured here: the DOS wildcards
ReactOS rewrites every pattern into (`<`, `>`, `"`) match nothing, so `FindFirstFile("*.txt")` will get an
empty listing even after the assert is dealt with; and the pattern branch can be talked into a
`from_raw_parts` on a pointer it has not validated, which panicked the guest once.

**What it does not prove.**  That honouring `ReturnSingleEntry` makes `FindFirstFile` work -- that is the
next measurement, not a result, and the pattern measurement above says it is not even sufficient.
Nothing about `dir` (which needs the assert fixed first), nothing about
`FileFullDirectoryInformation` or `FileIdBothDirectoryInformation` (this driver serves only the *both*
shape and refuses the others by design), nothing about enumerating a directory bigger than one buffer
(the five-record volume never got near the 16384-byte buffer kernel32 passes), and nothing about the
panic's mechanism or which callers can reach it.

### (3) The stale extent cache is gone

The previous round's last `fsck` assertion was `ino: 0x4 has wrong ext: [pgofs:0, blk:6656, len:2]` after
an in-place overwrite of `big.txt` -- inode 4 here too.  This round does that overwrite and nothing else,
then asks both the reference checker and the raw inode.

Guest, `VP11.EXE` on a fresh volume, opening the file `sload` made and overwriting its **first** 24 bytes:

```
=== f2fs vmprobe11 (in-place overwrite) ===
payload: len=24
[A] open D:\big.txt: handle=00000798
[B] WriteFile: ok 24 bytes at offset 0
[C] FlushFileBuffers: ok
[D] read back: n=6400 sum=372118
    head: 4f 56 45 52 57 52 49 54 45 2d 4f 4b 2d 32 30 32 36 2d 31 30 2d 32 38 0a
    tail: 38 39 41 42 43 44 45 46
[E] creation time: 01dd6663:d27a2a80
=== done ===
```

`sum=372118` is the previous round's sum for this same file after the same overwrite, and the head is
`OVERWRITE-OK-2026-10-28\n` exactly.  The trace is the minimal shape: `create resolved text='/big.txt'
disposition=1` -> `entry major=4` (write) -> `major=9` (flush) -> `major=3` (the read-back, 8192 bytes)
-> `major=5` -> `major=18`.

The host, on the partition extracted after the clean shutdown -- the inode's cached extent on both sides
of the write, from `dump.f2fs`:

```
$ dump.f2fs -i 4 fs6.img                  # pristine, as sload.f2fs left it
i_ext: fofs:0 blkaddr:1c00 len:2
i_addr[0x0]                                   [0x    1c00 : 7168]
i_addr[0x1]                                   [0x    1c01 : 7169]

$ dump.f2fs -i 4 vol7-after-overwrite.img # after the driver's in-place write
i_ext: fofs:0 blkaddr:0 len:0
i_addr[0x0]                                   [0x    1a01 : 6657]
i_addr[0x1]                                   [0x    1c01 : 7169]
```

That is the fix doing exactly what it says, and the vacuity guard is in the same output: the cache
**did** exist and **did** name block `0x1c00`, and the block **did** move (`0x1c00` -> `0x1a01`, i.e.
7168 -> 6657) -- so this is not a file that was rewritten in place without reallocating.  `i_ext` now
says `len:0`, which is consistent with any `i_addr` by construction.

`fsck.f2fs -f` on a copy of that partition, with the pristine volume as the control:

```
$ fsck.f2fs -f fsck-pristine.img          # control: mkfs + sload, never mounted
Info: CKPT version = 436eac37
Info: Checked valid nat_bits in checkpoint
Info: checkpoint state = 181 :  trimmed nat_bits unmount
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
... every [FSCK] line [Ok..] ...
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.005531 secs                        # exit 0

$ fsck.f2fs -f fsck-vol7.img              # after the driver's overwrite
Info: CKPT version = 436eac3a
Info: checkpoint state = 105 :  trimmed compacted_summary unmount
[FSCK] Max image size: 20 MB, Free space: 234 MB
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xa]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x6]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x6]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x6]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.014033 secs                        # exit 0
```

**No `[ASSERT]` line of any kind**, and in particular no `has wrong ext`.  The state is `105` with no
`nat_bits` line, which is the expected shape: `1ed1771` clears the flag so there is no bitmap for fsck to
mistrust, and its absence here is the fix, not a defect (the same round's pristine control, never mounted
by this writer, says `181` with `Checked valid nat_bits` -- the flag `sload`'s checkpoint left behind).
The checkpoint version moved `436eac37` -> `436eac3a`, so the volume that was checked is the one the
session produced and not a stale copy.

`f2fsnt check` agrees on the data: `checked 6 inodes, 14637 bytes, 10 live blocks`, no problems, with
`/big.txt` at 6400 bytes, `hello.txt` still `sha256 335f880f...` (the bytes `sload` put there, so the
overwrite touched only the file it was asked to), and the extracted `/big.txt` head and tail are the
payload above.  The host's bytes are `sha256 2c0edd57...`, which is byte-identical to the previous round's
`cat-big-after-overwrite.txt` from the same 24-byte overwrite.

**What this proves.**  `03ef3ad` works on the guest: after an in-place overwrite through the driver the
inode's `i_ext` no longer names the old block, and `fsck.f2fs` -- which asserted on exactly this inode
for exactly this reason last round -- prints nothing at all.  The volume is clean under both checkers and
the overwritten bytes are on the medium.

**What it does not prove.**  Nothing about other write patterns (append, truncate, a second file
overwritten in the same session); nothing about whether a *reader* would have used the stale extent for
anything (this crate's reader walks `i_addr`, so the cache was only ever fsck's business); and
`f2fsnt check` still does not look for a stale extent, so its silence in this round is not evidence --
`dump.f2fs` is what measured it.

### The console came back this time, and the process did not

The previous two sections record that "the console never returns to the prompt after a write probe", and
that the probe process is still running at shutdown.  This round splits those two:

* after the in-place overwrite and its read-back, the prompt **did** return: the window shows
  `=== done ===` and then `C:\Documents and Settings\Administrator>`, with nothing typed between them
  (`boot4-probe11.png`);
* at shutdown, `VP11.EXE is still RUNNING (00000314)` -- so the process that never exits is still there,
  exactly as measured before; it is the *console* that came back this time;
* the delete probe's process did **not** linger (`VP9.EXE` is absent from the same list), so whatever
  keeps a write's process alive is not shared by the delete path.

The previous round's stall was measured with a probe that creates a file with content, overwrites a
second file, makes a directory and deletes a file; this round's is a single 24-byte in-place overwrite
and a flush.  **No mechanism is established** for either observation, and this round does not reproduce
the console stall -- which narrows it to something in that larger sequence, not to "a write" as such.

### What this round proves

* `7fd323a` works: `DeleteFileW`'s class-35 query is answered in eight bytes
  (`ntstatus=00000000 info=8 attrs=0x20 tag=0`), `DeleteFileA` returns success, an `IRP_MJ_SET_INFORMATION`
  reaches the driver for a `DeleteFile` **for the first time** (two of them, one per delete), and the
  file is gone from the extracted partition while the volume stays clean;
* the listing's **content** was fixed by `4475d87`: five records, correct names, attributes, sizes,
  name lengths in bytes, non-zero per-inode timestamps, a terminating chain, and a working wildcard --
  measured at the syscall and captured verbatim from the guest;
* the kernel32 assertion is **ours**: ReactOS asks for one record (`ReturnSingleEntry=TRUE`) and the
  driver returns all of them, so `ASSERT(...->NextEntryOffset == 0)` is a correct check on a wrong reply;
* and the pattern ReactOS sends is one this driver does not implement: `<.txt`, `h<.txt`, `>` and `"txt`
  all return `info=0 recs=0` (`STATUS_NO_SUCH_FILE`) where `*.txt` and `h*.txt` return two records and
  one, so the assert is not the only thing between `dir` and a listing;
* `03ef3ad` works: after an in-place overwrite the inode's `i_ext` is `fofs:0 blkaddr:0 len:0` where it
  named `blkaddr:1c00 len:2`, the block really moved, and `fsck.f2fs` prints no `[ASSERT]` at all
  (state 105, every `[FSCK]` line `[Ok..]`, exit 0) against a pristine control that is `181` and clean;
* a directory query can **panic** the driver (`irp.rs:479`, `from_raw_parts` on an unvalidated pointer)
  when the pattern branch chooses "embedded" -- measured once, guest killed.

### What it does not prove

* That honouring `ReturnSingleEntry` makes `FindFirstFile` (or `dir`) work.  It is the obvious next
  measurement and it is not made here;
* anything about `WriteMode::WriteBack` -- only write-through was exercised, as in every round so far;
* the mechanism of the pattern-branch panic, which callers can reach it, or whether it and the
  `ReturnSingleEntry` defect share a cause (they are in the same handler and nowhere else so far);
* nothing new about `SET_SECURITY`, which remains untested on the target;
* nothing about deleting directories, read-only files, or files with open handles.

### Where the next person should start

Serve the flag, in one place.  `dispatch.rs`'s `query_directory` already has the buffer and the placed
records; the change is to read `Parameters.QueryDirectory.ReturnSingleEntry` (the same parameter block it
already unpacks for `Length` and `FileName`) and, when it is set, place **one** record and zero its
`NextEntryOffset`.  `dirquery::place(&entries[..1], buffer)` already produces exactly that, so the fix is
a decision about *which* record (the first of the cursor's page, which is what NT means) rather than new
record-building code, plus a test that `place` with one entry reports `records == 1` and a zero first
dword.

The measurement that will say it worked is one boot: `FindFirstFileA("D:\*.*")` returns a name instead of
asserting, the trace shows `recs=1`, and `dir D:\` -- still a killer today -- can be run without the
console dying.  Until then, `dir` and `FindFirstFile` remain untested on this volume, and the leftover
assert is the reason.

Then the patterns.  With the flag honoured, `FindFirstFileA("D:\*.txt")` still gets nothing, because the
pattern that reaches the driver is `<.txt`: `perform::matches` documents the legacy wildcards as not
implemented and matching literally, and the probe measured exactly that (`info=0`, `STATUS_NO_SUCH_FILE`).
The fix is three characters of translation (`<` -> `*`, `>` -> `?`, `"` -> `.`) before matching, or a
refusal of the forms the volume's callers actually send, but it has to be decided rather than discovered
by the next `dir`.

Third, and worse: find out why the pattern branch read "embedded" for one caller out of eighteen and
then built a slice from `Buffer` without checking it.  A driver may not dereference a pointer it took
from a caller's `UNICODE_STRING` without a probe or an SEH frame -- the same lesson `STATUS.md` records
for `SET_SECURITY` -- and here it is not a theory but a panic with a stack that names `as_units`.

### Artifacts

All under `/var/tmp/vm-work4/`, which is this round's own directory; the earlier round directories were
read and not written.  The image, the two seed volumes, the two disks, both extracted partitions, the
probes and their sources, the five serial logs, the transcripts of every `f2fsnt`/`fsck`/`dump.f2fs` run
and the screenshots quoted above are indexed with `sha256` values in that directory's `README.md`.

The files the quotes come from: `serial-boot1.log` (the delete session), `serial-boot2.log` (the assert),
`serial-boot3.log` (the record walk and the panic), `serial-boot4.log` (the listing again and the
overwrite), `serial-boot5.log` (the pattern table); `boot5-probe15.png`, `boot4-probe11.png`,
`boot3-probe12a.png`, `boot1-probe9.png`; `host-check-delete.txt`, `host-check-overwrite.txt`, `host-stat-overwrite.txt`,
`host-i_ext.txt`, `fsck-pristine.txt`, `fsck-vol7-after-overwrite.txt`; `vp13-guest.txt` (the guest's own
`C:\vp13.txt`, pulled out of the system partition with `fat32.py`); `find.c` (ReactOS 0.4.16's
`kernel32` file, external, quoted not adopted).

## 2026-10-28, the fourth round: every request is completed once, the probe exits, and the volume stays clean

`2bd0864` is the highest-risk change this project has taken: IRP completion moved out of the handlers and
into `through_big_stack`, so a request is finished once, in one place, for every major, and
`verify_volume`'s private completion was removed so the mount cannot be completed twice.  A double
completion would most likely bugcheck, so the round came in two halves: *does the driver work at all*, and
*does the probe process that never exited now exit*.  The answers are yes and yes.  What the round also
found is that its own subject moved twice underneath it, and that `type D:\hello.txt` still does not
terminate -- neither of which is the completion fix.

### The tree moved, inside the change under test

The image was built at 01:42 from `89c1d5b`; when the run ended `HEAD` was `75eaccc`, and four commits
under `crates/` had landed since.  Two of them rewrite the completion condition **itself**: `7c84db7`
argues that `2bd0864`'s premise was too strong -- ReactOS's `IopPerformSynchronousRequest`
(`ntoskrnl/io/iomgr/iofunc.c:145-160`) completes *deferred* requests by itself, so `NtReadFile` and
`NtQueryDirectoryFile` were never the leak -- and narrows completion to `irp::should_complete` (skip
`STATUS_PENDING`, skip `IRP_DEFER_IO_COMPLETION`); `19bb95d` corrects that flag's provenance.  `16c8425`
(serve `ReturnSingleEntry`, translate ReactOS's wildcard codes, never panic on a pointer) and `75eaccc`
(a continuation's pattern is a resume marker) also postdate the image.

So **everything below is the `89c1d5b` form of the change: complete unless the handler returned
`STATUS_PENDING`**, and it is evidence for that form only.  It says nothing about `should_complete`, and
nothing about the listing fixes in the section above.

### The image, and the guest's own copy of it

`crates/` was clean at build time (`git status --porcelain -- crates/` empty) and the documented command
printed what the check is for:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 997909 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 a4de9bfec30862e522482bfe5d0a271a27ebeb3adcdf2731bf21bb0489bff003`, 997,909 bytes, commit
`89c1d5b`.  The image was checked with the same tool the previous rounds used, and the claim the commit
makes is exact in it -- one call site, and it is the wrapper's:

```
$ objdump -d -M intel F2FS.SYS | grep -c 'call.*IoCompleteRequest'
1
$ objdump -d -M intel F2FS.SYS | grep 'call.*IoCompleteRequest'
1001a09c:  e8 a3 3d 07 00  call 1008de44 <_IoCompleteRequest@8>
   (enclosing label: ..._7f2fs_nt8dispatch17through_big_stack@8)
```

The image went to the guest by copying it off a data CD over
`C:\ReactOS\system32\drivers\f2fs.sys`, and the console's own `dir` reports the same byte count, so the
image that ran is the image that was built:

```
 Directory of C:\ReactOS\system32\drivers

10/27/2026  03:50 PM               997,909 f2fs.sys
    1 File(s)        997,909 bytes
```

Boot letters are as the previous round corrected them: `C:` system, **`D:` the F2FS disk, `E:` the data
CD**, and the probe ran from `E:`.  Neither guest-killing defect was provoked: no `dir D:\` and no
`GetFileAttributes` anywhere in this round.

### The volume, and four boots

One fresh volume: `truncate -s 267386880`, `mkfs.f2fs -f -l VMVOL`, then `hello.txt` (17 bytes, inline,
ino 5) and `big.txt` (`0123456789ABCDEF` x 400 = 6400 bytes, ino 4) through `sload.f2fs -f seed -t /`,
placed at LBA 2048 of a 256 MB MBR disk (type 0x83).  The pristine image's own check and the `fsck`
control are the same as the previous round's, which is what makes the later ones comparable.

| boot | image | what it did | log |
| --- | --- | --- | --- |
| 1 | `89c1d5b` | mount, `vmprobe4` write session (unredirected), prompt, `Enter` | `serial-boot1.log` |
| 2 | `89c1d5b` | second write session (redirected), `vmprobe9` (overlapped I/O), `type D:\hello.txt` | `serial-boot2.log` |
| 3 | `89c1d5b` | `vmprobe10`: `FindFirstFileA` on `D:\` | `serial-boot3.log` |
| 4 | **`aef3fe8`** (`F2FS-HEAD.SYS` from the previous round) | `type D:\hello.txt` as a control | `serial-boot4.log` |

Each boot started the driver with `sc start f2fs` -> `STATE : 4 RUNNING` and ended with
`system_powerdown` on the monitor, after which the driver's shutdown handler ran
(`f2fs.sys: clean shutdown; volume marked clean`) and the partition was extracted with the documented
`dd bs=512 skip=2048 count=522240`.

### (1) The driver still works, and nothing bugchecked

No bugcheck, no assertion and no `kdb:>` prompt in boots 1, 2 and 4; the only assertion and the only
`kdb:>` in the whole round are the one `vmprobe10` provoked on purpose (below), and `KDB: KDBinit
executed` is boot-time noise that every boot prints.  The reads, the writes and the delete all happen, and the probe's transcript -- this is
boot 2, redirected to `C:\p1.txt` and read back in pieces, because nineteen visible rows do not hold it -- is:

```
=== f2fs vmprobe4 (write) ===
payload: len=6400 sum=627105
volume: D: carries hello.txt
[R1] hello.txt (inline): n=17 sum=1256
  head: 46 32 46 53 2d 4f 4e 2d 4e 54 20 68 65 6c 6c 6f 0a
  tail: 54 20 68 65 6c 6c 6f 0a
[R2] big.txt (data blocks): n=6400 sum=372000
  head: 30 31 32 33 34 35 36 37 38 39 41 42 43 44 45 46 30 31 32 33 34 35 36 37
        38 39 41 42 43 44 45 46
  tail: 38 39 41 42 43 44 45 46
[A] CreateFile CREATE_ALWAYS: handle=0000007c
[A2] WriteFile: ok 6400 bytes
[A3] FlushFileBuffers: ok
[B] CreateFile GENERIC_WRITE big.txt: handle=00000080
[B2] WriteFile: ok 24 bytes
[B3] FlushFileBuffers: ok
[C] CreateDirectory: FAILED err=183 ntstatus=0xc0000035
[D2] DeleteFile: ok
[R3] read back vmprobe.txt: n=6400 sum=627105
  head: 4c 30 30 30 30 20 61 62 63 64 65 66 67 68 69 6a 6b 6c 6d 6e 6f 70 71 72 73 74 75 76 77 78 79 7a
  tail: 61 62 63 0a 4c 30 31 36 36
[R4] read back big.txt: n=6400 sum=372118
  head: 4f 56 45 52 57 52 49 54 45 2d 4f 4b 2d 32 30 32 36 2d 31 30 2d 32 38 0a
  tail: 38 39 41 42 43 44 45 46
=== done ===
```

`[C] err=183` is this session being the *second* one on the volume -- `ERROR_ALREADY_EXISTS` for the
directory the first session created, which is the right answer and not a failure of the mount.  Boot 1 on
the fresh volume printed `[C] CreateDirectory: ok` and the same everything else, and its `[D2]` was `ok`
too (`boot1`'s screen: `probe1-write.png`, `bottom-again.png`).  Every sum is the host's sum: `627105`
is the payload `payload.py` regenerates (`sha256 475121a5...`), `372118` is the overwrite with its
untouched tail, `1256` and `372000` are the two files `sload` wrote.

The driver's own trace shows the sequence arriving and finishing, for a create-write-flush-close:

```
f2fs.sys: create resolved text='/vmprobe.txt' disposition=5
f2fs.sys: create decided
f2fs.sys: ctx store file=0xb18dcc00 context=0xb197f140
f2fs.sys: create completing ino=6 action=2
f2fs.sys: entry major=4 irql=0          # IRP_MJ_WRITE
f2fs.sys: entry major=9 irql=0          # IRP_MJ_FLUSH_BUFFERS
f2fs.sys: entry major=18 irql=0         # IRP_MJ_CLEANUP
f2fs.sys: entry major=2 irql=0          # IRP_MJ_CLOSE
```

So: a volume mounts, a directory is created, a file is created and written, an existing file is
overwritten in place, a file is deleted and files are read.  **The change did not cost any of it.**

### (2) The probe process exits -- and the shutdown report says so

This was the round's specific signal.  In boot 1 the probe printed `=== done ===` and the prompt came
back on the next line; an `Enter` then produced a *second* prompt, so the console was not merely quiet:

```
=== done ===
C:\Documents and Settings\Administrator>
C:\Documents and Settings\Administrator>
```

and at shutdown the report lists fourteen processes -- and **none of them is the probe**:

```
(ntoskrnl/po/poshtdwn.c:247)        smss.exe is still RUNNING (00000060)
(ntoskrnl/po/poshtdwn.c:247)       csrss.exe is still RUNNING (00000090)
(ntoskrnl/po/poshtdwn.c:247)    winlogon.exe is still RUNNING (000000A4)
(ntoskrnl/po/poshtdwn.c:247)    services.exe is still RUNNING (000000BC)
(ntoskrnl/po/poshtdwn.c:247)       lsass.exe is still RUNNING (000000C4)
(ntoskrnl/po/poshtdwn.c:247)     svchost.exe is still RUNNING (000000E8)
(ntoskrnl/po/poshtdwn.c:247)    eventlog.exe is still RUNNING (000000FC)
(ntoskrnl/po/poshtdwn.c:247)       rpcss.exe is still RUNNING (00000158)
(ntoskrnl/po/poshtdwn.c:247)     svchost.exe is still RUNNING (0000019C)
(ntoskrnl/po/poshtdwn.c:247)    explorer.exe is still RUNNING (000001AC)
(ntoskrnl/po/poshtdwn.c:247)     svchost.exe is still RUNNING (000001DC)
(ntoskrnl/po/poshtdwn.c:247)     wlansvc.exe is still RUNNING (000001F4)
(ntoskrnl/po/poshtdwn.c:247)     spoolsv.exe is still RUNNING (0000022C)
(ntoskrnl/po/poshtdwn.c:247)    kbswitch.exe is still RUNNING (000002C8)
```

For four rounds the same place in this file recorded `VMPROBE4.EXE is still RUNNING (00000314)` /
`(00000310)` / `(00000300)` on exactly this probe.  The control that the list is *live* rather than
filtered: boot 2 shut down with its console still open, and the report names it --

```
(ntoskrnl/po/poshtdwn.c:247)         cmd.exe is still RUNNING (000002DC)
```

-- while `VMPROBE4.EXE` and `VMPROBE9.EXE` are absent from that report too.  `grep -ci "vmprobe4.exe is
still"` is `0` in all four logs of this round.

**The overlapped-I/O half of the question is not answered by this run, and the reason is measurable.**  A
probe opened `hello.txt` with `FILE_FLAG_OVERLAPPED` and issued a `ReadFile` with an `OVERLAPPED`, then an
overlapped `WriteFile` of a new file:

```
=== f2fs vmprobe9 (async) ===
volume: D:
[A1] overlapped open: handle=00000794
[A2] ReadFile: ret=1 n=17 err=0 (ERROR_IO_PENDING=997)
[A3] completed inline, no wait needed
[A5] bytes: n=17 sum=1256 head=46324653
[B1] overlapped create: handle=000007bc
[B2] WriteFile: ret=1 n=15 err=0
[B5] async write done
=== done ===
```

Both returned `TRUE` without `ERROR_IO_PENDING`, because no handler in this driver returns
`STATUS_PENDING`: the I/O manager treats a dispatch that returns a status as a finished request, deferred
or not, so this API cannot separate "completed by us" from "completed for us".  It is a cheap test that
does not discriminate, and it is recorded as such rather than as a pass.  What it does show is that an
overlapped write's bytes reach the medium: the extracted volume carries `/async.txt`, 15 bytes,
`ASYNC-WRITE-OK\n`.

### (3) The volume is still consistent

After each clean shutdown, on the extracted partition, `f2fsnt check` and `fsck.f2fs -f` on a **copy**:

| state | `f2fsnt check` | `fsck.f2fs -f` |
| --- | --- | --- |
| pristine (`mkfs` + `sload`) | no problems, 3 inodes / 10513 / 6 blocks | exit 0, `Checked valid nat_bits`, state **181**, all `[Ok..]` |
| after boot 1 (one write session, incl. a delete) | **no problems**, 5 inodes / 21009 / 11 blocks | exit 0, state **105**, no `nat_bits` line, all `[Ok..]`, no `[ASSERT]` |
| after boot 2 (second session + overlapped write) | **no problems**, 6 inodes / 21024 / 12 blocks | exit 0, state **105**, all `[Ok..]`, no `[ASSERT]` |
| after boot 4 (previous image, mount + reads) | **no problems**, 6 inodes / 21024 / 12 blocks | not run |

The two that matter, verbatim:

```
$ f2fsnt check vol-after-session1.img
checked 5 inodes, 21009 bytes, 11 live blocks in 119 segments
no problems found

Info: CKPT version = 608ebe84
Info: checkpoint state = 105 :  trimmed compacted_summary unmount
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xb]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x5]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x5]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x5]
[FSCK] free segment_count matched with CP             [Ok..] [0x70]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 1.736586 secs
```

Five inodes and 21009 bytes against the previous round's 21019 is the deleted temp file: `[D2]
DeleteFile: ok` removed it, which is the first time a guest delete has actually removed a name here.

**Two complaints that previous rounds recorded are gone, and neither is this change's doing.**  `fsck`
prints no `ino: 0x4 has wrong ext` assertion after an in-place overwrite, and `[D2] DeleteFile` succeeds
instead of `err=87`.  Both are commitments of commits that are in this image but were not in the previous
round's: `03ef3ad` drops `i_ext` in `rewrite_inode`, and `7fd323a` serves
`FileAttributeTagInformation`.  This run confirms them as a by-product; it does not isolate them, and
neither is evidence about `2bd0864`.

### The one thing that still does not terminate: `type D:\hello.txt`

`type D:\hello.txt` prints the file and **never stops**.  Every read IRP arrives at offset 0:

```
f2fs.sys: read length=512 offset=0
```

679 times before `Ctrl+C` -- which does return the prompt -- in boot 2; the same command on the
**previous image** (`aef3fe8`, no completion fix) loops identically, 544 reads, all `offset=0`, and
`Ctrl+C` stops it there too.  So the loop is **not** a regression from completing the IRPs: it is the
read handler not advancing the caller's file position (or not returning
`STATUS_END_OF_FILE` once past it), and it is invisible to the probe because the probe reads each file
once, at offset 0, with a 64 KiB buffer.

The control is the interesting half: the fix under test could plausibly have caused this, because
completion is what applies `IoStatus.Information` to a file object, and the old image loops exactly the
same way.  Recorded, therefore, as an older defect that this round measured and did not fix.

### The listing still asserts, with numbers

`vmprobe10` asks for the same thing `dir D:\` would, through `FindFirstFileA`, which is safe to run in a
window that can be lost.  It was lost: the console dropped into KDB with ReactOS's own assertion, and the
driver's numbers are new --

```
f2fs.sys: entry major=12 irql=0
f2fs.sys: dirctl: entered
f2fs.sys: dirctl length=16384
f2fs.sys: dirctl: buffered
f2fs.sys: rd: entries=7
f2fs.sys: rd: placing
f2fs.sys: rd: placed
f2fs.sys: cursor from=0 bytes=776 next=7
f2fs.sys: qdir: finishing

*** Assertion failed: DirInfo.FullDirInfo->NextEntryOffset == 0
***   Source File: ../dll/win32/kernel32/client/file/find.c, line 902

Break repeatedly, break Once, Ignore, terminate Process or terminate Thread (boipt)?
kdb:>
```

Seven records (five files plus `.` and `..`), 776 bytes, `next=7`, and the last record does not terminate
the chain -- where the previous round measured three records and 312 bytes on its one-file volume.  `i`
(Ignore) returned the system to the console without a bugcheck but the probe never printed an entry, and
a clean shutdown still completed.  The section above records this as `ReturnSingleEntry` plus the wildcard
translation and the pointer panic, all fixed in `16c8425`, which postdates this image -- so this is the
"before" of that fix, measured on a volume with five names rather than one.

### What this round proves

* `2bd0864` **at `89c1d5b`** does not break the driver on ReactOS: a volume mounts, a directory is
  created, a file is created, written, flushed, read back and deleted, and no bugcheck, assertion or KDB
  entry appears in four boots -- the single `IoCompleteRequest` call site in the image is the wrapper's,
  and the removal of `verify_volume`'s private completion did not cost the mount;
* **the probe process now exits**: `=== done ===` is followed by the prompt, `Enter` produces a second
  prompt, and the shutdown report names fourteen processes and **not** the probe, where four previous
  rounds recorded `VMPROBE4.EXE is still RUNNING` on the same binary (`sha256 42bacca9...`);
* the volume is **still consistent** after one and after two write sessions: `f2fsnt check` reports no
  problems, `fsck.f2fs -f` exits 0 with every `[FSCK]` line `[Ok..]`, the checkpoint declares no
  `nat_bits` (`state 105`) and the in-place overwrite leaves no `wrong ext` assertion;
* `type D:\hello.txt` does not terminate, every read IRP carries `offset=0`, and the previous image loops
  the same way -- so it is not a consequence of this change;
* `FindFirstFile` still trips ReactOS's `NextEntryOffset` assertion at this image, now with the driver's
  own numbers (7 records, 776 bytes).

### What it does not prove

* **anything about the completion rule at `HEAD`**: `7c84db7` and `19bb95d` changed it after this image,
  so `should_complete`'s `IRP_DEFER_IO_COMPLETION` branch has never run on a guest -- and this run cannot
  distinguish "our completion is what released the file object" from `7c84db7`'s account, that ReactOS was
  completing the deferred reads itself and the leak was in the non-deferred paths;
* **that a completion never happens twice**: no bugcheck appeared, but the run cannot show that the I/O
  manager did not also complete a deferred request (ReactOS's completion is reference-counted; nothing in
  this round inspected it);
* that **asynchronous I/O works**: the overlapped probe completed inline both times and is not a
  discriminator, as described above;
* anything about `WriteMode::WriteBack`, unchanged: only write-through exists in this build;
* that the guest's `type` loop and the `dir` assertion are independent of each other -- both are measured,
  neither is diagnosed here;
* anything about the security handlers.

### Where the next person should start

The completion condition at `HEAD` is not the one this round measured: build `75eaccc` or later and run
`vmprobe4` unchanged, so the `IRP_DEFER_IO_COMPLETION` branch gets the same two signals this round used --
the prompt returning, and no `VMPROBE4.EXE` in the shutdown report.  Then the read position, which is the
reason `type` never ends: the probe's single read at offset 0 cannot see it, so the probe to write is one
that reads a file in 512-byte chunks and asserts that the second chunk is the file's second 512 bytes and
that the read past the end returns `STATUS_END_OF_FILE`.

### Artifacts

All under `/var/tmp/vm-work5/`, this round's own directory; `/var/tmp/vm-work/`, `/var/tmp/vm-work2/`
and `/var/tmp/vm-work3/` were read and not written, and `/var/tmp/vm-work4/` belongs to a concurrent run
and was left alone.  That run also held VNC display `:7` while this one started, so this round used
`127.0.0.1:9` with its own monitor socket `mon7.sock`; nothing else changed.  `disk.img` is the 256 MB MBR
disk, and each `vol*.img` is its partition extracted with `dd bs=512 skip=2048 count=522240`.

* the image: `F2FS.SYS` (`a4de9bfec30862e522482bfe5d0a271a27ebeb3adcdf2731bf21bb0489bff003`, `89c1d5b`),
  with `build-driver.log`, `build-commit.txt`, `objdump-image.txt` (the one call site);
* the volume states: `vol-after-session1.img`
  (`404e8e161ce92d65d94f819082ac2027bf2644b936f554a45b82c46e4ac54308`), `vol-after-session2.img`
  (`6a087a6132ba1ef4d1aecf4cfdc6bae823acfca79bd86fe83534657821146c68`) and
  `vol-after-old-image.img` (`ea5d591c4e29f9bf349e94d470f19cede2691f935fef542e8b5d20fb2bf24e83`), plus
  `disk.img` (`96976480cc1585e3d0a2d4739f8577280b99c62a99ebca8fb8b26e0669de7def`) as it stood at the end;
  the pristine `fs.img` was deleted for disk space after its hash was taken
  (`98497951d43b0ce6d57d9da393f3352e1ad080447115569f5968cf20197c4883`) and is regenerable from the
  four commands above;
* what the host read out of it: `cat-vmprobe.txt` (`475121a55daf2dc27ba37fc3a54dec9335d4763cd4559fc2e74c1523fb9e0ddc`),
  `cat-big-after-overwrite.txt` (`2c0edd5785e58f04e5d2d0a4db76f03b9d92e7263ee11e85aaad26e1d55f0d36`) and
  `payload-check.txt` (`MATCH` against `payload.py`'s regeneration);
* every verdict: `host-check-pristine.txt`, `host-check-session1.txt`, `host-check-session2.txt`,
  `host-check-after-old-image.txt`, `host-ls-pristine.txt`, `host-ls-session1.txt`,
  `host-ls-session2.txt`, `fsck-pristine.txt`, `fsck-session1.txt`, `fsck-session2.txt`;
* the guest traces, one per boot: `serial-boot1.log` (`acf432ca...`), `serial-boot2.log`
  (`9f8bb289...`), `serial-boot3.log` (`97957e07...`), `serial-boot4.log` (`8b3c82f9...`);
* the screenshots quoted or relied on: `dir-driver2.png` (the guest's 997,909), `sc-start.png`,
  `probe1-write.png`, `bottom-again.png` (the prompt, and a second one from `Enter`), `boot2-p1-tail.png`
  and `boot2-p1-head.png` (the full transcript through `type` and `find`), `probe9-async.png`,
  `boot2-type.png` (the `type` loop), `probe10-listing.png` and `probe10-after-ignore.png` (the
  assertion and the KDB prompt), `boot4-type-old.png` (the same loop on the previous image),
  `boot4-ok.png` (995,646 bytes, the old image, `RUNNING`);
* the probes, all scratch and none of it repo code: `vmprobe4.c` / `VMPROBE4.EXE`
  (`32890dcf...` / `42bacca9...`, the previous rounds' exported binary, reused unchanged), `vmprobe9.c` /
  `VMPROBE9.EXE` (`3e431363...` / `5cee796a...`, overlapped read and write), `vmprobe10.c` /
  `VMPROBE10.EXE` (`b2d8eaaa...` / `fa7e4bf6...`, `FindFirstFileA`); `payload.py`, `drive5.py`
  (`ecb2710b...`, the monitor driver -- keyboard only, after the mouse proved unreliable in this guest),
  `mkdisk.py` (`92587d96...`);
* the data CDs: `drv.iso` (`141f5612...`, `89c1d5b` plus `VMPROBE4`/`VMPROBE9`), `drv2.iso`
  (`2ef3e2c9...`, plus `VMPROBE10`), `drv4.iso` (`ba081279...`, the previous image as `F2FS.SYS`).

One caveat about boot 1's screen evidence: the console window in that session was closed by my own clicks
while trying to scroll its buffer (the log's last two lines before the power event are the desktop-teardown
messages that accompany `cmd`'s exit: `Console Dispatcher Active: 2 2`, `Attempted to close thread
desktop`).  The prompt-return and `Enter` evidence is from before that, and boot 2 reproduced both
independently, which is why the transcript quoted above is boot 2's.


### What this round's image did not include

The tree moved inside the round.  The image is `89c1d5b`, and four commits landed after it, two of which
rewrite the completion condition itself: `7c84db7` found that ReactOS's `IopPerformSynchronousRequest`
completes a *deferred* request on the driver's behalf (`ntoskrnl/io/iomgr/iofunc.c:145-160`,
`NtReadFile` passes `Deferred = TRUE`), so completion now skips `IRP_DEFER_IO_COMPLETION` rather than
happening unconditionally.  **This run is evidence for the unconditional form only**; `should_complete`'s
defer branch has no guest behind it, and neither do `16c8425` (single-entry, wildcard codes, the
`UnicodeString` panic) or `75eaccc` (a continuation's pattern is a marker, not a filter).  The next boot
should be `75eaccc` or later and should watch the same two signals -- the prompt returns, and no
`VMPROBE*.EXE` in the shutdown report -- plus `recs=1` in the trace for a `FindFirstFile`.

Given that, the round's verdict is deliberately narrow: **completing in one place did not break the
driver, and it is what the stuck process was waiting for.**  No bugcheck, every operation behaved, the
volume came out clean -- and `=== done ===` was followed by a prompt, with the probe absent from a
shutdown list that named fourteen other processes and, in a control boot, named `cmd.exe` with the console
open.  Four earlier rounds had recorded `VMPROBE4.EXE is still RUNNING` on the same binary.

## 2026-10-28, the fifth round: the position advances, `dir` is safe, and the filter does not hold

Six changes had landed and none of them had been on a guest, so this round is six checks: four answer
**yes**, one answers **half**, and one could not be measured at all.  The half is the interesting one.
`dir D:\` now lists the volume without killing the console and `dir D:\*.txt` -- the very next thing
anyone types -- returns **every** entry, `big.txt` twice and `.` not at all.  The listing was made safe
and its filter does not hold.

The image is `f037976`, which is `d80f8aa` plus two commits that landed between the brief and the
build and that both touch the same contract; the round therefore measures all three.  Nothing was
changed in the repository, no git command that writes was run, and every artefact is indexed with a
`sha256` in `/var/tmp/vm-work6/README.md`.

### The image, and the three commits it contains

`crates/` was clean at build time (`git status --porcelain -- crates/` empty) and the documented
command printed what the check is for:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 1007035 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 c0af76ea7bc51585e99c80ec6fb4b0faacee199242883e0f867d057c51d8d870`, **1,007,035 bytes**, commit
**`f037976`**.  The image went to the guest by copying it off a data CD over
`C:\ReactOS\system32\drivers\f2fs.sys`, and the console's own `dir` reports the same byte count, so
the image that ran is the image that was built:

```
 Directory of C:\ReactOS\system32\drivers

10/27/2026  04:34 PM             1,007,035 f2fs.sys
    1 File(s)        1,007,035 bytes
```

It loaded and registered as before (`f2fs.sys: registered as a filesystem; majors=17 handlers=15`)
and `sc start f2fs` answered `STATE : 4 RUNNING` in both boots.  `objdump` still finds exactly one
`IoCompleteRequest` call (`1001ad57`, inside `dispatch17through_big_stack`), so the completion shape the last
round confirmed is the shape this round measured, with `7c84db7`'s condition compiled in.

**The tree moved inside the round, and this time it moved in the same direction.**  `d80f8aa` advanced
the position on a transfer; `a162973` made `FilePositionInformation` report the live position; and
`f037976` serves *setting* it, which is `SetFilePointer`'s class.  All three are in this image, and
section (1) measures all three separately rather than treating the image as only `d80f8aa`.

### The volume, and the control

One fresh volume: `truncate -s 267386880`, `mkfs.f2fs -f -l VMVOL`, then a seed tree through
`sload.f2fs -f seed -t /` -- `hello.txt` (17 bytes, the same file every round has used), `big.txt`
(6400 bytes, `payload.py`'s payload), `seq.txt` (6050 bytes, `bytes((i*37+11) & 0xFF)` so a misplaced
chunk cannot hide behind a periodic pattern), `notes.md` (10 bytes, deliberately **not** `.txt`) and
`sub/{one,two}.txt`.  Placed at LBA 2048 of a 256 MB MBR disk (type 0x83).

The pristine control, before any boot:

```
$ f2fsnt check fs.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-pristine.img
Info: Checked valid nat_bits in checkpoint
Info: checkpoint state = 181 :  trimmed nat_bits unmount
... every [FSCK] line [Ok..] ...
Done: 0.014088 secs                                    # exit 0
```

`181` is the state `mkfs` + `sload` leaves behind, which is the comparison this round needs: the
driver's mount is supposed to take it to `105` and drop the `nat_bits` claim.

Two boots, one volume, both shut down with `system_powerdown` on the monitor:

| boot | what it did | log |
| --- | --- | --- |
| 1 | `type D:\hello.txt`, `VP6` (chunked reads and a seek), `VP7` (`FindFirstFile` chain), `VP8` (23 directory queries), `dir D:\`, `dir D:\*.txt`, `VP9` | `serial-boot1.log` |
| 2 | `VMPROBE4.EXE` (create-with-content, in-place overwrite, mkdir, create+delete), `type D:\big.txt`, `dir D:\` | `serial-boot2.log` |

Neither log contains `*** Assertion failed`, `kdb:>` or `PANIC --` (`grep -ci` is 0 for all three in
both).  This round did not provoke either of the two guest-killing defects recorded below:
`GetFileAttributes` was not called anywhere, and the one risky command (`dir D:\`) was placed after
everything it could take down.

### (1) `type D:\hello.txt` prints the file once and returns -- works

The command, typed at the prompt:

```
C:\Documents and Settings\Administrator>type D:\hello.txt
F2FS-ON-NT hello
C:\Documents and Settings\Administrator>
```

Once, and the prompt is back on the next line.  The driver's trace for that command is **one** read:

```
f2fs.sys: read length=512 offset=0
```

Against the previous round's 679 reads, every one at `offset=0`.  One read is where `F2FS-ON-NT hello`
comes from: `CurrentByteOffset` advanced by the 17 bytes transferred, and `type` stopped there rather
than asking again.  A caller that *does* ask again is section A's probe, and the trace below shows it
arriving at `offset=17` and being told zero bytes -- so "stopped early" and "stopped at EOF" are both
consistent with the position having moved, and only the probe separates them.

The stronger probe is `VP6`, which reads a file in fixed-size chunks to the end and prints the
**returned lengths** run-length encoded, the assembled bytes' sum, and the head and tail:

```
=== f2fs vp6 (sequential reads) ===
A:seq.txt(100): reads=62 lens=100*60,50*1,0*1
A:seq.txt(100): total=6050 sum=771147
A:seq.txt(100): head=0b30557a9fc4e90e33587da2c7ec1136 tail=254a6f94b9de03284d7297bce1062b50
B:big.txt(4096): reads=3 lens=4096*1,2304*1,0*1
B:big.txt(4096): total=6400 sum=627105
C:hello.txt(512): reads=2 lens=17*1,0*1
C:hello.txt(512): total=17 sum=1256
C:hello.txt(512): head=463246532d4f4e2d4e542068656c6c6f0a tail=463246532d4f4e2d4e542068656c6c6f0a
D: SetFilePointer(BEGIN,1000) -> 1000 err=0
D: read at 1000 n=50 sum=6083 (want 6083)
D: head=93b8dd02274c7196bbe0052a4f7499be (want 93b8dd02274c7196bbe0052a4f7499be)
D: SetFilePointer(CURRENT,0) -> 1050 err=0 (want 1050)
D: SetFilePointer(BEGIN,0) -> 0 err=0
D: read at 0 n=17 sum=1891 (want 1891)
D: head=0b30557a9fc4e90e33587da2c7ec1136 (want 0b30557a9fc4e90e33587da2c7ec1136)
=== done ===
```

Everything the check asks for is in that block, and every number is the host's own for the seed file:

* **the position advances by the transferred count**: 60 reads of 100, then **one read of 50**, then
  **one read of 0**.  62 reads, 6050 bytes, and the sum `771147` is the sum of the file's 6050 bytes;
* the assembled content is the file *in order* -- head `0b30557a...` is byte 0 and tail
  `254a6f94...` is bytes 6034..6049, both recomputed from the seed on the host;
* `hello.txt` is 17 then 0; `big.txt` is 4096, 2304, 0 -- the last full read is short and the read past
  the end returns zero, which is what "then EOF" means;
* `big.txt`'s sum `627105` is the payload's sum, the same one every previous round measured for the
  same 6400 bytes;
* **the seek half of the contract works too** (`f037976`, in this image and untested before):
  `SetFilePointer` to 1000 returns 1000, the 50 bytes read there sum to `6083` against an expected
  `6083`, `FILE_CURRENT` then reports **1050** -- the position after a 50-byte read -- and seeking back
  to 0 reads the first 17 bytes again.

The read trace is the same story from the driver's side, one line per request:

```
f2fs.sys: read length=100 offset=0
f2fs.sys: read length=100 offset=100
...
f2fs.sys: read length=100 offset=6000
f2fs.sys: read length=100 offset=6050      <- the short read's follower: the end
f2fs.sys: read length=4096 offset=0
f2fs.sys: read length=4096 offset=4096
f2fs.sys: read length=4096 offset=6400
f2fs.sys: read length=512 offset=0
f2fs.sys: read length=512 offset=17
f2fs.sys: read length=50 offset=1000       <- after SetFilePointer(1000)
f2fs.sys: read length=17 offset=0          <- after SetFilePointer(0)
```

and a second, independent confirmation on the guest's own `type`, this time of a file with data blocks
rather than an inline one: `type D:\big.txt` (6400 bytes) arrives as thirteen reads at `offset=0, 512,
1024 ... 6144`, prints the payload once and returns to the prompt.

**What this proves.**  `d80f8aa` is right on the target: a synchronous handle's position moves by the
bytes transferred, so `type` terminates, a chunked reader sees a short read and then EOF, and the
content at each offset is the file's content at that offset.  `a162973` and `f037976` are right too:
the query reports the live position and the set places it.

**What it does not prove.**  Anything about position handling for **asynchronous** or paging I/O --
`advance_position` deliberately does nothing for either, and every handle in this round was
synchronous, so the two `return`s in that function are unexercised.  Nothing about more than one
handle on the same file, or about a seek past the end followed by a read.

### (2) `dir D:\` lists and does not assert; `dir D:\*.txt` does not filter

The first half is the check that had to be run carefully, because until `16c8425` it killed the
console.  It does not:

```
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

10/27/2026  04:32 PM        <DIR>          .
10/27/2026  04:32 PM        <DIR>          ..
10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM                10 notes.md
10/27/2026  04:32 PM             6,050 seq.txt
10/27/2026  04:32 PM        <DIR>          sub
               4 File(s)         12,477 bytes
               3 Dir(s)     239,075,320 bytes free
```

The names, their sizes, the directory entries, and the prompt afterwards.  It also ran a second time,
after the write session of boot 2 (`big.txt` 6,400, `vmprobe.txt` 6,400, `vmprobe-dir`), so this is
not one lucky ordering.  The free-space line is worth a sentence of its own: `239,075,320` bytes is
the volume's real free space, where the third round read `~1.4e19` from a query the driver refused and
the fourth served as class 7 (`90b3f76`) without a guest to prove it.

The driver's side of `dir D:\` is eight queries -- seven records and one empty one that ends the
enumeration:

```
cursor from=0 bytes=96  next=1 single=true      # "."
cursor from=1 bytes=104 next=2 single=true      # ".."
cursor from=2 bytes=112 next=3 single=true      # "big.txt"
cursor from=3 bytes=112 next=4 single=true      # "hello.txt"
cursor from=4 bytes=112 next=5 single=true      # "notes.md"
cursor from=5 bytes=112 next=6 single=true      # "seq.txt"
cursor from=6 bytes=104 next=7 single=true      # "sub"
cursor from=7 bytes=0   next=7 single=true      # no more files
```

**The legacy codes are translated, measured directly.**  `VP8` asked with them rather than hoping a
`dir` would supply one, and each form ReactOS's `find.c` rewrites a pattern into behaves:

```
q[2] D:\ "*.txt"  single=0 st=00000000 info=112 <big.txt nx=0> recs=1
q[4] D:\ "<"      single=0 st=00000000 info=96  <.       nx=0> recs=1
q[5] D:\ "<.txt"  single=0 st=00000000 info=112 <big.txt nx=0> recs=1
q[6] D:\ ">"      single=0 st=00000000 info=96  <.       nx=0> recs=1
q[7] D:\ ""txt"   single=0 st=80000006 info=0   recs=0
```

`<` is `*` and `>` is `?`, `<.txt` is `*.txt` and finds `big.txt` where the third round found nothing,
and `"txt` (the dot code followed by `txt`) is `STATUS_NO_SUCH_FILE` with no records, which is the
right answer because nothing here is named `.txt`.  That is the whole translation, measured rather
than inferred from a listing.

**The second half fails.**  `dir D:\*.txt` should return three names and returns seven: the three
matches, `big.txt` a second time, `..`, and the two entries that do not match at all (`notes.md` and
`sub`).  `.` is missing entirely:

```
C:\Documents and Settings\Administrator>dir D:\*.txt

 Directory of D:\

10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM        <DIR>          ..
10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM                10 notes.md
10/27/2026  04:32 PM             6,050 seq.txt
10/27/2026  04:32 PM        <DIR>          sub
               5 File(s)         18,877 bytes
               2 Dir(s)     239,075,320 bytes free
```

`notes.md` is not a `.txt` file, `sub` is not a file at all, and `18,877` is `12,477 + 6,400` -- the
whole directory plus a second copy of `big.txt`.  `FindFirstFileA("D:\*.txt")` walks the same seven
records (`VP7` below), so this is the driver and not `dir`.

The trace says what happened in one line and then in the line after it:

```
f2fs.sys: rd: entries=7
f2fs.sys: cursor from=0 bytes=112 next=1 single=true     # big.txt: the first match
f2fs.sys: cursor from=1 bytes=104 next=2 single=true     # ..:  index 1 of the *unfiltered* list
f2fs.sys: cursor from=2 bytes=112 next=3 single=true     # big.txt again
f2fs.sys: cursor from=3 bytes=112 next=4 single=true     # hello.txt
f2fs.sys: cursor from=4 bytes=112 next=5 single=true     # notes.md
f2fs.sys: cursor from=5 bytes=112 next=6 single=true     # seq.txt
f2fs.sys: cursor from=6 bytes=104 next=7 single=true     # sub
```

Two defects, both in `perform::read_directory` and both visible in that quote:

* **the cursor is advanced by records written while it is compared against entries iterated.**  `from`
  is measured against `seen`, which counts *every* entry the walk passes, but the returned
  `next_cursor` is `from + placed.records` -- the number of records *emitted*.  When the filter skips
  entries the two differ by the number skipped: `big.txt` is entry 2, two entries were skipped, so the
  call returned it and reported `next=1`.  The next call therefore resumed at entry 1, `..` -- before
  the record it had just returned;
* **the filter is dropped as soon as the cursor moves.**  `75eaccc`'s rule -- "the pattern is the
  *initial* filter, so it applies only when the enumeration starts" -- is right about the *continuation
  name* being a resume marker and wrong as written, because the cursor it resumes from is an index into
  the **unfiltered** list.  From `cursor from=1` on there is no pattern, so every remaining entry is
  delivered.

Both halves are consequences of the same missing idea: the handle has to remember the *initial
pattern* for the life of the enumeration, and the cursor has to be an index into the list the pattern
was applied to.  Neither is a guess -- the numbers above are the two off-by-two.

**What this proves.**  `16c8425`'s two changes are both right and both necessary on the target: the
single-entry reply is what stops ReactOS's `assert(DirInfo.FullDirInfo->NextEntryOffset == 0)` (the
trace shows `single=true` and one record per call), and the legacy-code translation works, because
and it translates the codes ReactOS sends, measured four ways rather than argued from one listing.
`dir` is now safe to run, which it was not -- and `dir D:\` lists seven records where the third round
listed none.

**What it does not prove.**  That a *filtered* enumeration works -- it does not, above.  Nothing about
a pattern whose matches are not the first two entries of the directory (the arithmetic is off by the
number of skipped entries, so a match further down is off by more), and nothing about `restart=TRUE`
on an existing handle.

### (3) a `FindFirstFile`/`FindNextFile` loop walks every entry -- works

`75eaccc` is about the continuation's `FileName` being the *last entry's name* rather than a pattern.
The decisive measurement is a loop that runs to `ERROR_NO_MORE_FILES`:

```
=== f2fs vp7 (FindFirst/FindNext) ===
  [0] .            a=00000010 sz=4096
  [1] ..           a=00000010 sz=4096
  [2] big.txt      a=00000020 sz=6400
  [3] hello.txt    a=00000020 sz=17
  [4] notes.md     a=00000020 sz=10
  [5] seq.txt      a=00000020 sz=6050
  [6] sub          a=00000010 sz=4096
D:\*: n=7 last_err=18 (18=ERROR_NO_MORE_FILES)
...
D:\*.txt: n=7 last_err=18 (18=ERROR_NO_MORE_FILES)
...
D:\sub\*: n=4 last_err=18 (18=ERROR_NO_MORE_FILES)
=== done ===
```

Seven names in order for `D:\*`, four for `D:\sub\*`, and the loop ends where it should rather than at
the first entry -- which is what the rule is for.  The driver's side is eight queries for seven records
(seven `single=true` replies with `bytes=96, 104, 112, 112, 112, 112, 104` and their `next=` rising
1..7, then one `bytes=0 next=7`), and `D:\sub\*` is five queries for four records.  So the
continuation *is* recognised as a continuation: the handle's cursor is what advances it, the marker
name is not used as a filter, and the enumeration reaches the end.

The `D:\*.txt` line in that transcript is the same defect as section (2) seen from `kernel32`: seven
records where three should be returned, `..` and `big.txt` in it, and `notes.md` and `sub` too.

**What this proves.**  `75eaccc`'s core rule is right: a continuation carrying the last entry's name
walks the rest of the directory instead of stopping at the first entry.  Before it, an enumeration
would have ended after one name once `ReturnSingleEntry` was honoured.

**What it does not prove.**  That the enumeration is *filtered* -- the filter is gone from the second
record on, as above.  Nothing about a caller that passes `RestartScan=FALSE` on a *new* handle, or
about two enumerations open on the same directory at once.

### (4) an odd directory query: could not be measured

This one asked for the opposite of the rest: provoke the call that used to kill the guest, and watch
it be an error instead.  **It was not provoked, so this check is not measured -- only bounded.**

Boot 1 issued **66** directory queries that reached the handler (23 from `VP8` with fresh handles on
`D:\` and `D:\sub`, six from `VP9`, and the rest from `FindFirstFile`/`dir`).  Every one of them
printed the pattern branch it chose, and none of them panicked:

| pattern branch | queries | of which first call (`cursor from=0`) |
| --- | --- | --- |
| `pattern: indirect` | 34 | 34 |
| `pattern: embedded` | 32 | **0** |

```
assertions: 0   kdb: 0   panic: 0        # both logs, whole round
```

The call that panicked in the third round took the **embedded** branch with a plausible `Length` and a
junk `Buffer`.  The fix's `plausible()` now includes the pointer, so an embedded read is only chosen
when its `Buffer` really is non-null and two-byte aligned -- and here it was chosen 32 times, every one
of them on a *continuation*, where the pattern is ignored (section 2) and the read therefore harms
nothing. **No first call ever chose it**, so the call that used to panic was not reproduced.

The deterministic route failed too, and for a reason worth recording.  `VP8`'s last query passed a
`UNICODE_STRING` whose `Buffer` was deliberately one byte off a two-byte boundary
(`Length=4 MaximumLength=6 Buffer=0022fef9 (mod 2 = 1)`) and expected
`STATUS_OBJECT_NAME_INVALID` from the new guard.  It got a correct one-record reply instead:

```
odd: Length=4 MaximumLength=6 Buffer=0022fef9 (mod 2 = 1)
q[22] D:\ "h*" single=0 st=00000000 info=112 <hello.txt nx=0> recs=1
```

The pattern's *text* survived -- `h*` matched `hello.txt` -- so ReactOS copied the string's contents
somewhere aligned before the driver saw it and the unaligned pointer never reached `units_checked`.
Neither the address-dependent misread nor this deterministic one can therefore be reached from a
user-mode caller on this build.

**What this proves.**  That no directory query in this round killed the guest, over 66 of them,
including 32 that took the branch the panic came from.  That is a bound, not the check.

**What it does not prove -- and this is a residual risk, not a formality.**  `plausible()` establishes
that the misread `Buffer` is non-null and aligned; it does not establish that it is *mapped*.  All 32
embedded reads here landed on memory that was readable -- none faulted -- and an aligned-but-unmapped
junk pointer would still fault in kernel mode, which is a bugcheck.  A `ProbeForRead` or an SEH frame is the complete answer, the same
one `STATUS.md` already records as owed for `SET_SECURITY`.  `dir D:\sub` was the call that panicked in
the third round and it is in this round's 66 (`q[8]`..`q[19]`, twelve calls, one record each).

### (5) the completion change holds, with its new condition -- works

The last round confirmed the *unconditional* form.  This image has `7c84db7`'s condition (skip
completion when the caller set `IRP_DEFER_IO_COMPLETION`) and the same two signals were watched: does
the driver still work, and does the probe that used to hang exit.

It works: no bugcheck, no assertion, no KDB entry in either boot, every operation of the write session
in boot 2 behaving, and 87 read IRPs completing across the two boots (70 in boot 1, 17 in boot 2)
alongside three writes and four flushes.  The probe exits, twice, from two different
programs -- `=== done ===` is followed by the prompt in `VP9` (boot 1) and in `VMPROBE4` (boot 2):

```
=== done ===
C:\Documents and Settings\Administrator>
```

and the shutdown report of each boot names fifteen processes and **none of them is a probe**, while
naming the console:

```
(ntoskrnl/po/poshtdwn.c:247)     kbswitch.exe is still RUNNING (000002C8)
(ntoskrnl/po/poshtdwn.c:247)         cmd.exe is still RUNNING (000002E4)
f2fs.sys: clean shutdown; volume marked clean
(drivers/bus/acpi/osl.c:937) Entering sleep state S5.
```

`cmd.exe` is the control that the list is live and not filtered, and `grep -ci "VMPROBE4.EXE is still"`
is `0` in both logs -- against four earlier rounds that recorded `VMPROBE4.EXE is still RUNNING` in
exactly this place.

The write session that used to be the stickiest case -- a create with content, an in-place overwrite,
a directory create, a create and a delete -- ran to the end:

```
[R1] hello.txt (inline): n=17 sum=1256
[R2] big.txt (data blocks): n=6400 sum=627105
[A] CreateFile CREATE_ALWAYS: handle=0000078c
[A2] WriteFile: ok 6400 bytes
[A3] FlushFileBuffers: ok
[B] CreateFile GENERIC_WRITE big.txt: handle=00000788
[B2] WriteFile: ok 24 bytes
[B3] FlushFileBuffers: ok
[C] CreateDirectory: ok
[D2] DeleteFile: ok
[R3] read back vmprobe.txt: n=6400 sum=627105
[R4] read back big.txt: n=6400 sum=626366
=== done ===
```

`626366` is the host's own sum for the payload with its first 24 bytes replaced by
`OVERWRITE-OK-2026-10-28\n`, so the in-place overwrite is not only accepted but visible in the
read-back.  The driver's trace is the whole sequence, and the delete reaches it for the third round
running: `/vmprobe-tmp.txt` is created, written, queried (`IRP_MJ_QUERY_INFORMATION`, where
`FileAttributeTagInformation`'s class 35 arrives and which `DeleteFile` needs), disposed with a
`SET_INFORMATION` (major 6) and closed.

**What this proves.**  `7c84db7` did not cost the driver anything measurable on ReactOS: the reads,
writes, flush, mkdir, create, delete and read-backs all behave, and the process that four rounds could
not make exit does exit, with the shutdown report agreeing.

**What it does not prove.**  *Which branch any individual request took* -- the driver does not trace
`should_complete`, and every handler here returns a status rather than `STATUS_PENDING`, so this round
cannot separate "we completed it" from "ReactOS completed it for us".  That a completion never happens
twice: no bugcheck appeared over those 87 reads, but nothing here inspects the I/O manager's reference
count, so double completion is unevidenced rather than excluded.  And nothing about
asynchronous I/O, which no probe in this project has been able to discriminate yet.

### (6) the volume comes out clean -- works

After the read-only boot and again after the write session, the partition was extracted with the
documented `dd` and checked on the host.  `f2fsnt check` first:

```
$ f2fsnt check vol-after-read.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ f2fsnt check vol-after-write.img
checked 10 inodes, 31192 bytes, 19 live blocks in 119 segments
no problems found
```

then `fsck.f2fs -f` on a copy of the post-session partition, with the pristine control above:

```
$ fsck.f2fs -f fsck-after-write.img
Info: CKPT version = 46b1b88c
Info: checkpoint state = 105 :  trimmed compacted_summary unmount

[FSCK] Max image size: 20 MB, Free space: 234 MB
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0x13]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0xa]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0xa]
[FSCK] valid_inode_count matched with CP              [Ok..] [0xa]
[FSCK] free segment_count matched with CP             [Ok..] [0x70]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.014086 secs                                    # exit 0
```

Every line is `[Ok..]`, the state is **105**, there is **no `nat_bits` line**, there is no `[ASSERT]`
of any kind and no `has wrong ext`; the checkpoint version moved `46b1b881` -> `46b1b88c`, so the
volume checked is the one the session produced.  The read-only boot produced the same shape --
`state = 105`, all `[Ok..]`, no assertion -- which is the mount's `nat_bits` change and nothing else.

The bytes are on the medium as the guest reported them, read out of the extracted partition on the
host: `/vmprobe.txt` is the payload byte for byte (`475121a5...`), `/big.txt` is the payload with its
first 24 bytes replaced (`0d1dcf45...`, sum `626366`), and `/hello.txt` and `/seq.txt` are still
`335f880f...` and `cb8d4971...` -- the files the writes were *not* aimed at are untouched.

**What this proves.**  A session with create-with-content, an in-place overwrite and a delete leaves a
volume both checkers accept, with `state 105`, no `nat_bits` claim, every `[FSCK]` line `[Ok..]`, and
the written bytes exactly where the host expects them.  Nothing regressed in the write path.

**What it does not prove.**  A second write session on the same volume (the round had one, deliberately:
the previous round's worst case was the *second* session, and re-running it would have cost a boot
without answering any of the six checks); nothing about `WriteMode::WriteBack`, which still does not
exist in a selectable form; and nothing about a write larger than 6400 bytes.

### The `ReturnSingleEntry` byte is not the caller's flag

An observation that fell out of section (4)'s census and that matters more than the census itself.

Every one of the 66 directory queries printed `single=true`, including the six `VP9` issued with
`ReturnSingleEntry = 0`:

```
cls=3 len=150   single=1 -> st=00000000 info=96  recs=1
cls=3 len=150   single=0 -> st=00000000 info=96  recs=1
cls=3 len=65536 single=0 -> st=00000000 info=96  recs=1
cls=3 len=65536 single=1 -> st=00000000 info=96  recs=1
cls=3 len=65536 single=0 -> st=00000000 info=112 recs=1     # "*.txt": big.txt
cls=3 len=65536 single=0 -> st=00000000 info=96  recs=1     # D:\sub
cls=1 len=65536 single=0 -> st=c0000003 info=0   recs=0     # class 1: STATUS_INVALID_INFO_CLASS
```

`single=` is printed from the same variable the decision uses, so that column is the read itself, not
an interpretation.  The reason it never varies is in the `params` line beside it: `QD_SINGLE` is 20 on
i386 -- `Parameters` starts at 4 and `ReturnSingleEntry` follows `Length`, `FileName`,
`FileInformationClass` and `FileIndex` -- and the dword at 20 is an **address**, the same one for
every request in a boot:

```
boot 1: 66/66  @20=0xb18dec88        # and the round-3 log: @20=0xb18e4c88
boot 2: 10/10  @20=0xb18e4858
```

The same value appears for a `FindFirstFile` that sets the flag and for a probe call that clears it,
so it is not tracking the argument; its low byte (0x88, 0x58) is what makes `single` true.  On this
guest ReactOS evidently does not put a `BOOLEAN` there -- either its `Parameters.QueryDirectory`
carries something else at that offset or nothing at all, and the header the offsets were measured
against is mingw's WDK, not ReactOS's headers.

Three consequences, in order of how much they matter:

1. **Every directory query returns exactly one record.**  Not a wrong listing, and not illegal --
   a short page is a legal page, and `status_of` answers `STATUS_SUCCESS` whenever one record was
   placed, so a caller that wanted the whole listing simply loops.  `dir` and `FindFirstFile` want one
   record and get one, which is why everything in sections (2) and (3) works.
2. **The cursor arithmetic is therefore exercised one record at a time**, which is why section (2)'s
   off-by-two is small on this volume and would be larger on a directory whose matches sit further
   down.
3. **It is luck that it is nonzero.**  The value is unrelated memory that happened to be readable and
   nonzero in all three boots where it was recorded.  If a boot left `0x00` at that byte, the driver
   would go back to returning whole pages to a caller that asked for one, and ReactOS's
   `NextEntryOffset == 0` assertion -- and the console that died with it for three rounds -- would come
   back.  `dir` working today is not the same as `ReturnSingleEntry` being served.

The fix is a measurement, not a guess: compare ReactOS 0.4.16's own `Parameters.QueryDirectory` (or
its `NtQueryDirectoryFile`) against `tools/nt-offsets`, or read the flags where ReactOS actually
stores them.  Until one of those is done, the honest description of the current state is "the driver
returns one record per query, for a reason it does not know".

### What this round proves

* **`d80f8aa` works on the target.**  `type D:\hello.txt` prints the file once and returns with one
  read at `offset=0` instead of 679; a 100-byte read loop over a 6050-byte file returns
  60 x 100 + 50 + 0 and its bytes sum to the seed's sum, with the head and tail at the right offsets;
  `type D:\big.txt` (6400 bytes) is thirteen reads ending at `offset=6144` and the prompt.  `a162973`
  and `f037976` work as well: `FILE_CURRENT` reports 1050 after a 50-byte read at 1000, and seeking
  back to 0 reads the first 17 bytes again.
* **`16c8425` makes `dir` safe.**  `dir D:\` lists all seven rows (the five real entries plus `.` and
  `..`) with the right sizes and returns to the prompt -- twice, before and after a write session -- where the same command killed the console in
  the previous round, and the trace shows the protocol it now keeps (`single=true`, one record,
  `bytes=96/104/112`).  The legacy-code translation works too, measured with the codes themselves:
  `<` -> 1 record (`.`), `<.txt` -> `big.txt`, `>` -> 1 record, `"txt` -> `STATUS_NO_SUCH_FILE`.
* **`75eaccc` fixes the continuation.**  `FindFirstFile`/`FindNextFile` walks all seven entries of
  `D:\*` and all four of `D:\sub\*` and stops at `ERROR_NO_MORE_FILES` (18), and the driver's trace
  shows the cursor advancing 0..7 with a final empty call, so the resume marker is not being used as
  a filter.
* **`7c84db7` did not cost the driver anything measurable.**  No bugcheck and no assertion in two
  boots, the write session behaves end to end, `=== done ===` is followed by a prompt in two different
  programs, and each shutdown report names fifteen processes -- including `cmd.exe` -- and no probe.
* **The volume is clean.**  `f2fsnt check` reports no problems after a read-only boot and after a write
  session; `fsck.f2fs -f` exits 0 with `checkpoint state = 105`, no `nat_bits` line, every `[FSCK]`
  line `[Ok..]` and no `[ASSERT]`, and the written bytes are in the extracted partition exactly as the
  host regenerates them.
* **`dir D:\*.txt` does not filter.**  It returns seven records -- the first match, then the rest of
  the directory from entry 1, `big.txt` and `..` twice, `notes.md` and `sub` included -- and the
  trace names both causes in two lines: the cursor advances by records written while it is compared
  against entries iterated, and the filter is dropped once the cursor moves.
* **The `ReturnSingleEntry` byte is not the caller's argument.**  All 66 queries report
  `single=true`; the dword at offset 20 is a per-boot address (`0xb18dec88`, `0xb18e4858`) and is the
  same for a caller that sets the flag and one that clears it.

### What it does not prove

* **That the third round's panic is fixed** -- only that it was not provoked: 66 queries, 32 of them
  on the branch that panicked, none killed the guest, and the deterministic route through an unaligned
  caller `Buffer` is normalised away by ReactOS before the driver sees it;
* that an aligned-but-unmapped misread `Buffer` cannot fault: `plausible()` checks nullness and
  alignment, not validity, and no probe or SEH frame protects the read;
* **that a filtered enumeration works**, in either direction -- `dir D:\*.txt` and
  `FindFirstFileA("D:\*.txt")` both return everything plus a duplicate;
* which branch of `should_complete` any request took, or that no request was completed twice;
* anything about asynchronous or paging I/O, about two handles on one file, about a second write
  session on the same volume, or about `WriteMode::WriteBack`;
* anything about the security handlers, `SET_SECURITY` included, which remain untested on the target.

### Where the next person should start

**The filter, in one place.**  `perform::read_directory` needs the pattern for the life of the
enumeration and a cursor measured in the same sequence: either the cursor becomes an index into the
filtered list (compute `next_cursor` from the position of the last emitted entry in `names`, not from
`from + placed.records`), or the handle remembers the initial pattern in its `FsContext` and the
continuation applies it.  Both are small; the first is smaller and makes the second unnecessary --
`75eaccc`'s rule is about not treating the *continuation name* as a pattern, and it stays true either
way.  The measurement that will say it worked is the one that failed here: `dir D:\*.txt` returns
three names, `FindFirstFileA("D:\*.txt")` walks three, and `dir D:\` still lists seven.

**Then the flag.**  Find out where ReactOS 0.4.16 stores `ReturnSingleEntry`, and read it there.
`tools/nt-offsets` measured against mingw's WDK and the number is right for that header; ReactOS's own
headers, or `NtQueryDirectoryFile`, are the authority for the guest.  Until this is answered `dir`
works for a reason, and the reason is a byte of unrelated memory that happens to be nonzero.

**Then the guard.**  The `as_units`/`units_checked` refusal is real and has unit tests, but it is
unreachable from a user-mode caller on this build and it does not check that the memory is mapped.
A probe or an SEH frame around the pattern read is the same work `STATUS.md` records for
`SET_SECURITY`, and it is the difference between "refuses what it can see" and "cannot fault".

### Artifacts

All under `/var/tmp/vm-work6/`, this round's own directory; `/var/tmp/vm-work3/`, `vm-work4/` and
`vm-work5/` were read and not written, and that directory's `README.md` indexes everything with a
`sha256`.  `disk6.img` is the 256 MB MBR disk, and each `vol-*.img` is its partition extracted with
`dd bs=512 skip=2048 count=522240` (`conv=sparse`, which changes only the host representation -- the
filesystem is at 100 %).

* the image: `F2FS.SYS` (`c0af76ea7bc51585e99c80ec6fb4b0faacee199242883e0f867d057c51d8d870`,
  `f037976`), with `build-driver.log`, `build-commit.txt`, `objdump-image.txt` (the one call site);
* the volume states: `fs.img` (`ae79fa42...`, pristine), `vol-after-read.img`
  (`3a9333bb...`, after boot 1) and `vol-after-write.img` (`ba44d6dd...`, after boot 2), plus
  `disk6.img` (`37b84b01...`) as it stood at the end;
* what the host read out of it: `cat-vmprobe.txt` (`475121a5...`), `cat-big.txt` (`0d1dcf45...`),
  `cat-hello.txt` (`335f880f...`), `cat-seq.txt` (`cb8d4971...`);
* every verdict: `host-check-pristine.txt`, `host-check-after-read.txt`, `host-check-after-write.txt`,
  `host-ls-*.txt`, `fsck-pristine.txt`, `fsck-after-read.txt`, `fsck-after-write.txt`;
* the guest traces, one per boot: `serial-boot1.log` (`0b059c48...`), `serial-boot2.log`
  (`f31fafcf...`);
* the probes, all scratch and none of it repo code: `VMPROBE4.EXE` (`42bacca9...`, the previous
  rounds' write probe, unchanged), `VP6.EXE`/`vp6.c` (sequential reads and a seek), `VP7.EXE`/`vp7.c`
  (the `FindFirstFile` chain), `VP8.EXE`/`vp8.c` (23 queries and the odd-`Buffer` query),
  `VP9.EXE`/`vp9.c` (the `ReturnSingleEntry` census), `drive6.py` (`3cbd6a6c...`, the monitor driver,
  keyboard only), `seed/` and `fs.img`'s construction in the section above;
* the data CD: `drv.iso` (`0480862a...`, image + three probes), `drv2.iso` (`e88f2027...`, + `VP9`);
* the screenshots quoted: `boot1-copy.png` (the guest's 1,007,035), `boot1-scstart.png`,
  `boot1-type.png`, `boot1-vp6.png`, `boot1-vp7.png`, `boot1-vp8.png`, `boot1-dir.png`,
  `boot1-dirtxt.png`, `boot1-vp9.png`/`boot1-vp9b.png`, `boot2-scstart.png`, `boot2-write.png`,
  `boot2-type.png`, `boot2-dir.png`, and the enlarged crops the quotes were read from
  (`crop-vp7.png`, `crop-dirtxt.png`, `crop-vp9b.png`, `crop-boot2-top.png`, `crop-boot2-dir.png`).


## 2026-10-28, the sixth round: the flags are read where they are written, the filter holds, and seven records come back in one request

Two fixes landed after the last boot and both of them touch the directory path that now works, so this
round is a regression round with one question underneath it: **is the byte the driver reads really the
caller's flags, or is `dir` still working for the old lucky reason?**  Four checks answer **yes, yes, yes
with one wrong status code, and seven**.  The seven is the round's number: with a 64 KiB buffer and
`ReturnSingleEntry` clear, one `NtQueryDirectoryFile` request returns **seven records**, where every
directory query since `16c8425` had returned exactly one -- 66 of 66 in the fifth round's census.

The "one wrong status code" is not the filter and not the flags.  It is what a pattern that matches
*nothing* returns: `STATUS_NO_MORE_FILES` today, where the documented answer is `STATUS_NO_SUCH_FILE`.
It is older than this round (the fifth round's own transcript shows the same `st=80000006` for a pattern
matching nothing, and that round's prose called it `STATUS_NO_SUCH_FILE`, which `0x80000006` is not), it
does not loop, and `dir` still prints "File not found" -- so it is a paper-cut rather than a regression,
but it is a measured mismatch with the check as written and it is recorded rather than excused.

The round is two boots and read-only.  Nothing was changed in the repository, no git command that writes
was run, and every artefact is indexed with a `sha256` in `/var/tmp/vm-work7/README.md`.

### The image, and the two commits under test

`crates/` was clean at build time (`git status --porcelain -- crates/` empty) and the documented command
printed what the check is for:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 1012297 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 5baf6c5ab68104687b97a6226fb10f3c4ffe5ddc48b34f21a2f282bdec4a045a`, **1,012,297 bytes**, commit
**`7adb6ec`**.  The code in it is `e709304`'s -- "read the directory flags from the stack, and index the
cursor into the filtered list" -- and the two commits between the brief's `2d71133` and this build
(`1c4eec5`, `7adb6ec`) are documentation only, with `git diff --stat 2d71133..HEAD -- crates/ scripts/
tools/` empty.  The tree went on moving while the round ran, also by documentation only: `HEAD` was
`dd54ee3` when the round ended, and `git diff --stat 7adb6ec..HEAD -- crates/ scripts/ tools/` is empty.
So the image was built from the code that is at `HEAD`, and the round measures one commit rather than a
moving target.

The image went to the guest by copying it off a data CD over `C:\ReactOS\system32\drivers\f2fs.sys`.  The
first attempt's overwrite prompt ate the next typed command and copied nothing (recorded in
`boot1-copy.png`, and worth knowing: `copy` asks `(Yes/No/All)?` on a destination that already exists, so
the retry is `copy /y`); the guest's own `dir` then reports the same byte count the build produced:

```
C:\Documents and Settings\Administrator>dir C:\ReactOS\system32\drivers\f2fs.sys
 Volume in drive C has no label.
 Volume Serial Number is 022B-0DFE

 Directory of C:\ReactOS\system32\drivers

10/27/2026  05:01 PM             1,012,297 F2FS.SYS
    1 File(s)        1,012,297 bytes
    0 Dir(s)     268,410,880 bytes free
```

It loaded and registered as before (`sc start f2fs` -> `STATE : 4 RUNNING` in both boots), and `objdump`
still finds exactly one `IoCompleteRequest` call, so the completion shape the fourth and fifth rounds
confirmed is the shape this round measured:

```
$ objdump -d -M intel F2FS.SYS | grep -c 'call.*IoCompleteRequest'
1
$ objdump -d -M intel F2FS.SYS | grep 'call.*IoCompleteRequest'
1001b0c7:	e8 78 45 07 00       	call   1008f644 <_IoCompleteRequest@8>
```

### The volume, and the two boots

One fresh volume, constructed exactly as the fifth round's so that the expected row counts are the same
numbers: `truncate -s 267386880`, `mkfs.f2fs -f -l VMVOL`, then the same six-file seed through
`sload.f2fs -f seed -t /` -- `hello.txt` (17 bytes, inline), `big.txt` (6400, the same payload), `seq.txt`
(6050, `bytes((i*37+11) & 0xFF)`), `notes.md` (10 bytes, deliberately **not** `.txt`), `sub/one.txt` (8)
and `sub/two.txt` (19).  Three `.txt` files in the root, two in `sub/`, one `.md`, one directory.  Placed
at LBA 2048 of a 256 MB MBR disk (type 0x83), whose partition table is `disk6.img`'s first sector byte for
byte.

The pristine control, before any boot:

```
$ f2fsnt check fs.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-pristine.img
Info: CKPT version = 6aa14ce3
Info: Checked valid nat_bits in checkpoint
Info: checkpoint state = 181 :  trimmed nat_bits unmount
... every [FSCK] line [Ok..] ...
Done: 0.005352 secs                                    # exit 0
```

`181` is the state `mkfs` + `sload` leaves behind, and `105` is what a mount by this driver is supposed to
make of it.  Two boots, one volume, both shut down with `system_powerdown` on the monitor:

| boot | what it did | log |
| --- | --- | --- |
| 1 | copy + `dir` of the driver, `sc start f2fs`, `dir D:\`, `dir D:\*.txt`, `VP10` (the probe that measured its own bug), `VP11`, CD swapped to `drv8.iso`, `VP10B`, `dir D:\` again, `dir D:\sub`, `dir D:\*.md` | `serial-boot1.log` |
| 2 | `sc start f2fs` on the volume boot 1's driver closed, `dir D:\`, `dir D:\*.nomatch`, `dir D:\*.txt`, `VP11`, `VP10B`, `dir D:\` | `serial-boot2.log` |

Neither log contains `*** Assertion failed`, `kdb:>` or `PANIC --` (`grep -ci` is 0 for all three in
both).  This round did not provoke either of the two guest-killing defects below: `GetFileAttributes` was
not called anywhere, and `dir D:\` -- the command that killed the console two rounds ago -- ran four times
across the two boots, first thing after the mount in both.

The second boot is not padding.  It is the same volume after the driver's own clean checkpoint, so it
answers a question boot 1 cannot: whether the directory path works on a volume that has already been
through this driver's mount-and-close rather than on a fresh `mkfs` image.  It does, and the checkpoint
version says the second volume is the one the second session produced (`6aa14ce3` -> `6aa14ce5` ->
`6aa14ce7`).

### (1) `dir D:\` still lists the volume -- works

The regression check that matters most, run first in both boots and again after everything else:

```
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

10/27/2026  04:58 PM        <DIR>          .
10/27/2026  04:58 PM        <DIR>          ..
10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM                10 notes.md
10/27/2026  04:32 PM             6,050 seq.txt
10/27/2026  04:32 PM        <DIR>          sub
               4 File(s)         12,477 bytes
               3 Dir(s)     239,075,328 bytes free
```

Seven rows, every size the host's own for the seed, the two directory entries, and the prompt back on the
next line with no assertion.  Boot 2 printed the same seven rows with the same sizes and the same free
figure on a volume the driver had already closed.  `dir D:\` listed the volume twice in each boot -- once
first, and once after everything else the boot ran -- so this is not one lucky ordering.

`12,477` is `6,400 + 17 + 10 + 6,050`, and `239,075,328` is exactly **58,368 x 4,096**: the free figure
is a whole number of 4 KiB clusters, which is the shape a block-count-based answer has.  The fifth round
recorded `239,075,320` for a volume built from the same seed, 8 bytes less and *not* a multiple of 4,096;
nothing in this round explains that difference or depends on it, and it is written down because two
readings of the same quantity that differ by 8 bytes are worth knowing about rather than smoothing over.

The driver's side of the same command is the change under test, seen from the other end:

```
f2fs.sys: cursor from=0 bytes=96 next=1 single=true      # "."
f2fs.sys: cursor from=1 bytes=656 next=7 single=false    # "..", then the five that follow
f2fs.sys: cursor from=7 bytes=0 next=7 single=false      # no more files
```

**Three queries for seven records**, where the fifth round measured eight for the same seven.  `656` is
`752 - 96`: the 96-byte `.` record went into the single-entry request `FindFirstFile` makes, and the
remaining six records came back in **one** 64 KiB call.  That is the new path running under `dir` itself,
not only under a probe -- and it is why the row count is the same while the query count fell.

**What this proves.**  `e709304` did not break `dir D:\`: the listing is complete, the sizes are right,
the free figure is a cluster-aligned block count, the enumeration terminates, and the console survives --
on a fresh volume and on one the driver had already checkpointed, with the same answer four times.  The
trace also shows the two flags being used as the caller set them (`single=true` then `single=false`), which
the fifth round never saw.

**What it does not prove.**  That a second *write* session survives, or anything about writes at all: this
round is read-only and `dir` on a volume with files created by this driver was the fifth round's subject,
not this one.  Nothing about a directory with enough entries that 64 KiB cannot hold them: this root's
whole listing is 752 bytes, so no enumeration has been paginated by size, and the only early stop in the
round is section 4's deliberate 220-byte buffer over the same seven entries.  And nothing about two
enumerations open on the same directory at once.

### (2) `dir D:\*.txt` filters -- works

The command that returned seven rows with `big.txt` twice in the fifth round now returns three rows, no
duplicate, and nothing that fails to match:

```
C:\Documents and Settings\Administrator>dir D:\*.txt

 Directory of D:\

10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM             6,050 seq.txt
               3 File(s)         12,467 bytes
               0 Dir(s)     239,075,328 bytes free
```

`6,400 + 17 + 6,050 = 12,467`, every name ends in `.txt`, `notes.md` is absent, `sub` is absent, and no
name appears twice.  No `.` and no `..`: they are matched against the pattern like any other name, and
`*.txt` matches neither -- which is the reason, and the driver's trace shows they were *filtered* rather
than merely left out by `dir`:

```
f2fs.sys: cursor from=0 bytes=112 next=1 single=true     # big.txt
f2fs.sys: cursor from=1 bytes=224 next=3 single=false    # hello.txt and seq.txt, in one call
f2fs.sys: cursor from=3 bytes=0 next=3 single=false      # no more files
```

Three records of 112 bytes each, 336 bytes in total, and the `.`/`..` records that would have been 96 and
104 never appear in the sequence at all.  Two more patterns confirm the filter is a filter and not a
lucky ordering: `dir D:\*.md` returns exactly one row (`10 notes.md`), and `dir D:\sub` returns `.`, `..`,
`one.txt` (8) and `two.txt` (19) with `2 File(s) 27 bytes`.

The off-by-two is gone in both of its halves.  The cursor is now an index into the **filtered** sequence
(`from=1` resumes at `hello.txt`, the second match, instead of at `..`, the second *entry*), and the
pattern survives the move (the second call had no pattern of its own and still returned matches), which
is the two defects the fifth round measured as one symptom.

**What this proves.**  `dir D:\*.txt` on a root with three matches returns three names, once each, and no
non-match -- the exact test the fifth round failed with seven rows and a duplicate.  `notes.md` and `sub`
being absent is the filter, not `dir`, because the driver returned three records where the directory has
seven.  A pattern whose match is not the first entry (`hello.txt` is the directory's fourth entry and the
second match) works, which is the case the old cursor arithmetic got wrong by more than one.

**What it does not prove.**  Nothing about a pattern whose matches are separated by many entries, or about
a directory large enough that the filtered list has to be paginated across the 64 KiB boundary.  Nothing
about case-insensitivity: every name here is already lower case, so `*.TXT` is unmeasured.  Nothing about
`RestartScan = TRUE` on a handle that has already been enumerated -- see section 4's first attempt, which
did exactly that by accident and which the driver obeyed.

### (3) `FindFirstFile`/`FindNextFile` walks every entry -- works, and a pattern that matches nothing returns the wrong code

Two separate walks, run twice (once per boot, byte for byte the same answer both times):

```
=== vp11 (FindFirstFile walks) ===
D:\*: n= . .. big.txt hello.txt notes.md seq.txt sub total=7 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
D:\*.txt: n=big.txt hello.txt seq.txt total=3 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
D:\sub\*: n= . .. one.txt two.txt total=4 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
D:\*.nomatch: FindFirst err=18 (2=ERROR_FILE_NOT_FOUND)
D:\sub\*.txt: n=one.txt two.txt total=2 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
=== done ===
```

The two walks the check asks for are `D:\*` with **7** names and `D:\*.txt` with **3**, in the order the
directory holds them, each ending at `ERROR_NO_MORE_FILES` (18), and `dups=0` on every walk -- counted,
not eyeballed, by comparing each name against the ones already seen.  `D:\sub\*` is 4 and `D:\sub\*.txt`
is 2, so a subdirectory filters the same way.  The `n=` prefix is printed before the names and the count
is the `total=`; that is the probe's formatting, not a missing name.

The third part of the check is the one that does not hold as written.  `FindFirstFileA("D:\*.nomatch")`
returns `INVALID_HANDLE_VALUE` and `GetLastError()` is **18** (`ERROR_NO_MORE_FILES`), not 2
(`ERROR_FILE_NOT_FOUND`).  It does not loop -- one call, one error, return -- so the dangerous half of the
requirement is met.  The wrong half is the code, and it is the driver's, not `kernel32`'s: the trace shows
the call arriving, the directory being read (7 entries), the filter matching none of them, and the driver
answering with zero records, which is the branch `read_directory` maps to `STATUS_NO_MORE_FILES`:

```
f2fs.sys: rd: entries=7
f2fs.sys: cursor from=0 bytes=0 next=0 single=false
```

`0x80000006` is what the probe printed as `st=80000006` and what `kernel32` turned into 18.  The
reference implementation answers a different status, and the difference is exactly the one this round's
check names -- ReactOS's own fastfat, `drivers/filesystems/fastfat/dirctrl.c:794-810`:

```c
            if (!Dirent) {
                ...
                if (NextEntry == 0) {
                    UpdateCcb = FALSE;
                    if (InitialQuery) {
                        Status = STATUS_NO_SUCH_FILE;
                    } else {
                        Status = STATUS_NO_MORE_FILES;
                    }
                }
                try_return( Status );
            }
```

`InitialQuery` is the first query on the handle (or a restart -- `dirctrl.c:366`, `:384`), so the
reference says: **an initial query that matched nothing is `STATUS_NO_SUCH_FILE`** (`0xC0000034`, which
`kernel32` maps to `ERROR_FILE_NOT_FOUND`), and only a *continuation* that runs dry is
`STATUS_NO_MORE_FILES`.  This driver answers both with `STATUS_NO_MORE_FILES`, because `read_directory`
decides "empty" from the record list alone and cannot tell the two apart.

**This is not a regression**: the fifth round's transcript has the same status for a pattern matching
nothing (`q[7] D:\ ""txt" single=0 st=80000006 info=0 recs=0`), two rounds of code before this one -- and
that round's prose called `0x80000006` `STATUS_NO_SUCH_FILE`, which it is not.  What is new is that this
round's check names the expected code, and the expectation is not met: the driver does what the fifth
round's prose said it did, and not what the reference does.

What the user sees is right anyway, which is why this is a paper-cut and not a defect that hurts: on the
console, in boot 2,

```
C:\Documents and Settings\Administrator>dir D:\*.nomatch

 Directory of D:\

File not found
```

`dir` prints "File not found", so ReactOS's `cmd` treats the answer it got as "nothing matched" even
though the API code is `ERROR_NO_MORE_FILES`.  Which of the two it keys on is ReactOS's business and was
not measured; what was measured is that the code `FindFirstFileA` reports is 18, twice, on two boots.

**What this proves.**  `FindFirstFile`/`FindNextFile` walks every entry of `D:\*` and `D:\*.txt` to
`ERROR_NO_MORE_FILES` with the right counts and no duplicate -- the fifth round's `D:\*.txt` line, which
said `n=7`, now says `n=3`.  It also proves the enumeration *terminates*: seven names then 18, not a loop.
And it proves the no-match case terminates in one call with a status, which is the property the check was
written to protect.

**What it does not prove.**  That the no-match status is the documented one -- it is not, above.  Nothing
about `FindFirstFileEx` or the `FIND_FIRST_EX_LARGE_FETCH` flag, which ReactOS 0.4.16 may not implement,
and nothing about a pattern that matches only directories.  The `dir D:\*.nomatch` console line is boot
2's, and the API measurement is both boots'; no *other* consumer of the wrong status was looked for.

### (4) more than one record per request -- works, and the number is seven

This is the path `e709304` opened.  The driver had returned more than one record before -- two rounds ago
it returned the *whole* directory to every caller, which is what ReactOS's `NextEntryOffset == 0`
assertion killed the console over -- and since `16c8425` it had returned exactly one, because the byte it
read for `ReturnSingleEntry` was a per-boot address that happened to be nonzero in all 66 queries of the
fifth round's first boot.  So no version of this driver has ever returned *the number the caller asked
for*.  With the flag read from `IO_STACK_LOCATION.Flags` byte 2 it must, and this is what a 64 KiB buffer
with `ReturnSingleEntry = FALSE` gets, twice, on two boots:

```
=== vp10b (records per request, RestartScan only on call 1) ===
A D:\ "*" len=65536 single=0
   #1 st=00000000 info=752 recs=7 chain=ok: . .. big.txt hello.txt notes.md seq.txt sub
   calls=2 total=7 per=7,0 last_st=80000006 chain=ok
B D:\ "*.txt" len=65536 single=0
   #1 st=00000000 info=336 recs=3 chain=ok: big.txt hello.txt seq.txt
   calls=2 total=3 per=3,0 last_st=80000006 chain=ok
C D:\ "*" len=65536 single=1
   #1 st=00000000 info=96 recs=1 chain=ok: .
   calls=8 total=7 per=1,1,1,1,1,1,1,0 last_st=80000006 chain=ok
D D:\ "*" len=220 single=0
   #1 st=00000000 info=200 recs=2 chain=ok: . ..
   calls=6 total=7 per=2,1,1,1,1,2,0 last_st=80000006 chain=ok
E D:\sub "*" len=65536 single=0
   #1 st=00000000 info=424 recs=4 chain=ok: . .. one.txt two.txt
   calls=2 total=4 per=4,0 last_st=80000006 chain=ok
F D:\ "*.nomatch" len=65536 single=0
   #1 st=80000006 info=0 recs=0 chain=ok
   calls=1 total=0 per=0 last_st=80000006 chain=ok
G D:\ "<null>" len=65536 single=0
   #1 st=80000006 info=0 recs=0 chain=ok
   calls=1 total=0 per=0 last_st=80000006 chain=ok
=== done ===
```

**A is the number: 7.**  One `NtQueryDirectoryFile` with a 64 KiB buffer and `ReturnSingleEntry` clear
returns seven records in one call, `info=752`, `chain=ok`, and the second call returns
`STATUS_NO_MORE_FILES` -- so the chain inside the buffer terminates on a zero `NextEntryOffset` and the
enumeration terminates on an empty one.  `752` is the arithmetic and not just the driver's claim: the
seven records are `96 + 104 + 112 + 112 + 112 + 112 + 104`, `align8(94 + 2 x name_length)` each, and the
sum matches the byte count the caller was given.  No name appears twice: `. .. big.txt hello.txt notes.md
seq.txt sub`.  (The first line wraps mid-name on the console -- `seq.` then `txt` -- because it is longer
than the console's 80 columns.)

**C is the same measurement from the other side**: the same 64 KiB buffer with `ReturnSingleEntry` set
returns one record per call -- `.`, then `..`, then the five -- eight calls to walk seven entries.  That
is `FindFirstFile`'s protocol still honoured, and it is why the two flags cannot be confused: the caller
varied one of them, inside one boot, on the same directory, and the answer changed.

**D is the buffer bound**, and it is exact: a 220-byte buffer takes `.` and `..` in the first call
(`96 + 104 = 200`), then the following calls take one 112-byte record each (`112 + 112 = 224 > 220`),
then at `from=5` take the last two at once (`seq.txt` 112 and `sub` 104 are `216 <= 220`), and then stop.
Seven records in six calls, no record split, no record lost, no status other than success until the end.
The cursor advances by what was *written*, not by what was considered, so a record that did not fit is the
first thing the next call returns rather than being skipped.

**B and E** are the same shape for a filter and a subdirectory: three records in one call
(`info=336`), four in one call (`info=424`).  **F** is the no-match status of section 3 seen from the
other API, and **G** is a caller passing `FileName = NULL` on its first call, which NT defines as "no
filter" -- the driver reads the empty slot as an **empty pattern**, which matches nothing, so the caller
gets an empty listing with `STATUS_NO_MORE_FILES`.  `dir` never makes a *first* call with no name -- it
always sends a pattern, legacy codes or otherwise -- so nothing user-visible depends on it; it is a second
small mismatch, recorded rather than fixed in a round that is not supposed to change code.

The driver's trace across the same seven scenarios is the same story with the flags visible:

```
f2fs.sys: cursor from=0 bytes=752 next=7 single=false    # A: seven records in one request
f2fs.sys: cursor from=7 bytes=0 next=7 single=false
f2fs.sys: cursor from=0 bytes=96 next=1 single=true      # C: one per request, as asked
f2fs.sys: cursor from=1 bytes=104 next=2 single=true
f2fs.sys: cursor from=2 bytes=112 next=3 single=true
...
f2fs.sys: cursor from=6 bytes=104 next=7 single=true
f2fs.sys: cursor from=7 bytes=0 next=7 single=true
f2fs.sys: cursor from=0 bytes=200 next=2 single=false    # D: the 220-byte buffer
f2fs.sys: cursor from=2 bytes=112 next=3 single=false
f2fs.sys: cursor from=5 bytes=216 next=7 single=false
f2fs.sys: cursor from=7 bytes=0 next=7 single=false
```

#### The first probe measured its own bug, and that turned out to be evidence too

The first version of this probe (`VP10.EXE`) passed `RestartScan = TRUE` on **every** call, not only the
first.  Its output looked like a regression -- every continuation returned `bytes=0 recs=0` -- and the
trace said why in one line per call:

```
f2fs.sys: cursor from=0 bytes=0 next=0 single=false      # after a call that had returned seven
```

`from=0` after a call whose `next=` was 7 is the cursor being reset, and the only thing that resets it is
`SL_RESTART_SCAN`.  The probe was asking for a restart and the driver was obeying, which is the probe's
defect, not the driver's; `VP10B` passes `TRUE` once and `FALSE` afterwards and gets the listing.  Two
things are worth keeping from it:

* a measurement that does not check what it asked for is not a measurement -- this one would have been
  read as "the fix broke the continuation" if the trace had not been consulted;
* it is independent evidence that the **other** bit of the same byte is read correctly.  `SL_RESTART_SCAN`
  is `0x01`, next to `SL_RETURN_SINGLE_ENTRY`'s `0x02`, and a driver that honours a restart request is
  reading that byte.  Eleven calls, every one with the flag set, printed `from=0`; the same probe with it
  clear advanced `0 -> 7`.  Both bits, both answers, in one boot.

The per-boot address the fifth round recorded at `Parameters.QueryDirectory.ReturnSingleEntry`
(`0xb18dec88`, `0xb18e4858`) also cannot track a caller, and this round's `single=` column does: 60
queries in boot 1 split **40 false / 20 true**, 45 in boot 2 split **28 false / 17 true**, against 66/66
`true` in the fifth round's first boot and 10/10 in its second.  The `false` ones are the probes and the
continuations of `dir`; the `true` ones are `FindFirstFile`'s first asks.  The flag column is now a fact
about the caller.

**What this proves.**  The byte is the caller's flags: a query with `ReturnSingleEntry` clear returns
**seven** records in one 64 KiB request where every query since `16c8425` returned one, a query with it
set returns one, and the count follows the buffer when the buffer is 220 bytes.  Both bits of
`IO_STACK_LOCATION.Flags` byte 2 are read -- `0x02` from the record counts, `0x01` from the accidental
restart experiment -- and the `single=` column varies with the caller in two boots where it could not
vary at all before.

**What it does not prove.**  Nothing about a directory whose listing exceeds the buffer: this root is 752
bytes and the smallest buffer tried (220) still held two records, so the "stop in the middle of a page
and resume" edge is exercised at one size only, on one directory.  Nothing about `ReturnSingleEntry` on a
request that goes pending, or about asynchronous `NtQueryDirectoryFile` -- every query in this round
completes synchronously, and `should_complete`'s two branches are as unexercised as they were.  Nothing
about a `UNICODE_STRING` caller buffer that is unaligned or unmapped -- section (4) of the fifth round's
residual risk stands unchanged.  And nothing about Windows: the flags' position is quoted from ReactOS's
headers and ReactOS's own fastfat, and only ReactOS's I/O manager was measured.

### (5) the volume comes out clean -- works

After each boot the partition was extracted with the documented `dd` and checked on the host.  `f2fsnt
check` first, on both:

```
$ f2fsnt check vol-after-read.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ f2fsnt check vol-after-read2.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found
```

then `fsck.f2fs -f` on a copy of each, against the pristine control above:

```
$ fsck.f2fs -f fsck-after-read2.img
Info: CKPT version = 6aa14ce7
Info: checkpoint state = 105 :  trimmed compacted_summary unmount

[FSCK] Max image size: 20 MB, Free space: 234 MB
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xe]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x8]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x8]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x8]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.005352 secs                                    # exit 0
```

Every line is `[Ok..]`, the state is **105** in both, there is **no `nat_bits` line** (the pristine control
has one, and state `181`), there is no `[ASSERT]` of any kind and no `has wrong ext`.  The checkpoint
version moves `6aa14ce3` (pristine) -> `6aa14ce5` (after boot 1) -> `6aa14ce7` (after boot 2), so the two
volumes checked are the ones the two sessions produced, and the second mount did not disturb the state the
first one left.

**What this proves.**  A read-only session -- a mount, 60 directory queries, three program runs and a
clean shutdown -- leaves a volume both checkers accept, with `state 105`, no `nat_bits` claim and every
`[FSCK]` line `[Ok..]`, and a second mount of that volume leaves it in the same state.  The directory
work in this round wrote nothing it should not have.

**What it does not prove.**  Anything about writes: no file was created, overwritten or deleted in this
round, so the write path is exactly as the fifth round left it -- confirmed clean then, unexercised now.
Nothing about a *dirty* shutdown, and nothing about what `fsck.f2fs` would say if the driver had been
killed mid-enumeration.

### What this round proves

* **`dir D:\` did not regress.**  Seven rows with the seed's own sizes, `4 File(s) 12,477 bytes`,
  `3 Dir(s) 239,075,328 bytes free`, the prompt back without an assertion -- four times across two boots,
  the last two on a volume the driver had already checkpointed.  The enumeration is three queries where
  the fifth round's was eight, because six records now come back in one call.
* **`dir D:\*.txt` filters.**  Three rows, each once, `12,467 bytes`, no `notes.md`, no `sub`, no `.`/`..`
  -- where the previous round's same command, on the same three matches, returned seven rows with a
  duplicate.  `dir D:\*.md` returns one row and `dir D:\sub` returns its two files, so the filter is
  following the pattern.
* **The walks reach every entry.**  `FindFirstFileA`/`FindNextFileA` on `D:\*` gives 7 names and on
  `D:\*.txt` gives 3, in order, `dups=0`, each ending at `ERROR_NO_MORE_FILES`, twice on two boots.
* **One request returns seven records.**  A 64 KiB `NtQueryDirectoryFile` with `ReturnSingleEntry` clear
  returns **7** records, `info=752`, `chain=ok`, then `STATUS_NO_MORE_FILES` on the next call; with the
  flag set it returns one per call; a 220-byte buffer returns two then one at a time and never splits a
  record.  The `single=` column follows the caller -- 40 false / 20 true in boot 1, 28 / 17 in boot 2,
  against 66/66 `true` in the fifth round's first boot -- and both bits of the flags byte are read, `0x01`
  proved by an accidental restart experiment.
* **The volume is clean.**  `f2fsnt check` reports no problems and `fsck.f2fs -f` exits 0 with `state
  105`, no `nat_bits` line, every `[FSCK]` line `[Ok..]`, no `[ASSERT]` and no `wrong ext`, after each of
  the two boots.
* **Two mismatches with the documented contract remain, and both are older than this round.**
  `FindFirstFileA` on a pattern that matches nothing reports `ERROR_NO_MORE_FILES` (18) where the check
  asks for `ERROR_FILE_NOT_FOUND` (2), because the driver answers an empty record list with
  `STATUS_NO_MORE_FILES` regardless of whether the *pattern* or the *cursor* emptied it; and a first query
  with `FileName = NULL`, which NT defines as "no filter", is read as an empty pattern and returns an
  empty listing.  Neither loops, neither is reachable from `dir`, and neither was introduced here.

### What it does not prove

* That a **directory larger than one page** works: no listing in this round is bigger than 752 bytes, and
  the smallest buffer tried (220) still held two records, so "fill the buffer, stop on a record boundary,
  resume from there" is measured at one size and one directory only;
* that a **second write session** survives, or anything about writes: this round is read-only, and every
  file on the volume was put there by `sload.f2fs`;
* anything about **asynchronous** or pending directory queries, or about two enumerations open on one
  directory, or about `RestartScan = TRUE` on purpose (only by accident, and honoured);
* anything about **case-insensitive** matching -- every name here is lower case, so `*.TXT` is unmeasured;
* that the **no-match status** is right, or the **`FileName = NULL`** case: both are measured and both
  disagree with the contract, above;
* anything about **Windows**: the flags' offset is ReactOS's, quoted from its own headers and its own
  fastfat, and only ReactOS's I/O manager was measured;
* that the fifth round's **`ReturnSingleEntry` residual risk is gone**: the read is now correct, but the
  pattern read next to it still trusts a caller pointer that `plausible()` only proves non-null and
  aligned, not mapped.

### Where the next person should start

**The no-match status, in `read_directory`.**  It currently decides "empty" from the record list alone,
so "the cursor reached the end" and "the pattern matched nothing" are the same answer.  The reference
splits them on one bit -- `InitialQuery` (`fastfat/dirctrl.c:794-810`) -- and the same bit is already in
this driver's hands: an initial query is `from == 0` (or `SL_RESTART_SCAN`, which resets it), so an empty
result on an initial query is `STATUS_NO_SUCH_FILE`, and an empty result after one is
`STATUS_NO_MORE_FILES`.  The measurement that says it worked is `FindFirstFileA("D:\*.nomatch")`
returning 2 instead of 18, with `dir D:\` still listing seven and `dir D:\*.txt` still three -- and it
needs a unit test, because this is the second time a status the guest is the authority for was written
from reasoning rather than measured.

**Then `FileName = NULL`.**  `query_directory_pattern` returns the *address of the slot*, so a null slot
and an empty string are the same input to the driver today.  ReactOS passes NULL when the caller has no
name; reading the slot's three zero words as "no filter" would make the first call of an unfiltered
enumeration return the directory, which is what NT promises.  It is not reachable from `dir` or
`FindFirstFile`, so it is a small correctness point rather than a blocker.

**Then the page boundary.**  The one thing this round's buffer sizes deliberately did not reach is a
listing that does not fit: the root is 752 bytes, so `place` has never stopped mid-page on a real
enumeration and the resume from that point is measured only through the 220-byte probe.  A directory with
a few hundred entries would settle it, and it is the case where a cursor that advances by records written
and a cursor that advances by entries considered would disagree again.

### Artifacts

All under `/var/tmp/vm-work7/`, this round's own directory; `/var/tmp/vm-work3/` through `vm-work6/`
were read and not written, and that directory's `README.md` indexes everything with a `sha256`.
`disk7.img` is the 256 MB MBR disk, and each `vol-*.img` is its partition extracted with
`dd bs=512 skip=2048 count=522240` (`conv=sparse`, which changes only the host representation -- the
filesystem is at 100 %).

* the image: `F2FS.SYS` (`5baf6c5a...`, `7adb6ec`, 1,012,297 bytes), with `build-driver.log`,
  `build-commit.txt`, `build-crates-status.txt` (empty), `objdump-image.txt` (the one call site);
* the volume states: `fs.img` (`08499d9d...`, pristine), `vol-after-read.img` (`83c029d2...`, after
  boot 1) and `vol-after-read2.img` (`61c24c76...`, after boot 2), plus `disk7.img` (`d9b88636...`);
* every verdict: `host-check-pristine.txt`, `host-check-after-read.txt`, `host-check-after-read2.txt`,
  `fsck-pristine.txt`, `fsck-after-read.txt`, `fsck-after-read2.txt`;
* the guest traces, one per boot: `serial-boot1.log` (`90794368...`, 60 directory queries) and
  `serial-boot2.log` (`49b97dc8...`, 45);
* the probes, all scratch and none of it repo code: `VP11.EXE`/`vp11.c` (the walks),
  `VP10B.EXE`/`vp10b.c` (the seven query scenarios) and `VP10.EXE`/`vp10.c` (the first attempt, kept for
  what it shows about `SL_RESTART_SCAN`), plus `drive7.py` (the monitor driver, keyboard only) and
  `seed/`;
* the data CDs: `drv7.iso` (image + `VP10` + `VP11`), `drv8.iso` (+ `VP10B`), `drv9.iso` (boot 2's);
* the screenshots quoted: `boot1-cmd.png`, `boot1-cdlist.png`, `boot1-copy2.png` (the guest's
  1,012,297), `boot1-scstart.png`, `boot1-dir.png`, `boot1-dirtxt.png`, `boot1-dirs-more.png`,
  `boot1-vp11.png`, `boot1-vp10.png`, `boot1-vp10b.png`, `boot2-cmd.png`,
  `boot2-dir.png`, `boot2-dirfilter.png`, `boot2-vp11.png`, `boot2-vp10b.png`, `boot2-dir-last.png`, and
  the 2x crops the quotes were read from (`crop-boot1-dir.png`, `crop-boot1-dirtxt.png`,
  `crop-boot1-vp10b.png`, `crop-boot1-vp11.png`, `crop-boot2-nomatch.png`, `crop-boot2-vp10b.png`).

## 2026-10-28, the seventh round: an empty first query is `ERROR_FILE_NOT_FOUND`, and the split's other half still says 18

`7eacca4` split the two answers an empty directory query can give, on the reference's own rule
(ReactOS fastfat, `drivers/filesystems/fatfat/dirctrl.c:797-815`): nothing to return on the **initial**
query is `STATUS_NO_SUCH_FILE`, nothing left after it is `STATUS_NO_MORE_FILES`.  Before it both were
`STATUS_NO_MORE_FILES`, so `FindFirstFileA("D:\*.nomatch")` reported 18 (`ERROR_NO_MORE_FILES`) where
Win32 wants 2 (`ERROR_FILE_NOT_FOUND`).  This round is one boot and one question: does the API now
report **2**, without looping, and does the directory path it shares still behave?  It does, and both
halves of the split are visible in the same boot -- the initial empty query answers 2, and a walk that
runs dry still ends at 18.

The round is one boot on a fresh volume and read-only.  Nothing was changed in the repository except
this file, no git command that writes was run, and every artefact is indexed with a `sha256` in
`/var/tmp/vm-work8/README.md`.

### The image

Built from **`91e4bd3`** with the documented command, with `git status --porcelain -- crates/ scripts/
tools/` empty at build time (`build-crates-status.txt` is an empty file), so the image is committed
code:

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 1012297 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 7c6c21f4e06c6480877cd774a2ec6812946860ba7bf819b08bf3b2fbc2240a47`, **1,012,297 bytes**.  The
commit under test is `7eacca4`; the image also contains `27fd6e8` ("a null `FileName` means no filter"),
which landed while this round was being set up and which this boot did **not** exercise.  The build was
run twice -- once while the worktree held exactly the bytes that became `27fd6e8`, and again after
`HEAD` settled with a clean tree -- and the two images are the same `sha256`, which is why this is
described as HEAD's code rather than a working-tree snapshot.  The tree went on moving while the round
ran, again by documentation only: `HEAD` was `5a9e88e` when this section was written, and
`git diff --stat 91e4bd3..5a9e88e -- crates/ scripts/ tools/` is empty.

The image went to the guest by copying it off a data CD over `C:\ReactOS\system32\drivers\F2FS.SYS`
with `copy /y` (the sixth round lost a command to the overwrite prompt), and the guest's own `dir`
reports the build's byte count:

```
C:\Documents and Settings\Administrator>copy /y E:\F2FS.SYS C:\ReactOS\system32\drivers\F2FS.SYS
        1 file(s) copied.

C:\Documents and Settings\Administrator>dir C:\ReactOS\system32\drivers\F2FS.SYS

 Directory of C:\ReactOS\system32\drivers

10/27/2026  05:20 PM             1,012,297 F2FS.SYS
    1 File(s)        1,012,297 bytes
    0 Dir(s)     268,410,880 bytes free
```

`sc start f2fs` -> `TYPE : 2 FILE_SYSTEM_DRIVER`, `STATE : 4 RUNNING`; the serial log's `registered as
a filesystem; majors=17 handlers=15` is the same shape the sixth round measured.

### The volume, and the one boot

One fresh volume, constructed exactly as the fifth and sixth rounds' so the expected counts are the
same numbers: `truncate -s 267386880`, `mkfs.f2fs -f -l VMVOL`, then the same six-file seed through
`sload.f2fs -f seed -t /` -- `hello.txt` (17 bytes, inline), `big.txt` (6400), `seq.txt` (6050),
`notes.md` (10 bytes, deliberately **not** `.txt`), `sub/one.txt` (8) and `sub/two.txt` (19).  Three
`.txt` files in the root, one `.md`, one directory.  Placed at LBA 2048 of a 256 MB MBR disk whose
partition table is `disk7.img`'s first sector byte for byte.

The pristine control, before the boot:

```
$ f2fsnt check fs.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-pristine.img
Info: CKPT version = 21d87ebb
Info: Checked valid nat_bits in checkpoint
Info: checkpoint state = 181 :  trimmed nat_bits unmount
... every [FSCK] line [Ok..] ...
Done: 0.013985 secs                                    # exit 0
```

One boot, shut down with `system_powerdown` on the monitor: `copy /y` + `dir` of the driver,
`sc start f2fs`, then the four checks -- `dir D:\`, `dir D:\*.txt`, and `E:\VP12.EXE`, the probe that
carries both API measurements -- followed by `dir D:\*.nomatch` (the console view of check 1) and
`dir D:\` again (the listing after everything).  The log contains no `*** Assertion failed`, no
`kdb:>` and no `PANIC --` (`grep -ci` is 0 for each), and `GetFileAttributes` was not called.  The
shutdown is clean -- `f2fs.sys: clean shutdown; volume marked clean`, then `Entering sleep state S5`,
QEMU exiting about 3 s later -- and its report names 15 processes, `cmd.exe` among them and no probe.

### (1) `FindFirstFileA("D:\*.nomatch")` reports 2 -- works, and returns

The number this round exists for, measured **three times in one boot** so that "it does not loop" is
three returns rather than an argument:

```
C:\Documents and Settings\Administrator>E:\VP12.EXE
=== vp12 (no-match status, then the two required walks) ===
nomatch call 1: returned recs=0 err=2 (want 2=ERROR_FILE_NOT_FOUND)
nomatch call 2: returned recs=0 err=2 (want 2=ERROR_FILE_NOT_FOUND)
nomatch call 3: returned recs=0 err=2 (want 2=ERROR_FILE_NOT_FOUND)
D:\*: n= . .. big.txt hello.txt notes.md seq.txt sub total=7 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
D:\*.txt: n=big.txt hello.txt seq.txt total=3 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
=== done ===
```

`err=2` is `ERROR_FILE_NOT_FOUND`, and the `returned recs=0` with no `handle` means the call answered
`INVALID_HANDLE_VALUE` immediately each time -- the prompt was back when the probe finished.  The
driver's trace for one of the three calls is the same shape the sixth round recorded for the bug, with
the same empty result and the same `from=0`:

```
f2fs.sys: rd: entries=7
f2fs.sys: rd: placing
f2fs.sys: rd: placed
f2fs.sys: cursor from=0 bytes=0 next=0 single=true
f2fs.sys: qdir: finishing
```

The boot has **four** of those `cursor from=0 bytes=0` lines -- the probe's three plus `dir
D:\*.nomatch`'s own `FindFirstFile` -- out of 19 `dirctl: entered` queries (9 `single=true`, 10
`single=false`).  The sixth round's transcript for the same query, on a volume built from the same
seed, ended in `recs=0` with `err=18`; that is the control, and only the status changed.  The console
view still says what it said:

```
C:\Documents and Settings\Administrator>dir D:\*.nomatch

 Directory of D:\

File not found
```

**What this proves.**  An initial directory query that returns no entry now reaches Win32 as
`ERROR_FILE_NOT_FOUND` (2), not `ERROR_NO_MORE_FILES` (18): three separate `FindFirstFileA` calls on
the same non-matching pattern each returned immediately with `recs=0 err=2`, and the trace shows the
call arriving, the directory being read (7 entries), the filter matching none, and the query
answering an empty initial listing.  **What it does not prove.**  Anything about `FindFirstFileEx` or
`FIND_FIRST_EX_LARGE_FETCH`, about a pattern that matches only directories, or about case-insensitive
matching -- and it does not by itself separate "the driver's new status" from "some other producer of
2" except through the sixth round's identical measurement under the old image, which answered 18.

### (2) `FindFirstFileA("D:\*")` walks 7 entries to 18, no duplicates -- works

The second half of the split, in the same boot and from the same probe:

```
D:\*: n= . .. big.txt hello.txt notes.md seq.txt sub total=7 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
```

Seven names, in directory order, `.` and `..` included, `dups=0` counted by comparing each name against
the ones already seen, and `last_err=18` because the seventh `FindNextFileA` ran past the end -- that
is a **continuation** that runs dry, and it still answers `STATUS_NO_MORE_FILES`.  So the two empty
cases are distinguishable in one boot: 2 from the first query of a pattern that matches nothing, 18
from the query after the last record of one that did.  `D:\*.txt` gives 3 with `dups=0` and `last_err=18`
on the same run, so a *filtered* walk also ends at 18.

**What this proves.**  The enumeration still reaches every entry and terminates, and the continuation
branch of the split still returns 18 -- the fix did not collapse the other half into 2.  **What it does
not prove.**  Nothing about a listing larger than one buffer, about `RestartScan = TRUE` on purpose, or
about two enumerations open on one directory at once; every walk here fits in one 64 KiB buffer.

### (3) `dir D:\` still lists the volume -- works, twice

The regression check that matters most, run first thing after the mount and again after everything
else:

```
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

10/27/2026  05:19 PM        <DIR>          .
10/27/2026  05:19 PM        <DIR>          ..
10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM                10 notes.md
10/27/2026  04:32 PM             6,050 seq.txt
10/27/2026  04:32 PM        <DIR>          sub
               4 File(s)         12,477 bytes
               3 Dir(s)     239,075,328 bytes free
```

Seven rows, every size the seed's own, `12,477` is `6,400 + 17 + 10 + 6,050`, the free figure is
**58,368 x 4,096**, and the prompt is back on the next line with no assertion -- both times, and the
second one is quoted in `dir-root-last.png` with the same seven rows and the same free figure after
the probe and the no-match query had run.

**What this proves.**  The change did not disturb the listing: neither the empty-status split nor the
probe that exercised it left the directory path in a state that fails to enumerate, and `dir` -- the
command ReactOS's `NextEntryOffset` assertion once killed -- is safe before and after.  **What it does
not prove.**  Anything about writes, or about a volume the driver had mounted before: this boot starts
from a fresh `mkfs` + `sload` image (state 181), where the sixth round's second boot is the re-mount
datum.

### (4) `dir D:\*.txt` returns exactly 3 rows -- works

```
C:\Documents and Settings\Administrator>dir D:\*.txt

 Directory of D:\

10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM             6,050 seq.txt
               3 File(s)         12,467 bytes
               0 Dir(s)     239,075,328 bytes free
```

Three rows, `6,400 + 17 + 6,050 = 12,467`, every name ends in `.txt`, `notes.md` and `sub` are
absent, no name appears twice, and no `.` or `..` -- the same three the sixth round measured.

**What this proves.**  The filter still filters on this image, so the status split did not disturb the
cursor being a position in the **filtered** sequence.  **What it does not prove.**  Nothing about a
pattern whose matches are separated by many entries or one large enough that the filtered list has to
be paginated, and nothing about case-insensitivity -- every name here is lower case.

### (5) the volume comes out clean -- works

After the clean shutdown the partition was extracted with the documented `dd` and checked on the host:

```
$ f2fsnt check vol-after-boot.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-after-boot.img
Info: CKPT version = 21d87ebd
Info: checkpoint state = 105 :  trimmed compacted_summary unmount

[FSCK] Max image size: 20 MB, Free space: 234 MB
[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xe]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x8]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x8]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x8]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.008336 secs                                    # exit 0
```

State **105**, no `nat_bits` line (the pristine control has one, with state 181), all ten `[FSCK]`
lines `[Ok..]`, no `[ASSERT]` and no `has wrong ext`.  The checkpoint version moved `21d87ebb`
(pristine) -> `21d87ebd` (after the boot), so the volume checked is the one this session produced.

**What this proves.**  A read-only session that mounted the volume, ran 19 directory queries and a
probe and shut down cleanly leaves a volume both checkers accept.  **What it does not prove.**
Anything about writes, or about a dirty shutdown: no file was created, overwritten or deleted, and
the driver was not killed mid-enumeration.

### What this round proves, and what it does not

* **The no-match status is right.**  `FindFirstFileA("D:\*.nomatch")` reports `GetLastError() == 2`
  (`ERROR_FILE_NOT_FOUND`) -- three times, each returning immediately -- where the sixth round's
  identical query under the previous image reported 18, and the trace is the same `rd: entries=7` /
  `cursor from=0 bytes=0` the bug produced.
* **The other half of the split is intact.**  `FindFirstFileA` on `D:\*` walks 7 names to
  `ERROR_NO_MORE_FILES` (18) with `dups=0`, and `D:\*.txt` walks 3 the same way.  An **initial** empty
  query answers 2 and a **continuation** past the end answers 18, in the same boot -- which is the
  distinction `7eacca4` was written to make, measured in both directions.
* **Nothing else in the directory path moved.**  `dir D:\` lists 7 rows with `4 File(s) 12,477 bytes`
  and `239,075,328 bytes free` before and after the probe, with no assertion; `dir D:\*.txt` returns
  exactly the three matches, once each.
* **The volume is clean.**  `f2fsnt check` reports no problems and `fsck.f2fs -f` exits 0 with state
  105, no `nat_bits` line, every `[FSCK]` line `[Ok..]`, no `[ASSERT]` and no `wrong ext`.

It does **not** prove:

* anything about the `FileName = NULL` case: `27fd6e8` is in this image, but the round is
  single-question and the `NULL` scenario was not run, so that fix is still owed a boot;
* anything about **writes**: no file was created, overwritten or deleted, so the write path is
  where the fifth round left it;
* anything about a directory **larger than one buffer**, about `RestartScan = TRUE` on purpose, about
  asynchronous or pending directory queries, or about two enumerations on one directory at once;
* anything about **case-insensitive** matching -- every name on this volume is lower case;
* anything about **Windows**: only ReactOS's I/O manager and `kernel32` were measured, and the mapping
  from the driver's new `STATUS_NO_SUCH_FILE` to `ERROR_FILE_NOT_FOUND` is ReactOS's, not verified
  against Windows.

### Artifacts

All under `/var/tmp/vm-work8/`, this round's own directory; `/var/tmp/vm-work3/` through `vm-work7/`
were read and not written.  `disk8.img` is the 256 MB MBR disk, and `vol-after-boot.img` is its
partition extracted with `dd bs=512 skip=2048 count=522240`.

* the image: `F2FS.SYS` (`7c6c21f4...`, `91e4bd3`, 1,012,297 bytes), with `build-driver.log`,
  `build-commit.txt`, `build-crates-status.txt` (empty);
* the volume states: `fs.img` (`edc6927f...`, pristine), `disk8.img` (`66343139...`),
  `vol-after-boot.img` (`ec21ff8a...`), the boot's system overlay `reactos8.qcow2` (`76687bba...`);
* every verdict: `host-check-pristine.txt`, `host-check-after-boot.txt`, `fsck-pristine.txt`,
  `fsck-after-boot.txt`, `mkfs.txt`, `sload.txt`;
* the guest trace: `serial-boot1.log` (`85a7978c...`, 979 lines, 19 directory queries);
* the probe, scratch and not repo code: `VP12.EXE`/`vp12.c` (the three no-match calls and the two
  walks), plus `drive8.py` (the monitor driver, keyboard only) and `seed/`;
* the data CD: `drv10.iso` (image + `VP12.EXE`);
* the screenshots quoted: `t25.png`, `run.png`, `cmd.png`, `copy.png`, `dir-driver.png`,
  `scstart.png`, `dir-root.png`, `dir-txt.png`, `vp12.png`, `dir-nomatch.png`, `dir-root-last.png`,
  and the 2x crops the quotes were read from (`crop-dir-root.png`, `crop-dir-txt.png`,
  `crop-vp12.png`, `crop-dir-nomatch.png`, `crop-dir-root-last.png`).


## 2026-10-28, the eighth round: a null `FileName` is reachable, and it lists the directory in one call

`27fd6e8` made a **first** directory query with `FileName = NULL` mean "no filter".  Before it the
zeroed parameter slot read as a zero-length embedded `UNICODE_STRING`, and a zero-length pattern
matches no name, so "list everything" came back empty.  The scenario is the fifth round's probe **G**:
a first `NtQueryDirectoryFile` with `FileName = NULL`, a 64 KiB buffer and `ReturnSingleEntry = FALSE`.
This round is one question -- does that call return the directory now?  It does: `STATUS_SUCCESS`,
**`Information = 752`, seven records, in one call**.  The boot also corrects the register's *witness*:
the fifth round's probe G passed a pointer to an uninitialised `UNICODE_STRING`, not `NULL`, so it
measured the empty-string case and this boot's A and B are the first deliberate null measurements
(section 2).

The round is two boots on a fresh volume and read-only -- the second exists only because probe `VP13`
did not call `FindFirstFile` at all, leaving the round's mandated `GetLastError()` check without a
number; `VP14` supplies it and repeats the null query.  Nothing was changed in the repository except
this file, no git command that writes was run, and every artefact is indexed with a `sha256` in
`/var/tmp/vm-work9/README.md`.

### The image

Built from **`e426921`** with the documented command, `git status --porcelain -- crates/ scripts/
tools/` empty at build time (`build-crates-status.txt` is an empty file):

```
$ cd /home/erkinalp/f2fsnt && OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686
built 1012297 bytes -> target/i686-pc-windows-gnu/release/f2fs.sys
  machine=0x14c PE32+=False subsystem=1 entry=0x1060
  ntoskrnl.exe imports: 17 -> DbgPrint ExAllocatePoolWithTag ExFreePoolWithTag
    IoBuildSynchronousFsdRequest IoCallDriver IoCompleteRequest IoCreateDevice IoFreeIrp
    IoGetFileObjectGenericMapping IoRegisterFileSystem IoRegisterShutdownNotification
    KeInitializeEvent KeSetEvent KeWaitForSingleObject SeAccessCheck SeCaptureSubjectContext
    SeReleaseSubjectContext
DRIVER IMAGE OK
```

`sha256 7c6c21f4e06c6480877cd774a2ec6812946860ba7bf819b08bf3b2fbc2240a47`, **1,012,297 bytes** --
**the same `sha256` the seventh round recorded**, and that is not a coincidence to be glossed over:
`git diff --stat 91e4bd3..e426921 -- crates/ scripts/ tools/` is empty, so everything that landed
since the seventh round's image is documentation, and the code under test is exactly the code that
image already carried.  The seventh round said that image "also contains `27fd6e8` ... which this boot
did **not** exercise"; this round exercises it.  The guest's own `dir` reports the build's byte count:

```
C:\Documents and Settings\Administrator>copy /y E:\F2FS.SYS C:\ReactOS\system32\drivers\F2FS.SYS
        1 file(s) copied.

C:\Documents and Settings\Administrator>dir C:\ReactOS\system32\drivers\F2FS.SYS

 Directory of C:\ReactOS\System32\drivers

10/27/2026  05:34 PM             1,012,297 F2FS.SYS
    1 File(s)        1,012,297 bytes
    0 Dir(s)     268,410,880 bytes free
```

`sc start f2fs` -> `TYPE : 2 FILE_SYSTEM_DRIVER`, `STATE : 4 RUNNING`; the serial log's `registered as
a filesystem; majors=17 handlers=15` is the shape the sixth and seventh rounds measured.

### The volume

Constructed exactly as the fifth, sixth and seventh rounds' so the expected counts are the same
numbers: `truncate -s 267386880`, `mkfs.f2fs -f -l VMVOL`, then the same six-file seed through
`sload.f2fs -f seed -t /` -- `hello.txt` (17 bytes, inline), `big.txt` (6400), `seq.txt` (6050),
`notes.md` (10 bytes, deliberately **not** `.txt`), `sub/one.txt` (8), `sub/two.txt` (19); the seed's
six hashes are the ones this round's own `README.md` table lists, byte for byte.  Placed at LBA 2048
of a 256 MB MBR disk whose first sector is `disk8.img`'s first sector byte for byte (flag `0x80`,
type `0x83`, start `0x800`, 522,240 sectors).  The pristine control, before the first boot:

```
$ f2fsnt check fs.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-pristine.img
Info: CKPT version = 55a0b2c9
Info: checkpoint state = 181 :  trimmed nat_bits unmount
... all ten [FSCK] lines [Ok..], exit 0 ...
```

Both boots were shut down with `system_powerdown` on the monitor and each ended with `f2fs.sys: clean
shutdown; volume marked clean`, then `Entering sleep state S5`, QEMU exiting about 3 s later; neither
log contains `*** Assertion failed`, `kdb:>` or `PANIC --` (`grep -ci` is 0 for each), and
`GetFileAttributes` was not called in either.

### (1) the case under test: `FileName = NULL` returns 7 records, one call

Probe `VP13.EXE`.  Its `run()` takes `how`, and `how == 0` passes the **literal** `NULL` for
`FileName` -- the pointer is printed, so "genuinely null" is not an assumption.  Five scenarios, each
followed by one continuation with `FileName = NULL` and `RestartScan = FALSE`:

```
=== vp13 (FileName=NULL first query, then the empty-string discriminator) ===
sizeof(USTRING)=8
A D:\ FileName=NULL ptr=00000000 len=65536 single=0 restart1=1
   #1 st=00000000 info=752 recs=7 chain=ok: . .. big.txt hello.txt notes.md seq.txt sub
   calls=2 total=7 info1=752 recs1=7 per=7,0 last_st=80000006 chain=ok
B D:\ FileName=NULL ptr=00000000 len=65536 single=0 restart1=0
   #1 st=00000000 info=752 recs=7 chain=ok: . .. big.txt hello.txt notes.md seq.txt sub
   calls=2 total=7 info1=752 recs1=7 per=7,0 last_st=80000006 chain=ok
C D:\ FileName=&empty ptr=0022fed8 len=65536 single=0 restart1=1
   #1 st=c000000f info=0 recs=0 chain=ok
   calls=1 total=0 info1=0 recs1=0 per=0 last_st=c000000f chain=ok
D D:\ FileName=* ptr=0022fed8 len=65536 single=0 restart1=1
   #1 st=00000000 info=752 recs=7 chain=ok: . .. big.txt hello.txt notes.md seq.txt sub
   calls=2 total=7 info1=752 recs1=7 per=7,0 last_st=80000006 chain=ok
E D:\sub FileName=NULL ptr=00000000 len=65536 single=0 restart1=1
   #1 st=00000000 info=424 recs=4 chain=ok: . .. one.txt two.txt
   calls=2 total=4 info1=424 recs1=4 per=4,0 last_st=80000006 chain=ok
=== done ===
```

(The console wraps `seq.txt` mid-name, `seq.` then `txt`; the transcript above is unwrapped.  `st` and
`last_st` are the raw `NTSTATUS`: `80000006` is `STATUS_NO_MORE_FILES`, `c000000f` is
`STATUS_NO_SUCH_FILE`, the driver's own measured constant in `status.rs`.)

**A is the answer.**  A first `NtQueryDirectoryFile` with `FileName = NULL`, a 64 KiB buffer and
`ReturnSingleEntry` clear returns **`STATUS_SUCCESS`, `Information = 752`, 7 records in one call**, and
the names are the directory's: `. .. big.txt hello.txt notes.md seq.txt sub` -- the same seven
`dir D:\` prints.  `752` is the arithmetic from the sixth round, not just the driver's claim: the
seven records are `96 + 104 + 112 + 112 + 112 + 112 + 104`, `align8(94 + 2 x name_length)` each, and
the sum matches the byte count the caller was given.  No name appears twice, the chain inside the
buffer terminates on a zero `NextEntryOffset` (`chain=ok`), and the **second** call answers
`STATUS_NO_MORE_FILES` with `bytes=0`, so the enumeration terminates rather than looping.  **B** is the
same measurement with `RestartScan = FALSE` -- a first query does not need the flag, and it does not
change the answer.  **E** is the same call on `D:\sub`: `424` bytes, 4 records.  **D** is the control
the sixth round measured (`"*"`, `752`, 7).

The driver's trace is the same story with the parameter slot visible:

```
f2fs.sys: dirctl: entered
f2fs.sys: params @8=0x00000000 @12=0x00000003 @16=0x00000000 @20=0xb18e6c88 ptr=0xb19ecb24
f2fs.sys: cursor from=0 bytes=752 next=7 single=false
f2fs.sys: qdir: finishing
f2fs.sys: dirctl: entered
f2fs.sys: params @8=0x00000000 @12=0x00000003 @16=0x00000000 @20=0xb18e6c88 ptr=0xb19ecb24
f2fs.sys: cursor from=7 bytes=0 next=7 single=false
```

`@8` is `Parameters.QueryDirectory.FileName` (`measured::QD_NAME`, i386 offset 8), the slot
`27fd6e8` reads.  For these two queries its **first word is zero**, and there is **no `pattern:` line**
-- the note the driver prints only when it has taken a pattern (`pattern: embedded` / `pattern:
indirect`) -- so the call went down the `None` branch and the listing is unfiltered.  The whole boot
holds 19 queries; the census in `query-census.txt` shows three of them with `@8=0x00000000` starting at
`from=0`, which are A, B and E.

### (2) the case is reachable -- and the fifth round's probe G was not this case

The brief asks for the case to be reachable at the driver at all, since ReactOS could have normalised a
null into something else.  It does not, and the source says why.  `NtQueryDirectoryFile`
(`ntoskrnl/io/iomgr/iofunc.c`, ReactOS 0.4.16, `sha256 b59c52b1...`) starts with
`volatile PVOID AuxBuffer = NULL`, captures the caller's string **only inside `if (FileName)`**, and
then stores what it captured:

```c
    volatile PVOID AuxBuffer = NULL;                       /* iofunc.c:2014 */
    ...
            if (FileName)                                  /* iofunc.c:2034 */
            {
                CapturedFileName = ProbeForReadUnicodeString(FileName);
                ...
                AuxBuffer = ExAllocatePoolWithTag(NonPagedPool,
                                                  CapturedFileName.Length +
                                                  sizeof(UNICODE_STRING), TAG_IOBUF);
                ...
                SearchPattern = (PUNICODE_STRING)AuxBuffer;
                SearchPattern->Buffer = (PWCHAR)((ULONG_PTR)AuxBuffer + sizeof(UNICODE_STRING));
                SearchPattern->Length = CapturedFileName.Length;
                SearchPattern->MaximumLength = CapturedFileName.Length;
            }
    ...
    StackPtr->Parameters.QueryDirectory.FileName = AuxBuffer;   /* iofunc.c:2235 */
```

So a null `FileName` arrives as a **literal null** in the parameter slot -- nothing is allocated, and
no empty `UNICODE_STRING` is manufactured -- which is exactly what `params @8=0x00000000` and the
absent `pattern:` note measure.  The empty string is a *different* input, and the same source shows
how it differs: `FileName != NULL` with `Length == 0` still allocates an `UNICODE_STRING` whose `Buffer`
is non-null, so the slot holds a **pointer**.  Scenario **C** is that input, and the trace labels it:

```
f2fs.sys: params @8=0xb1e620c8 @12=0x00000003 @16=0x00000000 @20=0xb18e6c88 ptr=0xb19ecb24
f2fs.sys: pattern: indirect
f2fs.sys: cursor from=0 bytes=0 next=0 single=false
```

`pattern: indirect`, `bytes=0`, `st=c000000f` (`STATUS_NO_SUCH_FILE`) -- an empty pattern still matches
nothing, and it is visibly not the null path.  That is the discrimination the brief asked for: the two
cases are distinct at the driver, the one that returns seven records is the null one, and the empty
one still returns nothing.

**And the fifth round's probe G did not pass a null pointer.**  `vp10b.c`'s `run()` declares
`USTRING u` and fills it only `if (pat)`, so `run("G", "D:\\", NULL, 65536, 0)` passes `&u` with `u`
**uninitialised** (`calls == 0 ? &u : NULL`) -- a pointer, not `NULL`.  ReactOS therefore captured a
zero-length string and allocated a `UNICODE_STRING` around it (the `if (FileName)` branch above), which
is the **empty-string** case, scenario C here.  That is a defect in the witness, not in the claim: the
null case is all over that round's log anyway, because the pre-`27fd6e8` driver had no test for the
slot's first word and printed what it made of it on **every** query.  Each of that log's 37 queries
whose `FileName` was NULL -- `params @8=0x00000000`, which the I/O manager writes only when it was
given no name -- was read as an embedded string with `Length = 0` (`37 of 37`):

```
f2fs.sys: params @8=0x00000000 @12=0x00000003 @16=0x00000000 @20=0xb18dd970 ptr=0xb19dd80c
f2fs.sys: pattern: embedded
f2fs.sys: rd: entries=7
f2fs.sys: cursor from=0 bytes=0 next=0 single=false
```

The null queries in that log that **restarted** the scan -- the fifth round's `VP10.EXE` passed
`RestartScan = TRUE` on every call -- came back `bytes=0`, which is the bug.  So the before and the
after are visible on the same channel: the same `@8=0x00000000` input that printed `pattern: embedded`
and returned nothing now prints no `pattern:` note and returns `752`.  What was missing is a
*deliberate* first-query null measurement on the fixed image, and that is A, B, and the second boot's
repeat.

### (3) the four regression checks

* **`dir D:\` still lists, 7 rows, no assertion, prompt returns** -- run first thing after the mount and
  again after the probes, in both boots:

```
C:\Documents and Settings\Administrator>dir D:\

 Directory of D:\

10/27/2026  05:28 PM        <DIR>          .
10/27/2026  05:28 PM        <DIR>          ..
10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM                10 notes.md
10/27/2026  04:32 PM             6,050 seq.txt
10/27/2026  04:32 PM        <DIR>          sub
               4 File(s)         12,477 bytes
               3 Dir(s)     239,075,328 bytes free
```

  Seven rows, every size the seed's own, `12,477` is `6,400 + 17 + 10 + 6,050`, the free figure is
  `58,368 x 4,096`, and the prompt is back on the next line with no `*** Assertion failed` anywhere in
  either log.  The second one is `dir-root-last.png`, taken after `VP13` and `dir D:\*.nomatch`.

* **`dir D:\*.txt` is still exactly the three `.txt` files** -- `big.txt`, `hello.txt`, `seq.txt`,
  `3 File(s) 12,467 bytes`, `0 Dir(s)`, no `notes.md`, no `sub`, no duplicate:

```
C:\Documents and Settings\Administrator>dir D:\*.txt

 Directory of D:\

10/27/2026  04:32 PM             6,400 big.txt
10/27/2026  04:32 PM                17 hello.txt
10/27/2026  04:32 PM             6,050 seq.txt
               3 File(s)         12,467 bytes
               0 Dir(s)     239,075,328 bytes free
```

* **`FindFirstFile("D:\*.nomatch")` still gives `GetLastError()` 2** -- three returns in the second
  boot, plus the console view and the walks in the same probe:

```
=== vp14 (the GetLastError checks, plus the null query again) ===
nomatch call 1: returned recs=0 err=2 (want 2)
nomatch call 2: returned recs=0 err=2 (want 2)
nomatch call 3: returned recs=0 err=2 (want 2)
D:\*: n= . .. big.txt hello.txt notes.md seq.txt sub total=7 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
D:\*.txt: n=big.txt hello.txt seq.txt total=3 dups=0 last_err=18 (18=ERROR_NO_MORE_FILES)
null query: ptr=00000000 st=00000000 info=752 recs=. .. big.txt hello.txt notes.md seq.txt sub (n=7)
=== done ===
```

  `err=2` with `returned recs=0` and no `handle` means the call answered `INVALID_HANDLE_VALUE`
  immediately, three times, so it does not loop; `last_err=18` on both walks is the continuation past
  the end still answering `STATUS_NO_MORE_FILES`.  `dir D:\*.nomatch` printed its console view in the
  first boot -- `Directory of D:\` then `File not found` -- and the last line of `vp14` is the null
  query **repeated on a re-mounted volume**, in a second boot, answering `752`/7 again.

* **The extracted partition is clean after each clean shutdown** -- after boot 1, and again after
  boot 2, on the volume the boot itself produced:

```
$ f2fsnt check vol-after-boot.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-after-boot.img
Info: CKPT version = 55a0b2cb                     # 55a0b2cd after boot 2
Info: checkpoint state = 105 :  trimmed compacted_summary unmount

[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xe]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x8]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x8]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x8]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.005536 secs                                # exit 0
```

  State **105**, all ten `[FSCK]` lines `[Ok..]`, no `[ASSERT]`, no `has wrong ext`, and no `nat_bits`
  line (the pristine control has one, with state 181).  The checkpoint version moves
  `55a0b2c9` (pristine) -> `55a0b2cb` (after boot 1) -> `55a0b2cd` (after boot 2), so each volume
  checked is the one its session produced.  Each extraction was verified byte for byte against the
  disk's partition range (`cmp`), not merely sized.

### What this round proves, and what it does not

It proves:

* **The null `FileName` case is reachable, and it lists the directory.**  A first
  `NtQueryDirectoryFile` with `FileName = NULL`, 64 KiB, `ReturnSingleEntry = FALSE` returns
  `STATUS_SUCCESS`, `Information = 752`, 7 records -- `. .. big.txt hello.txt notes.md seq.txt sub` --
  in one call, and the next call answers `STATUS_NO_MORE_FILES`; measured twice (A, B) with and
  without `RestartScan`, in one boot, and once more in a second boot on a re-mounted volume.
* **It is the null pointer doing the work, not an empty string.**  `FileName = NULL` puts a zero word
  in `Parameters.QueryDirectory.FileName` (`iofunc.c:2014/2034/2235`), the driver prints no `pattern:`
  note for it, and the same boot's genuinely empty `UNICODE_STRING` takes the `pattern: indirect` path
  and still returns nothing (`st=c000000f`, `bytes=0`).
* **The register's one unconfirmed directory fix is now confirmed**, with the four regression checks
  unchanged: `dir D:\` seven rows before and after, `dir D:\*.txt` three rows, `FindFirstFile` no-match
  `err=2` three times, and both volumes clean (`f2fsnt check` no problems, `fsck` state 105, ten
  `[Ok..]` lines).

It does **not** prove:

* **anything about Windows.**  Only ReactOS's I/O manager and `kernel32` were measured.  The zero-word
  guard is the same test in the driver's two layouts, but Windows' parameter slot was never read, and
  on the *documented* layout a deliberately empty **embedded** `UNICODE_STRING` would now mean "no
  filter" where it used to mean "match nothing" -- unreachable on ReactOS, which never writes an
  embedded struct, and unmeasured on Windows;
* anything about a listing larger than one 64 KiB buffer, about `FileName = NULL` on an enumeration
  that is **continued** with a real pattern, or about two enumerations on one directory at once;
* anything about **writes**: no file was created, overwritten or deleted in either boot, so the write
  path is where the fifth round left it;
* anything about **case-insensitive** matching -- every name on this volume is lower case;
* that the fifth round's probe G was the null case: it passed `&u` with `u` uninitialised, so its
  figure is the **empty-string** one (section 2).  The null case's pre-fix behaviour is in that round's
  log as its 37 `@8=0x00000000` queries, not as G.

### Artifacts

All under `/var/tmp/vm-work9/`, this round's own directory; `/var/tmp/vm-work3/` through `vm-work8/`
were read and not written.  `disk9.img` is the 256 MB MBR disk, and each `vol-*.img` is its partition
extracted with `dd bs=512 skip=2048 count=522240 conv=sparse` (the holes change only the host
representation: `cmp` against the partition range is exact).  Two boots, because probe `VP13` left one
mandated check unmeasured; `README.md` there indexes every file with a `sha256`.

* the image: `F2FS.SYS` (`7c6c21f4...`, `e426921`, 1,012,297 bytes), with `build-driver.log`,
  `build-commit.txt`, `build-crates-status.txt` (empty), `code-diff-91e4bd3-HEAD.txt` (empty);
* the volume states: `fs.img` (`46a736fa...`, pristine -- see the note below; an earlier read of the
  same file gave `fbf4eb1e...`), `disk9.img` (`859c1b48...`), `vol-after-boot.img` (`d82b3f13...`),
  `vol-after-boot2.img` (`9e1560ff...`), the two boots' system overlay `reactos9.qcow2`
  (`65af0a3b...`);
* every verdict: `host-check-pristine.txt`, `host-check-after-boot.txt`, `host-check-after-boot2.txt`,
  `fsck-pristine.txt` and `fsck-pristine-dd.txt`, `fsck-after-boot.txt` and `fsck-vol-after-boot-dd.txt`,
  `fsck-after-boot2.txt` and `fsck-vol-after-boot2-dd.txt`, `mkfs.txt`, `sload.txt` -- the `cp`-made and
  `dd`-made copies of each volume produce the same `CKPT version` and the same state, so the verdicts do
  not depend on which copy was checked;
* the guest traces: `serial-boot1.log` (`db1af42b...`, 974 lines, 19 directory queries) and
  `serial-boot2.log` (`a7706439...`, 721 lines, 13), with the per-query census in `query-census.txt`
  and `query-census-boot2.txt` (every query's `@8`, its `pattern:` note if any, and its cursor line);
* the probes, scratch and not repo code: `VP13.EXE`/`vp13.c` (`4cae9a77...`/`74e2914b...`, the five
  scenarios) and `VP14.EXE`/`vp14.c` (`e019ea40...`/`347d4fad...`, the `GetLastError` checks and the
  null query again), plus `drive9.py` (`330f3668...`, the monitor driver, keyboard only) and `seed/`;
* the data CDs: `drv11.iso` (`291f1ce5...`, image + `VP13.EXE`) and `drv12.iso` (`3c2c7f75...`,
  + `VP14.EXE`);
* the reference source quoted in section 2, pinned: `ros-iofunc.c` (`b59c52b1...`,
  ReactOS 0.4.16 `ntoskrnl/io/iomgr/iofunc.c`) and `ros-dirctrl.c` (`c5c84a9e...`,
  `drivers/filesystems/fastfat/dirctrl.c`, whose `UniArgFileName && Length % sizeof(WCHAR)` test is the
  null-tolerating rule `27fd6e8` cites);
* the screenshots quoted: `t60.png`, `run.png`, `cmd.png`, `copy.png`, `dir-driver.png`, `scstart.png`,
  `dir-root.png`, `dir-txt.png`, `vp13.png`, `dir-nomatch.png`, `dir-root-last.png`,
  `boot2-cmd.png`, `boot2-dir.png`, `boot2-vp14.png`, and the 2x crops the quotes were read from
  (`crop-vp13.png`, `crop-boot2-vp14.png`, `crop-boot2-dir.png`).

Two host-side facts found while hashing, neither of which involves the driver: `f2fsnt check` does
**not** modify the image it is given (a `dd`-made copy hashes the same before and after, `46a736fa` ->
`46a736fa`), while `fsck.f2fs -f` does rewrite its input -- which is why every volume is checked on a
copy.  And GNU `cp` on this host's f2fs root filesystem drops **two bytes** from `fs.img` reproducibly
(offsets 206,290,016 and 206,293,152, `0x10` in the source, `0x00` in every `cp` copy), which is the
whole of the `46a736fa` / `fbf4eb1e` difference; `dd` copies the same file faithfully and the two
byte-states pass both checkers identically, but every hash in this section was therefore taken on the
file itself and every copy used for a verdict was made with `dd`, not `cp`.

### A host trap this round found while hashing, which matters for every earlier copy

The root filesystem was 100 % full when this round began, and under that pressure GNU `cp` on this host's
f2fs root **reproducibly drops two bytes** from a 255 MB image (offsets 206,290,016 and 206,293,152: `0x10`
in the source, `0x00` in every `cp` copy, with or without `--sparse=always`).  `dd` and a Python copy are
faithful, and every verdict here was reproduced on `dd`-made copies.

Two consequences, both worth carrying forward.  **First**, an image must be copied with `dd` (or byte-exact
in Python) before it is hashed or handed to a checker -- a `cp` copy can differ from its source and the
difference will look like a driver bug or a moving hash.  **Second**, earlier rounds' `fsck.f2fs` copies
were made with `cp`, so their verdicts were reached on volumes that may differ from the originals by a
couple of bytes in free space.  That does not change any conclusion -- free-space bytes are not what those
checks asserted -- but the provenance is now stated instead of assumed.

Also measured in passing: `f2fsnt check` is read-only, and `fsck.f2fs -f` **rewrites its input**, so a
verdict taken on an original image destroys the thing it described.

## 2026-10-28, the ninth round: `GetFileAttributes` returns, and the crash is not reproducible

One question, and it was worth boots rather than an assumption.

`GetFileAttributes` page-faulted the kernel once, on `18564fc`, and the mechanism was never
established.  That commit predates every fix of 2026-10-28 -- including the IRP-completion one, and a
request that is never completed is exactly the kind of thing that leaves a `QueryOnly` open packet
half-built.  Every round since **routed around the call** on the strength of the old warning, so the
warning had been repeating itself for every round since without a measurement underneath it.  `STATUS.md`
said so plainly: "it has never been re-tested on the current driver and may already be gone.  The next
round should call it rather than route around it."

**It is gone.  All five calls return, on two images.**  Nothing faulted, the kernel stayed alive, the
console prompt came back after each call, and the boot's regression checks passed in both boots.

### (1) Two images, two boots

The image was built at `0ecda07`, which was `HEAD` when the build started.  Six commits landed from
another session while this round was running, so `HEAD` became `a9036cf` -- and because they touch
`crates/f2fs-nt/src/dispatch.rs` and `irp.rs`, the very files the query path lives in, the round was
**rebuilt and re-booted** rather than arguing from a diff.  Both boots are reported; the second one is
the current driver.

| | boot 1 | boot 2 |
| --- | --- | --- |
| commit | `0ecda07` | `a9036cf` |
| image | `F2FS.SYS`, 1,012,297 bytes | `F2FS2.SYS`, 1,025,948 bytes |
| sha256 | `7c6c21f4e06c6480877cd774a2ec6812946860ba7bf819b08bf3b2fbc2240a47` | `2d126b67a7579a9fbf39a91129193295975efca5da1998773b55a0f0532e5492` |
| `DRIVER IMAGE OK`, 17 `ntoskrnl` imports | yes | yes |
| guest's own `dir` of it | **1,012,297** | **1,025,948** |
| volume | `fs.img` | `fs2.img` |
| boot | `reactos10.qcow2`, :19 | `reactos11.qcow2`, :19 |
| trace | `serial-boot1.log`, 854 lines | `serial-boot2.log`, 717 lines |

Boot 1's `sha256` is the **same as the seventh and eighth rounds'**, because
`git diff --stat 91e4bd3..0ecda07 -- crates/ scripts/ tools/` is empty -- every commit between that
image and `0ecda07` is documentation.  The concurrent commits are visible in the second image's extra
13,651 bytes.  For the record, `git diff 0ecda07..a9036cf` changes `set_information` (rename) and
deletes three unused security accessors; `query_information` and `irp::buffer_of` are textually
untouched.  That is an *observation*, not the reason boot 2 exists -- the reason is that the honest
answer to "the current driver" is a measurement, and boot 2 is that measurement.  Two further commits
landed after boot 2 (`d4ec6e7`, `485f5c2`, the newest being `485f5c2` when this was written) and touch
only `nt-shim/` and `docs/`: `git diff --stat a9036cf..485f5c2 -- crates/ scripts/ tools/` is empty, so
boot 2's image is still what the tree builds for the driver.

### (2) The five calls

Run from the command prompt on `E:`, **after** `dir D:\`, `dir D:\*.txt` and `type D:\hello.txt` had
already completed, so the volume had taken completed requests first (which is also the "retry after a
`type`" case the brief asked about, already satisfied).  Each call is announced and flushed *before*
it is made, so a hang would leave the guilty call as the last line on screen.

Boot 1, transcribed from `boot1-vp15.png`:

```
=== vp15: GetFileAttributes on the current driver ===
ntdll=7c920000 NtQueryAttributesFile=7c96ff23
[1] calling GetFileAttributesA("D:\hello.txt") ...
[1] returned attr=0x00000020 (INVALID=-1) GetLastError=126
[2] calling GetFileAttributesA("D:\sub") ...
[2] returned attr=0x00000010 (INVALID=-1) GetLastError=126
[3] calling NtQueryAttributesFile("D:\hello.txt") ...
[3] returned st=0xc000003b attr=0x00000000 creation=00
[4] calling NtQueryAttributesFile("D:\sub") ...
[4] returned st=0xc000003b attr=0x00000000 creation=00
[5] calling GetFileAttributesExA("D:\hello.txt") ...
[5] returned ok=1 attr=0x00000020 size=0,17 GetLastError=126
[6] calling GetFileAttributesExA("D:\sub") ...
[6] returned ok=1 attr=0x00000010 size=0,4096 GetLastError=126
[7] control FindFirstFileA("D:\*") records=7 (want 7)
=== done ===
```

`0x20` is `FILE_ATTRIBUTE_ARCHIVE` and `0x10` is `FILE_ATTRIBUTE_DIRECTORY`, so the file and the
directory are each described correctly, and neither return is `0xFFFFFFFF`.  `[7]` is the call the
runbook calls safe, run **after** all of the above in the same boot, still returning the seven
records.  `GetLastError=126` is printed after *successful* calls and is stale leftover state from
earlier console activity; it carries no meaning here.

Boot 2, the same binary on the `a9036cf` image (`boot2-vp15.png`), line for line:

```
[1] returned attr=0x00000020 (INVALID=-1) GetLastError=126
[2] returned attr=0x00000010 (INVALID=-1) GetLastError=126
[3] returned st=0xc000003b attr=0x00000000 creation=00
[4] returned st=0xc000003b attr=0x00000000 creation=00
[5] returned ok=1 attr=0x00000020 size=0,17 GetLastError=126
[6] returned ok=1 attr=0x00000010 size=0,4096 GetLastError=126
[7] control FindFirstFileA("D:\*") records=7 (want 7)
=== done ===
```

### (3) A defect in my own probe, and the corrected call

Calls `[3]` and `[4]` are **wrong**, and the record keeps them: `0xc000003b` is
`STATUS_OBJECT_PATH_SYNTAX_BAD`, because the probe passed the DOS path `D:\hello.txt` straight into an
`OBJECT_ATTRIBUTES` where an NT name needs the `\??\` prefix that `RtlDosPathNameToNtPathName_U`
supplies for the Win32 wrappers.  They were rejected **before any request reached the driver** -- the
trace has no `create` for either (see `query-census.txt`).  So VP15 did not measure the syscall it was
written to measure, and a second probe does, using the same `\??\` path form for both classes.  Boot 1
(`boot1-vp16.png`):

```
=== vp16: the Basic (40-byte) class through a valid NT path ===
basic=7c96ff23 full=7c96ffc8 sizeof(FILE_BASIC)=40 sizeof(NETWORK_OPEN)=56
[1] NtQueryAttributesFile("\??\D:\hello.txt") ...
[1] st=0x00000000 attr=0x00000020 create=01dd666b:64d1fc80 write=01dd666b:64d1fc80 chg=01dd666b:64d1fc80
[2] NtQueryAttributesFile("\??\D:\sub") ...
[2] st=0x00000000 attr=0x00000010 create=01dd666b:64d1fc80 write=01dd666b:64d1fc80 chg=01dd666b:64d1fc80
[3] NtQueryFullAttributesFile("\??\D:\hello.txt") ...
[3] st=0x00000000 attr=0x00000020 alloc=0,4096 eof=0,17
[4] NtQueryFullAttributesFile("\??\D:\sub") ...
[4] st=0x00000000 attr=0x00000010 alloc=0,8192 eof=0,4096
=== done ===
```

Boot 2 (`boot2-vp16.png`) is identical, including the timestamps.  `[1]` and `[2]` are the point of
the round.  They **poison the output struct with `0xAA` before the call**, and every field comes back
valid -- status, attributes and three real `FILETIME`s -- so the copy wrote the structure rather than
leaving it as it found it; a zero `ReturnLength` would have shown as `0xAAAAAAAA`.

### (4) The driver's own trace around it

The driver prints one line per IRP entry (`f2fs.sys: entry major=N irql=0`) and **does not print the
information class**, so the class is bound here by the call that precedes each request, not by the
trace.  Every attribute call produced exactly one request: one `create`, one `major=5`, one cleanup,
one close.

```
f2fs.sys: entry major=0 irql=0
f2fs.sys: create resolved text='/hello.txt' disposition=1
f2fs.sys: create completing ino=5 action=1
f2fs.sys: entry major=5 irql=0
f2fs.sys: entry major=18 irql=0
f2fs.sys: entry major=2 irql=0
```

Both boots carry **twelve** `entry major=5` in the whole session, and the eight belonging to the two
probes are one per call -- lines 573, 584, 595, 606 for VP15's four successful calls and 688, 699,
710, 721 for VP16's four (boot 1; boot 2 is 571, 582, 593, 604 and 682, 693, 704, 715).
`query-census.txt` and `query-census-boot2.txt` print all twelve with what caused each.  Three things
are worth stating separately:

* `IRP_MJ_QUERY_INFORMATION` **does arrive** for `GetFileAttributes` -- a `create` and a `major=5`
  appear for each call, so the request is made rather than answered from the create's own work;
* the request is **completed** -- `major=18` (cleanup) and `major=2` (close) follow, and the caller
  got its buffer back, which is the specific thing a never-completed request would have prevented;
* the trace of VP15's `[3]`/`[4]` is **empty**: no `create`, no `major=5`, nothing.  That is how the
  path-syntax defect in (3) was caught from the driver side rather than inferred from a status code.

### (5) Why the Basic class is the one that matters

The old KDB dump named three frames, the innermost being
`ntoskrnl/io/iomgr/file.c:1274 (IopParseDevice)`.  ReactOS 0.4.16's own source (`ros-file.c` here is
`ntoskrnl/io/iomgr/file.c`) puts a name on that line and on why it is the only reachable copy:

```c
        if (OpenPacket->QueryOnly)                                  /* file.c:1254 */
        {
            if (!OpenPacket->FullAttributes)                        /* file.c:1257 */
            {
                FileBasicInfo = ExAllocatePoolWithTag(NonPagedPool, sizeof(*FileBasicInfo), TAG_IO);
                Status = IoQueryFileInformation(FileObject, FileBasicInformation,
                                                sizeof(*FileBasicInfo), FileBasicInfo, &ReturnLength);
                if (NT_SUCCESS(Status))
                {
                    RtlCopyMemory(OpenPacket->BasicInformation,     /* file.c:1274 -- the fault */
                                  FileBasicInfo, ReturnLength);
                }
```

So `ReturnLength` is **the `Information` value the driver reports**, and the destination is the
caller's `FILE_BASIC_INFORMATION`.  The `FullAttributes` branch just below queries
`FileNetworkOpenInformation` straight into `OpenPacket->NetworkInformation` with **no copy at all**,
which is why `GetFileAttributesExA` was never the dangerous half.  The third KDB frame,
`file.c:3980 (NtQueryAttributesFile)`, is this line:

```c
    return IopQueryAttributesFile(ObjectAttributes, FileBasicInformation,
                                  sizeof(FILE_BASIC_INFORMATION), FileInformation);   /* file.c:3980 */
```

and `IopQueryAttributesFile` sets `OpenPacket.BasicInformation = FileInformation`,
`QueryOnly = TRUE`, and `FullAttributes = (FileInformationSize != sizeof(FILE_BASIC_INFORMATION))`
(`file.c:2375-2389`).  That is the whole discriminator: `NtQueryAttributesFile` is `IsBasic = TRUE`
and takes the copy; `NtQueryFullAttributesFile` is the same helper with `FileNetworkOpenInformation`
and does not.  Because the old dump shows a probe calling `GetFileAttributesA` and faulting at `:3980`,
the Win32 wrapper resolves to `NtQueryAttributesFile` in this build -- and it still does, which is why
`[1]` and `[2]` above are the crash path and not a cousin of it.

What the current driver reports for that class is `Served::wrote(bytes.len())` with
`Query::Basic => 40` (`serve.rs`), i.e. the number of bytes it actually wrote; a poisoned struct
coming back fully populated is what that looks like from the caller's side.

### (6) The regression checks

Both boots, all four:

* **`dir D:\`** -- seven rows, the seed's own sizes, `4 File(s) 12,477 bytes`, `3 Dir(s)
  239,075,328 bytes free`, prompt back on the next line, before the probes (`boot1-dir.png`) and
  again after every one of them (`boot1-dir-last.png`, `boot2-dir-last.png`).
* **`dir D:\*.txt`** -- exactly `big.txt`, `hello.txt`, `seq.txt`, `3 File(s) 12,467 bytes`,
  `0 Dir(s)`, no `notes.md` and no `sub` (`boot1-dirtxt.png`).
* **`type D:\hello.txt`** -- prints `F2FS-ON-NT hello` once and returns (`boot1-type.png`).
* **the volume is clean after a clean shutdown** -- `f2fs.sys: clean shutdown; volume marked clean`,
  then `Entering sleep state S5`, in both boots:

```
$ f2fsnt check vol-for-check.img
checked 8 inodes, 20696 bytes, 14 live blocks in 119 segments
no problems found

$ fsck.f2fs -f fsck-vol-after-boot-dd.img
Info: CKPT version = 6c8ce649
Info: checkpoint state = 105 :  trimmed compacted_summary unmount

[FSCK] Unreachable nat entries                        [Ok..] [0x0]
[FSCK] SIT valid block bitmap checking                [Ok..]
[FSCK] Hard link checking for regular file            [Ok..] [0x0]
[FSCK] valid_block_count matching with CP             [Ok..] [0xe]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x8]
[FSCK] valid_node_count matching with CP (nat lookup) [Ok..] [0x8]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x8]
[FSCK] free segment_count matched with CP             [Ok..] [0x6f]
[FSCK] next block offset is free                      [Ok..]
[FSCK] fixing SIT types
[FSCK] other corrupted bugs                           [Ok..]
Done: 0.012340 secs
```

  State **105**, ten `[Ok..]` lines, no `[ASSERT]`, no `has wrong ext`, and **no fault marker
  anywhere** in either log (`Assertion failed`, `kdb:>`, `Entered debugger`, `PANIC`,
  `Page Fault`, `0xc0000005`, `last-chance`: all zero occurrences).

| | boot 1 | boot 2 |
| --- | --- | --- |
| `f2fsnt check` after the boot | no problems, 8 / 20,696 / 14 | no problems, 8 / 20,696 / 14 |
| `fsck.f2fs -f` after the boot | exit 0, state **105**, CKPT `6c8ce649`, ten `[Ok..]` | exit 0, state **105**, CKPT `541332bd`, ten `[Ok..]` |
| pristine control | state **181**, CKPT `6c8ce647` | state **181**, CKPT `541332bb` |

  The checkpoint version moves by two after each boot (`...c647` -> `...c649`, `...32bb` -> `...32bd`),
  so each extracted volume is the one its session produced.  State 105 is
  `trimmed compacted_summary unmount`; the pristine 181 is the same plus `nat_bits`.  Each extraction
  was `cmp`-verified byte for byte against its disk's partition range.

### What this round proves, and what it does not

It proves:

* **`GetFileAttributesA` no longer page-faults the kernel.**  Measured on two images -- `0ecda07` and
  `a9036cf` -- twice per target (the wrapper and the syscall beneath it), on a file and on a
  directory, with the volume having already taken completed requests.  It returns `0x20` for the file
  and `0x10` for the directory, in both boots.
* **The Basic `QueryOnly` path itself is clean**, not merely avoided: `NtQueryAttributesFile` with a
  valid `\??\` name returns `STATUS_SUCCESS` with a **fully written** `FILE_BASIC_INFORMATION`, so the
  `RtlCopyMemory` at `file.c:1274` ran and its `ReturnLength` was consistent with 40 bytes.
* **`GetFileAttributesExA` was never the dangerous half**, and it still answers correctly: 17 bytes
  for `hello.txt`, 4096 for `sub`, through `FileNetworkOpenInformation` with no copy in
  `IopParseDevice`.
* **The request is completed**, which is the reason `STATUS.md` gave for suspecting the crash had
  already gone: every attribute call shows `create` -> `major=5` -> cleanup -> close, one query per
  call, with the caller's buffer returned.
* **The volume is unharmed and the regression checks hold**, in both boots, with each extracted
  partition clean by both checkers.

It does **not** prove:

* **why `18564fc` faulted.**  The mechanism is still not established.  What is now established is the
  *shape* of the suspect: the only copy on that path takes its length from the driver's reported
  `Information`, so a reported length that is garbage, or larger than the 40-byte destination, is
  sufficient -- and the completion fix is exactly what would make that number real again.  That is a
  consistent story, not a measurement, and it is not offered as the explanation.
* **anything about Windows.**  Only ReactOS's I/O manager and its `kernel32` were measured.
* **the class by trace.**  The driver does not print the information class, so each class is bound by
  the call identity and by `IopQueryAttributesFile`'s source, not by a byte in the log.
* **that no other class can overrun that copy.**  One class was measured.  A wrong `Information` on
  another class reaches the same `RtlCopyMemory` and is unmeasured.
* **that `GetFileAttributesA` returns on a path that does not exist, on a reparse point, or on a UNC
  name** -- one volume, two names, one attribute class, two images.

The exact commands that worked, for the runbook to quote: `E:\VP15.EXE` (calls
`GetFileAttributesA("D:\hello.txt")` and on `D:\sub`) and `E:\VP16.EXE` (calls
`NtQueryAttributesFile` and `NtQueryFullAttributesFile` through `\??\` names).  **`docs/vm-runbook.md`
trap 7 and the `STATUS.md` bullet still carry the old warning and are now wrong**; they were left
untouched because this round's mandate was this file.

### Artifacts

All under `/var/tmp/vm-work10/`, this round's own directory; `/var/tmp/vm-work3/` through `vm-work9/`
were read and not written.  `disk10.img` and `disk11.img` are 256 MB MBR disks (their 512-byte tables
`cmp`-identical to the eighth round's), and `vol-after-boot.img` / `vol-after-boot2.img` are their
partitions extracted with `dd bs=512 skip=2048 count=522240 conv=sparse`, each `cmp`-verified against
its disk's partition range.  Two boots; `README.md` there indexes every file with a `sha256`
(`hashes.txt` is the full table).

* the images: `F2FS.SYS` (`7c6c21f4...`, 1,012,297 bytes, `0ecda07` -- **the same `sha256` as the
  seventh and eighth rounds'**, `code-diff-91e4bd3-HEAD.txt` empty) and `F2FS2.SYS` (`2d126b67...`,
  1,025,948 bytes, `a9036cf`), each with its `build2-driver.log`/`build-driver.log` (`DRIVER IMAGE
  OK`, 17 `ntoskrnl` imports) and `build*-head.txt`/`build*-sha256.txt`;
* the volume states: `fs.img` (`0b446888...`, pristine) and `fs2.img` (`48bfe8e0...`, pristine),
  `disk10.img` before (`ba8a2238...`) and after (`a36cda74...`) boot 1, `disk11.img` before
  (`374141bb...`) and after (`db714d84...`) boot 2 -- QEMU writes the clean-shutdown checkpoint to
  them -- `vol-after-boot.img` (`f4341a84...`), `vol-after-boot2.img` (`d8886142...`), and the boots'
  overlays `reactos10.qcow2`, `reactos11.qcow2`;
* every verdict: `host-check-pristine.txt`, `host-check-pristine2.txt`, `host-check-after-boot.txt`,
  `host-check-after-boot2.txt`, `fsck-pristine.txt`, `fsck-pristine2.txt`, `fsck-after-boot.txt`,
  `fsck-after-boot2.txt`, `mkfs.txt`, `mkfs2.txt`, `sload.txt`, `sload2.txt`, `seed-hashes.txt`;
* the guest traces: `serial-boot1.log` (`d780cb9b...`, 854 lines, twelve `major=5`) and
  `serial-boot2.log` (717 lines, twelve), with `query-census.txt` / `query-census-boot2.txt`, which
  print every `major=5` line with what caused it and both probe windows in full; the before/after
  slices `serial-before-vp15.log` and `serial-before-vp16.log` are the diffs boot 1's census came
  from;
* the probes, scratch and not repo code: `VP15.EXE`/`vp15.c` (the five calls plus the `FindFirstFile`
  control, with the bad-path defect preserved) and `VP16.EXE`/`vp16.c` (the corrected `\??\` calls
  with the `0xAA` poison), plus `drive10.py` (the monitor driver, keyboard only) and `seed/`;
* the data CDs: `drv13.iso` (boot 1: image + `VP15.EXE`), `drv14.iso` (boot 1, + `VP16.EXE`, swapped
  in mid-boot with `change ide1-cd0` because `info block` puts the single `-cdrom` at `ide1-cd0`), and
  `drv15.iso` (boot 2: the `a9036cf` image + both probes);
* the screenshots quoted: `boot1-copy.png`, `boot1-scstart.png`, `boot1-dir.png`, `boot1-dirtxt.png`,
  `boot1-type.png`, `boot1-vp15.png`, `boot1-dirE.png`, `boot1-vp16.png`, `boot1-dir-last.png`,
  `boot2-copy.png`, `boot2-checks.png`, `boot2-vp15.png`, `boot2-vp16.png`, `boot2-dir-last.png`,
  and the 2x crops the digits were read from (`crop-boot1-vp15*.png`, `crop-boot1-vp16.png`,
  `crop-boot2-vp15.png`, `crop-boot2-vp16.png`), plus `boot1-a.png`, `boot1-run.png`, `boot2-a.png`
  as boot provenance;
* the reference source quoted: `ros-file.c` (`3eb41374...`, ReactOS 0.4.16 `ntoskrnl/io/iomgr/file.c`,
  the file.c:1274 / :3980 / :2375-2389 quotes) and `ros-fileinfo.c` (the same version's
  `dll/win32/kernel32/client/file/fileinfo.c`, whose `GetFileAttributesExW` calls
  `NtQueryFullAttributesFile` -- the measurement that says the `Ex` variant never takes the copy).

Also measured in passing: **`fsck.f2fs -f` left boot 1's volume byte-identical** (`f4341a84...` before
and after), so runbook trap 11's "it rewrites its input" means it opens for write and rewrites when it
fixes something; on a clean volume it changed nothing.  And a concurrent session was committing to
this repository during the round: the six commits between `0ecda07` and `a9036cf` are why there are
two images, and the second boot is what makes the answer a statement about the current driver rather
than about a snapshot of it.

## 2026-10-28, the tenth round: rename and link serve, and no Win32 caller can reach them

Two classes were served since the last guest round and **neither had ever run on any kernel**:
`IRP_MJ_SET_INFORMATION` with `FileRenameInformation` (class 10, `26c0908`) and with
`FileLinkInformation` (class 11, `2a5045a`).  Both parse the same
`{ ReplaceIfExists, RootDirectory, FileNameLength, FileName }` and both refuse a non-null
`RootDirectory` with `STATUS_NOT_SUPPORTED` on purpose.

The round measured seven items with a C probe calling `NtSetInformationFile` directly.  The first
attempt (boot 1) came back `0xc0000034` on **every** call **and produced no `IRP_MJ_SET_INFORMATION`
at all** -- `grep -c 'entry major=6'` on the whole session is **0**, against 63 creates -- so the
probe was not measuring the driver.  Finding out why turned out to be the round's main result, and
it is a fact about ReactOS 0.4.16's I/O manager that no amount of driver code changes.

### (1) The name form is the whole story, and the guest's own FAT proves it

ReactOS 0.4.16's `NtSetInformationFile` (`ntoskrnl/io/iomgr/iofunc.c:3096`) branches on the *first
character of the target name* (`:3378`):

```c
    else if (FileInformationClass == FileRenameInformation ||
             FileInformationClass == FileLinkInformation ||
             FileInformationClass == FileMoveClusterInformation)
    {
        ...
        /* If we got fully path OR relative target, attempt a parent directory open */
        if (RenameInfo->FileName[0] == OBJ_NAME_PATH_SEPARATOR || RenameInfo->RootDirectory)
        {
            Status = IopOpenLinkOrRenameTarget(&TargetHandle, Irp, RenameInfo, FileObject);
            if (!NT_SUCCESS(Status)) { Irp->IoStatus.Status = Status; }
            else { Status = IoCallDriver(DeviceObject, Irp); }
        }
        else
        {
            /* Call the Driver */
            Status = IoCallDriver(DeviceObject, Irp);
        }
    }
```

`IopOpenLinkOrRenameTarget` (`:867`) opens the **target** through the filesystem with
`IO_OPEN_TARGET_DIRECTORY` (`:933`, `:951`), and the driver is only called if that open succeeds:

```c
    /* And open its parent directory
     * Use hint if specified
     */
    ...
        Status = IoCreateFile(&TargetHandle, DesiredAccess | SYNCHRONIZE,
                              &ObjectAttributes, &IoStatusBlock, NULL, 0,
                              FILE_SHARE_READ | FILE_SHARE_WRITE, FILE_OPEN,
                              FILE_OPEN_FOR_BACKUP_INTENT, NULL, 0,
                              CreateFileTypeNone, NULL,
                              IO_FORCE_ACCESS_CHECK | IO_OPEN_TARGET_DIRECTORY | IO_NO_PARAMETER_CHECKING);
    if (!NT_SUCCESS(Status))
    {
        return Status;
    }
```

`IO_OPEN_TARGET_DIRECTORY` is `0x0004` (`sdk/include/xdk/iotypes.h:7355`) and **neither of the two
files that implement the create and set-information paths here compares it**:
`iomgr/file.c` tests create options against `IO_FORCE_ACCESS_CHECK` (`:410`, `:446`, `:3306`) and
`IO_NO_PARAMETER_CHECKING` (`:2582`), and neither file mentions it.  (A grep of the whole tree was
not run; the two files are the ones the create path is in, and the trace below is the measurement.)  So the
"open its parent directory" is a plain open of the *target name*, and the driver is called exactly
when that open succeeds.  Three consequences, each visible in the trace rather than argued:

| target name | what the trace shows | the caller gets |
| --- | --- | --- |
| no leading separator (`"a1.txt"`) | `create` source -> `major=6` | the driver's status |
| leading separator (`"\b.txt"`) | `create` source -> `major=5` (the helper's query) -> **no target open, no `major=6`** | `0xc0000034` |
| full NT path (`"\??\D:\m2.txt"`), target missing | `create` source -> `major=5` x2 -> `create` target that never completes -> no `major=6` | `0xc0000034` |
| full NT path, **target exists** | ... -> `create` target **completes** -> `major=6` | the driver's status |

The fourth row is the one that matters, and it is the name form Win32 actually sends:
`MoveFileWithProgressW` (`dll/win32/kernel32/client/file/move.c`) converts both paths with
`RtlDosPathNameToNtPathName_U` (`:753`, `:855`) and fills the structure at `:929-938` with
`RenameInfo->RootDirectory = NULL`, `RenameInfo->FileName = NewPathU` (i.e. `\??\X:\...`) and the
class `FileLinkInformation` when `MOVEFILE_CREATE_HARDLINK` is set, `FileRenameInformation`
otherwise.

**That this is ReactOS and not the driver is measured, not assumed.**  The control is the guest's
own FAT system volume, in the same boot:

```
C:\Documents and Settings\Administrator>echo hello > C:\t1.txt

C:\Documents and Settings\Administrator>ren C:\t1.txt t2.txt
C:\t1.txt -> C:\t2.txt
MoveFile() failed. Error: 2
    0 files renamed
```

and `dir C:\t*.txt` still lists `8 t1.txt`.  `ren` on **FAT**, whose driver this project has never
touched, fails the same way: renaming to a name that does not exist yet cannot reach *any*
filesystem on this guest, because the I/O manager has to open the new name before calling one.

So the served arms can only be measured with a target name that has **no leading separator** --
legal NT (a rename name with `RootDirectory == NULL` is volume-relative) and the form the driver's
`to_f2fs_path` reduces to `/name`.  It is not a form any Win32 API produces.  Where a second name
form could be measured it is reported beside the first; the table says `--` where a caller's form is
not applicable to that item.

### (2) The seven items

Two probes: **VP18** ran all of them and wrote its transcript to `D:\vp18.log` in one `WriteFile`
(read back on the host with `f2fsnt cat`, so the statuses are text rather than OCR); **VP19**
repeated four of them with fresh names with short output, so the follow-up is on screen; **VP17**
was the first, wrong attempt and is kept.  `N` = no leading separator, `L` = leading `\`, `F` = full
NT path.

| # | item | form N | form L / F | follow-up, measured |
| --- | --- | --- | --- | --- |
| 1a | `rename D:\a.txt -> "a1.txt"` | **`0x00000000`** | L `0xc0000034`, never reached the driver | `a1.txt` = `SOURCE-A-aaaa` MATCH, `a.txt` ABSENT, root listing 8 entries |
| 1b | `rename a1.txt -> "sub\a.txt"` | **`0x00000000`** | L `0xc0000034` | `sub\a.txt` = `SOURCE-A-aaaa` MATCH, old name ABSENT, `dir D:\sub` shows it, `type D:\sub\m1.txt` prints `MOVE-ME-1111` |
| 2 | `sub\a.txt -> "b.txt"`, `ReplaceIfExists = FALSE` | **`0xc0000035`** `STATUS_OBJECT_NAME_COLLISION` | -- | `b.txt` still `TARGET-B-bbbb` MATCH, `sub\a.txt` still `SOURCE-A-aaaa` MATCH |
| 3 | the same, `ReplaceIfExists = TRUE` | **`0x00000000`** | -- | `b.txt` now `SOURCE-A-aaaa` MATCH, `sub\a.txt` ABSENT |
| 4 | `b.txt -> "b.txt"` | replace=0 **`0x00000000`**, replace=1 **`0x00000000`** | L `0xc0000034` | file still present with its bytes after both |
| 5 | hard link `b.txt -> "linked.txt"` | **`0x00000000`** | L `0xc0000034` | both names read `SOURCE-A-aaaa`; the host's `links=2` was read from a second pair made on the remounted volume (`/m2.txt`, `/m2link.txt`, **ino=9 links=2**), because VP19's replacing rename later unlinked one of VP18's two names |
| 6 | hard link a directory, `sub -> "dirlink"` | **`0xc0000002`** `STATUS_NOT_IMPLEMENTED` | -- | `dirlink` ABSENT, console alive, no assert |
| 7 | relative open (`RelatedFileObject` non-null, name `"inner.txt"`) | **`0xc0000002`** `STATUS_NOT_IMPLEMENTED` | -- | control absolute open of `D:\sub` = `0x00000000` in the same breath |

Transcribed from `boot2-vp19.png` (VP19, on screen):

```
=== vp19: the four items again, short enough to check on screen ===
  b.txt before: len=14 "SOURCE-A-aaaa|"
[1b] rename m1.txt -> sub\m1.txt      st=0x00000000 SUCCESS
[2]  link.txt -> b.txt  replace=0    st=0xc0000035 COLLISION, AS EXPECTED (want 0xc0000035)
  b.txt after the refused replace (must be untouched): len=14 "SOURCE-A-aaaa|"
[3]  link.txt -> b.txt  replace=1    st=0x00000000 SUCCESS
  b.txt after the replace (must hold link.txt's bytes): len=15 "LINK-ME-424242|"
  link.txt (must be gone): ABSENT (err=2)
[4a] hello.txt -> hello.txt replace=0 st=0x00000000 SUCCESS
[4b] hello.txt -> hello.txt replace=1 st=0x00000000 SUCCESS (the unlink-then-rename path)
  hello.txt after two self-renames (must still be here): len=16 "F2FS-ON-NT hello"
=== done ===
```

Item 4 matters most of the four: with `ReplaceIfExists` set, `perform::rename` unlinks the target
before renaming onto it, so an unguarded implementation deletes the very entry it is about to move.
The self-check comes first (`perform.rs:380-395`, "handled before the replace logic"), and the file
survives with its bytes.

The link count, from the host, on the volume extracted after the third boot:

```
$ f2fsnt ls -R vol3-after-boot.img
-rw-rw-r--           15 ino=7      links=1   /b.txt
-rw-r--r--         5805 ino=5      links=1   /vp18.log
-rw-rw-r--           16 ino=6      links=1   /hello.txt
-rw-rw-r--           17 ino=9      links=2   /m2link.txt
-rw-rw-r--           17 ino=9      links=2   /m2.txt
drwxrwxr-x         4096 ino=10     links=2   /sub
-rw-rw-r--           16 ino=11     links=1   /sub/inner.txt
-rw-rw-r--           13 ino=8      links=1   /sub/m1.txt
-rw-rw-r--           14 ino=4      links=1   /linked.txt
```

`links=2`, one inode, two names.  The inode numbers are a second witness for the renames themselves,
against the pristine table (`/a.txt` 4, `/b.txt` 5, `/hello.txt` 6, `/link.txt` 7, `/m1.txt` 8,
`/m2.txt` 9, `/sub` 10, `/sub/inner.txt` 11):

* the file that started as `/a.txt` is **ino 4** at the end, under `/linked.txt`, after
  `a.txt -> a1.txt -> sub\a.txt -> b.txt` (the replacing rename) and one link;
* `/sub/m1.txt` is **ino 8**, the pristine `/m1.txt` inode, moved across a directory;
* `/hello.txt` is still **ino 6** after two self-renames;
* `/b.txt` is **ino 7** -- the pristine `/link.txt` inode, which took the name `b.txt` in VP19's
  replacing rename -- while `/linked.txt` is ino 4, the inode that started as `/a.txt`; the two
  names hold different files (15 and 14 bytes), which is what the last two renames left.

A rename moves the dentry and keeps the inode; a link adds a dentry and raises `i_links`.  That is
the core shape, and now it has been produced by a kernel.

### (3) `MoveFile` is class 10, `MOVEFILE_CREATE_HARDLINK` is class 11, and both fail above the driver

The brief asked whether `MoveFile` maps to class 10.  It does (`move.c:936`), and
`MOVEFILE_CREATE_HARDLINK` maps to class 11 -- but every call in the probe failed:
`MoveFileA("D:\m1.txt","D:\m3.txt")`, `MoveFileA(m1 -> m2)` with an existing target, and
`MoveFileExA` with `MOVEFILE_REPLACE_EXISTING` and with `MOVEFILE_CREATE_HARDLINK` all returned
FALSE, and `m1.txt`/`m2.txt` kept their bytes in every case.  `GetLastError()` was **0**, not a
Win32 error, because the probe clears it first; VP17's `Error: 2` was stale state from an earlier
call, which is worth writing down because it looks like evidence.

The two `MoveFile` calls whose target **existed** did reach the driver -- `major=6` after the
helper's target open -- and the driver answered **`0xc000003a`** `STATUS_OBJECT_PATH_NOT_FOUND`:

```
f2fs.sys: create resolved text='/m1.txt' disposition=1     <- the source, opened by the caller
f2fs.sys: create completing ino=8 action=1
f2fs.sys: entry major=5 irql=0                             <- kernel32's FileAttributeTag query
f2fs.sys: entry major=5 irql=0                             <- the helper's IopGetBasicInformationFile
f2fs.sys: create resolved text='/m2.txt' disposition=1     <- the helper opening the TARGET
f2fs.sys: create completing ino=9 action=1
f2fs.sys: entry major=6 irql=0                             <- the rename IRP, finally
```

That status is the driver's own: `to_f2fs_path("\??\D:\m2.txt")` is `/??/D:/m2.txt`, whose parent
`/??/D:` does not exist.  Handing the same name to class 10 directly (VP18 `[9]`) returns the same
`0xc000003a`, so the identification does not rest on the order of events.  **A Win32 rename onto an
existing name therefore arrives at this driver and is refused because of the name form**; on the
same guest `ren` to a *new* name never arrives at any filesystem at all, which is the FAT control
above.

### (4) The guest's own view

`sc query f2fs` in the boot that ran all of it: `TYPE : 2 FILE_SYSTEM_DRIVER`,
`STATE : 4 RUNNING`.  After the probe, from the command prompt:

```
<dir D:\>      5 File(s)  5,867 bytes, 3 Dir(s) 241,172,400 bytes free
<dir D:\sub>   inner.txt 16, m1.txt 13   (2 File(s))
<type D:\sub\m1.txt>   MOVE-ME-1111
<type D:\b.txt>        SOURCE-A-aaaa
<type D:\linked.txt>   SOURCE-A-aaaa
```

and the third boot mounted the volume again after that session and listed the post-rename tree
(`b.txt 15, vp18.log 5,805, hello.txt 16, m2.txt 17, sub, linked.txt 14`), then made the link pair
and read both names back as `MOVE-TARGET-2222`.

The Win32 command, on this volume, in the same boot as the successful direct calls:

```
C:\Documents and Settings\Administrator>ren D:\hello.txt hello2.txt
D:\hello.txt -> D:\hello2.txt
MoveFile() failed. Error: 2
    0 files renamed

C:\Documents and Settings\Administrator>dir D:\*hello*
10/28/2026  02:07 AM                16 hello.txt
```

`hello.txt` untouched, nothing renamed -- the same output as the FAT control, for the same reason.

### (5) The volumes

Three boots, three volumes (`fs.img` pristine for boot 1, `fs2.img` pristine for boot 2, the same
`disk13.img` remounted for boot 3), every extracted partition `cmp`-verified against its disk's
partition range, every boot ended by `system_powerdown` and every log carrying
`f2fs.sys: clean shutdown; volume marked clean` then `Entering sleep state S5`.

| volume | `f2fsnt check` | `fsck.f2fs -f` |
| --- | --- | --- |
| `fs.img`, `fs2.img` pristine | no problems, 9 inodes / 8,297 / 11 | state **181**, ten `[Ok..]` |
| `vol-after-boot.img` (boot 1) | **no problems**, 10 / 14,042 / 14 | state **105**, ten `[Ok..]`, hard-link count `0x0` |
| `vol2-after-boot.img` (boot 2) | **no problems**, 9 / 14,088 / 13 | state **105**, ten `[Ok..]`, hard-link count `0x0` |
| `vol3-after-boot.img` (boot 3, final) | **1 problem**: `/m2link.txt: inode 9 is reachable twice` | state **105**, ten `[Ok..]`, **`Hard link checking for regular file [Ok..] [0x1]`** |

**No rename left the volume dirty**: across the two sessions the probes applied five renames,
had four refused, and performed four self-renames as no-ops -- and `f2fsnt check` says `no problems
found` and `fsck.f2fs` says state 105 with every line `[Ok..]`.  No `[ASSERT]`, no `has wrong ext`,
in any of the six transcripts.

**The final volume carries one hard link and the reference checker accepts it**:

```
[FSCK] Hard link checking for regular file            [Ok..] [0x1]
[FSCK] valid_node_count matching with CP (de lookup)  [Ok..] [0x9]
[FSCK] valid_inode_count matched with CP              [Ok..] [0x9]
```

`[0x1]` is fsck counting the one inode with two names, and it is `[Ok..]`.  `f2fsnt check`, by
contrast, reports **`problem: /m2link.txt: inode 9 is reachable twice`**.  That is **a defect in our
own audit tool, not in the volume**: `check` walks the tree with one `seen: BTreeSet<u32>` shared by
every inode and reports a second visit as a problem (`crates/f2fs-cli/src/lib.rs:683-690`).  The
guard is right for a directory loop -- a directory must have one parent -- and wrong for a regular
file with `i_links = 2`.  Its own host test (`a_hard_link_reproduces_the_shape_sload_writes`) makes a
link and requires only `fsck.f2fs` to accept it, which is why the false positive was never caught.
Consequence, stated plainly: **`f2fsnt check` cannot report "no problems" on any volume that has a
hard link**, so the round's own cleanliness criterion cannot be satisfied on the volume that carries
item 5 -- the reference checker is what says that volume is valid.

### (6) Three things that surprised the round

1. **A link onto an existing name answers `0xc0000002` `STATUS_NOT_IMPLEMENTED`, not
   `STATUS_OBJECT_NAME_COLLISION`.**  Measured (`[5b]`), and the mechanism is in the core:
   `prepare_dentry` refuses a taken name with `Error::unsupported("a file with that name already
   exists")` (`mutate.rs`), which `ntstatus_for` maps to `NOT_IMPLEMENTED`.  The NT layer's host test
   accepts either status (`.or(Err(status::STATUS_NOT_IMPLEMENTED))`), so nothing catches it.  A
   caller cannot distinguish "the name is taken" from "this driver cannot link at all".
2. **Files created through the driver get a fixed, wrong timestamp.**  `dir` shows `10/13/2026
   11:34 AM` for `vp18.log` and `11/34/2026 11:34 AM` for `vp17.log`, and `f2fsnt stat` reads the
   stored value `1791916481` = **2026-10-13 18:34:41 UTC** for *both* -- two files created an hour
   apart, with the same mtime, about 14.6 days before the boot rather than the current time.  (The
   guest's own clock runs at UTC-7, which is why `dir` prints `11:34 AM` for it; `11/34` is the same
   value rendered with a nonsense day, and that rendering differed between the two boots.)  A link
   does not touch the inode's mtime at all: `/m2link.txt` still carries sload's `1793178475`.  Not
   chased -- it is neither a rename nor a link -- but it is on the volume and the next round should
   not have to rediscover it.
3. **The probe's own log file was a clean write-path check in passing.**  5,805 bytes written in one
   `WriteFile` to `D:\vp18.log` and read back byte-exact by `f2fsnt cat` on the host, on a volume
   that had just taken eight dentry writes -- and the checkpoint's `valid_block_count` moved with it
   (0xd) without a complaint from either checker.

### What this round proves, and what it does not

It proves:

* **`FileRenameInformation` and `FileLinkInformation` run on a kernel and do what the core says.**
  Rename within a directory, rename across directories, a collision refused with `0xc0000035` and
  the target untouched, a replacing rename that publishes the source's bytes and removes the source,
  a name renamed onto itself with and without `ReplaceIfExists`, a hard link that produces one inode
  with `links=2` and two readable names, and a directory link refused with `0xc0000002` -- all
  measured on the guest and confirmed from the host by inode number, size and bytes.
* **The refusal paths refuse cleanly.**  Items 6 and 7 return statuses, the console comes back, no
  assert, and no fault marker appears in any of the three serial logs.  The relative open is refused
  **before the driver prints anything** -- the trace shows `entry major=0` with no `create ...` lines
  after it, which is `dispatch.rs`'s related-file check doing its job.
* **Renames and the link leave the volume valid.**  `f2fsnt check` finds nothing after the rename
  session; `fsck.f2fs` reports state 105, ten `[Ok..]`, and counts the hard link (`[0x1]`) as valid.
* **The reachability rule is ReactOS's, not the driver's.**  `MoveFile` on FAT fails identically in
  the same boot, and the branch and the flag are quoted from the guest's own kernel source.

It does **not** prove:

* **that `ren`, `move`, or `MoveFileEx` work with this driver on any system.**  On this guest they
  cannot reach any filesystem for a new name, and for an existing name they reach this driver with a
  name form it answers `0xc000003a` to.  Whether Windows behaves as ReactOS does is unmeasured --
  only ReactOS 0.4.16 was driven.
* **that a rename onto an existing name would work on FAT on this guest.**  The FAT control covers
  the *new-name* case.  The interesting half -- the helper's target open succeeding and fatfs being
  asked to rename a full NT path -- was not run, and it is the one that would say whether
  `\??\X:\...` in `FILE_RENAME_INFORMATION` is a name a filesystem is expected to consume.
* **that the `IO_OPEN_TARGET_DIRECTORY` analysis is the whole mechanism.**  It is quoted and
  consistent with every trace, but `IO_OPEN_TARGET_DIRECTORY` could also be honoured somewhere in
  `IoCreateFile`'s path that was not fetched; what *is* measured is the trace, and for a name
  starting with `\` the trace shows the helper's query and then no target open at the driver and no
  `major=6` at all.
* **anything about the class by trace.**  The driver still does not print the information class, so
  class 10 and class 11 are bound by the call that precedes the request, as in the ninth round.
* **that `f2fsnt check` is right about anything else it reported** -- it said "no problems" on two
  volumes and one false positive on the third; only `fsck.f2fs` was the reference.

### Artifacts

All under `/var/tmp/vm-work11/`, this round's own directory; `/var/tmp/vm-work3/` through `vm-work10/`
were read and not written.  `src-head/` is a `git archive 570c94c` export, the tree the booted image
was built in.

The image is `3e95345987e751f6bd78923bdd88b36f18cc733114fe4d79f889a2a06800dfbc`, 1,034,546 bytes,
built at `570c94c` with `OPT_LEVEL=0 JOBS=2 ./scripts/build-driver.sh i686` -> `DRIVER IMAGE OK`,
17 `ntoskrnl` imports, and the guest's own `dir` of the copied file reads the same 1,034,546.  The
same commit built in the working tree is `50d63316...` with the same size and, `cmp -l` says, **6
differing bytes** at offsets 137/138, 217/218 and 751109/751110 -- the COFF `TimeDateStamp`, the PE
`CheckSum` and the export-directory timestamp.  A concurrent session committed five commits during
the round (`HEAD` became `b415144`) touching only `set_security`/`query_security` and
`security.rs`; `perform::rename`, `perform::link`, `dispatch.rs` and `classes.rs` are byte-identical
between the two revisions (`fn-rename-570c94c.rs` vs `fn-rename-HEAD.rs`), so the measurement is
about the current rename/link code.

* the images and their builds: `cdroot/F2FS.SYS`, `build-head-driver.log`, `build-driver.log`,
  `build-head.txt`, `build-sha256.txt`, `build-cli.log` (the `f2fsnt` used for every host check);
* the volumes: `fs.img` (`891ca260...`, pristine) and `fs2.img` (`14890abd...`, pristine),
  `disk12.img` and `disk13.img` (256 MB MBR, partition `2048..524287`, their ranges `cmp`-identical
  to the volume images), `vol-after-boot.img`, `vol2-after-boot.img`, `vol3-after-boot.img`, each `cmp`-verified against its
  disk's partition range; the overlays `reactos12.qcow2`, `reactos13.qcow2`, `reactos14.qcow2` on
  `/var/tmp/vm-work2/reactos.img`;
* every verdict: `host-check-pristine.txt`, `host-check-pristine2.txt`, `host-check-after-boot1.txt`,
  `host-check-after-boot2.txt`, `host-check-after-boot3.txt`, `host-ls-*-R.txt`, `host-stat-b.txt`,
  `host-stat-linked.txt`, `fsck-pristine.txt`, `fsck-pristine2.txt`, `fsck-after-boot1.txt`,
  `fsck-after-boot2.txt`, `fsck-after-boot3.txt`, `mkfs*.txt`, `sload*.txt`;
* the guest traces: `serial.log` (1,631 lines, **0** `major=6`), `serial2.log` (2,495 lines, **17**),
  `serial3.log` (677 lines, 1), `setinfo-census-boot1.txt`, `setinfo-census-boot2.txt`, and the five slices that bind each
  status to its layer: `trace-formN-direct.txt`, `trace-formL-helper-fails.txt`,
  `trace-formF-target-missing.txt`, `trace-formF-target-exists.txt`, `trace-relative-open.txt`;
* the transcripts: `vp17-log-boot1.txt`, `vp18-log-boot2.txt`, read back from the volumes with
  `f2fsnt cat`; the screenshots quoted are `boot-scstart.png`, `boot2-fat-ren.png`,
  `boot2-vp18-end.png`, `boot2-checks.png`, `boot2-vp19.png`, `boot2-dir-sub.png`,
  `boot2-ren-win32.png`, `boot2-scquery.png`, `boot3-remount.png`, `boot3-vp20.png`,
  `boot3-link-checks.png`, with the crops `crop-dir-after.png` and `crop-vp17-item9.png`;
* the probes, scratch and not repo code: `vp17.c`/`VP17.EXE` (the wrong first attempt, kept),
  `vp18.c`/`VP18.EXE` (both name forms, transcript to the volume), `vp19.c`/`VP19.EXE` (four items
  again, short output), `vp20.c`/`VP20.EXE` (the link pair for the count), `drive11.py` (monitor
  driver: keyboard and screendump, ninth round's with `BASE`/socket changed);
* the data CDs: `drv20.iso`, `drv21.iso`, `drv22.iso`, `drv23.iso`, `drv24.iso`, hashed with the
  probes in `iso-hashes.txt`;
* the reference source quoted: `ros-iofunc.c` (`b59c52b1...`, ReactOS 0.4.16
  `ntoskrnl/io/iomgr/iofunc.c`), `ros-iomgr-file.c` (the same version's `iomgr/file.c`),
  `ros-move.c` (`eb8ba79f...`, `dll/win32/kernel32/client/file/move.c`), `ros-iotypes.h`
  (`IO_OPEN_TARGET_DIRECTORY 0x0004` at :7355);
* `hashes.txt` indexes every other file here with its `sha256`, and the `*-sha256*.txt` files are the
  same data split by group.

## What this evidence does *not* cover

**This file is a log, not a summary.**  Each dated section describes one round and is written in that round's
present tense, so a defect it calls open may have been fixed by a later section.  Where a fix landed after the
evidence, the section says so; where a claim was refuted, the refutation is next to it.  Read the last section
first if you want the current state, and `STATUS.md` if you want the state rather than the history.

What is open **as of the seventh round (2026-10-28)**:

* **One directory-path mismatch fixed and still owed a guest measurement** (sixth round, above): a first
  query with `FileName = NULL`, which NT defines as "no filter", was read as an empty pattern and
  returned nothing.  `27fd6e8` reads a zeroed slot as "no filter"; the seventh round's image contains
  that fix but the round was single-question and did not run the `NULL` scenario, so it has not been
  measured on a guest.  It does not loop and is not reachable from `dir` or `FindFirstFile`, and it
  predates `e709304`.  (This list is the **seventh** round's; the eighth round, below, measured the
  null case -- `STATUS_SUCCESS`, `Information = 752`, seven records -- and found that the fifth round's
  probe G had in fact passed a pointer to an uninitialised `UNICODE_STRING`, so the null pointer had
  never reached the driver before that boot.)
  (The other one -- a pattern matching nothing answering `STATUS_NO_MORE_FILES` instead of
  `STATUS_NO_SUCH_FILE` -- is fixed in `7eacca4` and **confirmed in the seventh round**: the initial
  empty query now reaches Win32 as `ERROR_FILE_NOT_FOUND` (2), while a continuation past the end still
  answers 18 in the same boot.)
* **Windows.**  ReactOS is the only NT-family kernel this driver has ever run on.  No Windows kernel has
  loaded it, and the `IRP_DEFER_IO_COMPLETION` behaviour that completion depends on is measured on ReactOS
  and inferred -- not verified -- for Windows.
* **A probe with an exception frame.**  Two places dereference a caller-supplied pointer with no handler
  around it: `SET_SECURITY`'s descriptor (measured: ReactOS passes the raw user pointer in
  `Parameters.SetSecurity.SecurityDescriptor`, `file.c:1837`) and the directory pattern's `Buffer`, whose
  guard proves only that the pointer is non-null and aligned.  An aligned-but-unmapped misread still faults
  in kernel mode.  `ProbeForRead` alone does not help -- it raises, and an unhandled raise is the same
  bugcheck -- so the answer is a `__try`/`__except` frame, which is a shim and a decision rather than a line.
* **The security handlers on a guest.**  `QUERY_SECURITY`/`SET_SECURITY` call `SeAccessCheck` and the
  descriptor round-trips on the host; the handlers themselves have never been exercised on ReactOS.
* **Write-back.**  Implemented and tested, and **not selectable**, because it needs one writer shared by
  every mutating path and the create path still opens its own.  `docs/roadmap.md` names the refactor.
* **Reads larger than one buffer.**  The largest file read through the driver on a guest is 6050 bytes; a
  read that crosses a 64 KiB boundary or spans many blocks is unmeasured.
* **Deletes that are hard.**  A non-empty directory, a read-only file, and a file another handle holds open
  are all untested.  `FileRenameInformation` was **refused** until `26c0908`, on the claim that
  `FILE_RENAME_INFORMATION` "is not declared in the headers this project measures against" -- which is
  false: `ddk/ntifs.h:3125` declares it, `ntddk.h` (the one header the offsets probe included) does not,
  and nobody checked.  The class is served now and the structure is measured like the rest; **no guest has
  run a rename**, so the served path is host-tested only.
* **A volume that takes a create-with-content and an in-place overwrite in one session** and is then handed
  to `fsck.f2fs`.  Each has been done separately and each left the volume clean; the combination is the
  round nobody has run.
* **The core's own gaps**, which no amount of guest testing closes: roll-forward recovery (an in-place
  dentry whose node id the surviving checkpoint no longer maps is not reconciled) and a third level of
  indirect nodes (refused rather than approximated, which puts the ceiling at 4 GiB).

## 2026-10-28, the LiberNT round: the live medium never reaches a prompt, and the F2FS disk is not the reason

The tenth round's harness was pointed at **LiberNT**, the ReactOS-derived tree that `scripts/torture/README.md`
describes building.  A boot CD exists (`/var/tmp/libernt-src/output-GCC-i386-debug/bootcd.iso`,
423,624,704 bytes, `96d01226ef2765282f60f6d8edccceb9053e1892243e1139c032f83d047494bd`).  This round asked one
thing of it: **does it reach a prompt, and can `f2fs.sys` load and mount a volume there?**  The answer is that
no prompt is reachable, eight boots deep, and every measurement that could blame the driver does not.

The driver was built from HEAD `7a5562c5f96021f019760b9c2db1441b8733f88f` with `OPT_LEVEL=0 JOBS=2
./scripts/build-driver.sh i686`, `DRIVER IMAGE OK`, 17 `ntoskrnl` imports, 1,065,443 bytes,
`d2f6dd96330614afa4f1f096d2e3069a62b1f25a4ef44173c004bbbbc960d016`.  The probe is `probe.c`, plain C,
`-static`: `GetFileAttributesA`, `CreateFileA`, `ReadFile` with every status printed, `FindFirstFileA` on the
parent, and a `GetLogicalDrives` listing.  The volume is 256 MiB of MBR disk with one partition at LBA 2048 +
522,240 sectors, `mkfs.f2fs 1.16.0` (label `LIBERNT-RUN`) + `sload.f2fs` of `hello.txt` (17 bytes) and
`sub/note.txt` (57 bytes); partition `cc1ecbc3166e6f9f03bef0cefbca0ae935411c9aa7dfbc6e10490b956ea7c9b9`,
**identical before the first boot and after the last**.

What happened, in eight boots, `-enable-kvm -M pc -smp 1 -boot d`, VNC `:25`, own monitor socket:

| drives | RAM | entry | result |
| --- | --- | --- | --- |
| F2FS disk + tools CD | 1024 | default | `0x0000001E` bugcheck in `fastfat.sys`, ~15 s in |
| the ISO alone | 1024 | default | **the same bugcheck** |
| F2FS disk + tools CD | 2048 | default | **the same bugcheck** |
| F2FS disk + tools CD | 512 | default | frozen on the boot logo after the RAM disk was built |
| F2FS disk + tools CD | 1024 | `Boot without RAM disk with debugging` | kernel boots, GUI half-starts, no shell |
| the same + `Safe mode with command prompt` | 1024 | | `0x0000007B` INACCESSIBLE_BOOT_DEVICE |
| F2FS disk + tools CD | 1024 | `Boot with debugging` | the assert, readable |

The bugcheck screen, verbatim, on the boot that had our disk attached:

```
*** STOP: 0x0000001E (0x80000003, 0x80650934, 0xC0C68004, 0x00000000)
Backtrace:
#00 ntoskrnl.exe+0x250834
#01 ntoskrnl.exe+0x23260d
#02 ntoskrnl.exe+0x232a1a
#03 ntoskrnl.exe+0x22f0ef
#04 ntoskrnl.exe+0x9cdbd
#05 fastfat.sys+0x27a90
#06 fastfat.sys+0x27e56
#07 fastfat.sys+0x1109f
```

`0x80000003` is `STATUS_BREAKPOINT`, so this is a debug-build `ASSERT`, not a fault.  `fastfat.sys+0x27a90` is
the return address of the request-completion call in `FatCompleteRequest_Real` (disassembled out of the ISO's
own `fastfat.sys`, `30a72e162d205376428d3de7fe58359c5bd171ad9b17d7bbe660ed258dadff53`, ImageBase 0x10000; the
two inlined asserts in that function name `fatdata.c:758` and `fatdata.c:774`).  The boot option
`Startup options -> Boot with debugging` (`DEBUG DEBUGPORT=FILE DEBUGPORT=SCREEN`) puts the kernel debugger on
the screen and the assertion finally says what it is, at 14.3 s:

```
*** Assertion failed: Irp->Type == IO_TYPE_IRP
*** Source File: /ntoskrnl/io/iomgr/irp.c, line 1609

Break, Ignore, Terminate Process or Terminate Thread (bipt)? [bipt] ?
```

`IofCompleteRequest` is refusing an IRP whose `Type` is not `IO_TYPE_IRP`: a stale, freed or mis-typed IRP
reaches completion inside fastfat's own request path.  Answering `i` does not recover the boot -- the kernel
prints the prompt and then proceeds to `*** Fatal System Error: 0x0000001e` within half a second, so the
screen debug channel is output-only in practice.

**Why this is not ours, in three measurements rather than an argument.**  One: the ISO alone, with no F2FS
disk and no tools CD, produces the identical bugcheck -- same eight frames, only the stack address in the
third parameter moves (`0xC0CA7004`).  Two: on the path where the kernel does run (no RAM disk), it boots all
the way to SMSS and a desktop **with the F2FS disk on `ide0-hd1` the whole time**, and nothing in its log
mentions the disk, which is correct -- no driver claims it.  Three: the partition is byte-identical after
every boot, so the guest never wrote to it.  The crashing path is LiberNT's own live medium: FreeLoader builds
a 499,396,608-byte FAT32 RAM disk in RAM (4 KiB clusters, 121,681 clusters) and fills it from the ISO
(`RamDiskBuildWritableImage: formatting FAT32 (499396608 bytes)`), and the kernel's fastfat then trips over
an IRP-completion invariant on it.  Nothing in this round's media carries that path's weight.

The rest of the no-RAM-disk boot is worth recording because it is what "a desktop" means here -- the kernel
reached the window manager and this is all the session could say:

```
svchostexe - Application Error
The application failed to initialize properly (0xc0000022). Click on OK to terminate the application.
```

with `win32ss/user/ntuser/sysparams.c:2636 err: UserSystemParametersInfo called without active window
station, and it requires an interactive one` four times behind it.  `0xc0000022` is `STATUS_ACCESS_DENIED`
with a read-only CD as the system volume, and **no interactive window station means no keyboard focus for a
GUI shell**: no `cmd`, no `sc`.  Adding `Safe mode with command prompt` -- the only route to cmd.exe as the
shell -- gives `*** Fatal System Error: 0x0000007b (0xC0807F9C 0xC0000034 0x00000000 0x00000000)` instead,
because SafeBoot blocks the storage stack the CD boot volume needs.

**The mode LiberNT itself recommends was not measured.**  Its own boot menu prints

```
BIOS boot is not maintained and may crash. Use UEFI with CSM disabled.
```

and the ISO ships exactly one EFI loader, `/efi/boot/bootia32.efi` (1,466,064 bytes) -- 32-bit UEFI, to match
the i386 kernel.  This host has only X64 OVMF (`ovmf 2025.11-3ubuntu7.3`), and `apt-get download qemu-efi-i386`
answers `E: qemu-efi-i386 paketi bulunamadı`; installing system firmware is outside a round's permission.  So
the one path LiberNT says to use is the one path this host cannot take, and the warning on their menu predicts
the class of failure that was hit.

**What was never reached, precisely.**  `sc` was never typed at -- whether LiberNT's shell has it, and whether
its SCM will load a service created at runtime (the thing that made ReactOS's live environment refuse,
above), is unmeasured.  `dir D:\` never ran.  `probe.exe` never ran: no `GetFileAttributesA`, no read, no
`D:` letter -- its output is not "failed", it does not exist.  The driver image was never handed to the
loader, so the 17-import link argument checked against LiberNT's own `ntoskrnl.spec` stays the only evidence
that it *could* load.

One host hazard belongs next to trap 1: `pkill -9 -f '^qemu-system-i386'` kills **every**
`qemu-system-i386`, and a torture round was running beside this one (`-vnc :23`).  Two early cleanups used
that pattern and very likely killed that round's VM mid-boot; from then on every shutdown went through the
monitor socket and the pid in `qemu-<tag>.pid`.  The artefact set, including a small RFB client written
because QEMU's `screendump` needs a 2.3 MB Netpbm and the root filesystem was at 0 bytes free for part of the
round, is `/var/tmp/libernt-run/` (`REPORT.md`, `hashes.txt`).  It is not committed.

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

## 2026-10-28, the write-back round: 26 of 26 in phase, 26 of 26 out, and every digest agrees

The first round in which write-back mode passed every measure it changes. Run `wb-r38/run-20261028T164705Z`,
driver built at `d4df302` from a clean tree, `--write-mode 1`, dataset 26 files / 244,566 bytes
(`--many 3 --max-size 65537`), two boots of 41 s each, both shut down cleanly, zero assertions.

| measure | write-back (this round) | the round before the two fixes |
| --- | --- | --- |
| guest copy in, content compared | **26 ok, 0 failed**, 244,566 bytes, 2.79 s | 1 ok, 25 failed |
| guest copy out, content compared | **26 ok, 0 failed**, 244,566 bytes, 5.13 s | 26 "ok" -- a zeros copy matching a zeros source |
| `verify.py` on d-after1, twice | **pass, pass** -- 26 files, every digest matches | fail, fail |
| `verify.py` on d-after2, twice | **pass, pass** | fail, fail |
| `verify.py` on e-after2, twice | **pass, pass** | fail, fail |
| `fsck.f2fs` on d-after2 | state 105, 10 checks, 2 not-ok (`0x75`) | identical |

The two not-ok `fsck` lines (`SIT valid block bitmap checking`, `valid_block_count matching with CP [0x75]`)
are **not** write-back's: the write-through control round `torture-work/run-20261028T140250Z` and write-back
`wb-r30` both print the same two lines with the same count. That is an older accounting defect, unrelated to
this mode, and it was not made worse.

The mode itself was verified in the guest, not inferred: `C:\REGSET.LOG` in each boot's system image records
`REG ADD EXIT 0` and the readback `WriteBack REG_DWORD 0x1`, and `sc start f2fs` reports `STATE 4 RUNNING`.

Two defects were fixed between the failing round and this one, both of the same shape -- a write-back session
reading state that its own deferred writes had not published:

1. `SetEndOfFile` decided "the file is shorter than requested" from a fresh mount, so the length the caller had
   just written read as an extension, and the extension zero-filled every file. Its `win32=87` refusal is what
   the probe recorded as a warning while the damage happened. Payloads were intact at the previous addresses
   (5639 vs 5640 for `size-4096.bin`; 5723..5739 vs 5740..5756 for `size-65537.bin`) and the orphaned blocks
   are the `0x75`-style leak the accounting check reports.
2. The session's view searched its NAT journal forwards, so after a second write to one file it resolved the
   inode to its state after the *first* write. That is why the failing round's only in-phase failure was
   `size-65537.bin` (one 64 KiB write plus a byte) and why every multi-block file failed the copy-out phase,
   which writes in 4096-byte chunks.

Two more defects were visible in that round, and the first reading of them -- "older than this work, outside the
mode" -- was **wrong in a way worth keeping**: they were both mine, they were mode-independent, and mode-independence
is not the same as irrelevance. `GetFileSizeEx` answered the create-time size on every handle (`answered=0`), and
`SetEndOfFile` returned `win32=87` on every file in both modes. Neither was a write-back question, and both were
still defects of this driver that no application could work around. They are fixed, and the next section is how.

All artifacts are under `/var/tmp/wb-r38/run-20261028T164705Z/` (regenerable with `scripts/torture/run.sh`);
the images are 267,386,880 bytes each and are not kept in the tree.

## 2026-10-28, the size and `SetEndOfFile`: both were the driver, and the log said so

The two defects the write-back round left behind, fixed and measured. Round `wb-r40/run-20261028T174924Z`,
write-back, same 26-file dataset: **`seteof_refused=0`** in both phases (was 26), 26 of 26 in, 26 of 26 out,
`verify.py` pass six times, clean shutdowns, zero assertions. Round `wb-r39` is where the size query was measured
working.

**The size.** `query_information` took `_device` and never looked at it: it served `FileStandardInformation` from
`FileFacts`, which is captured when the handle is opened, with a comment beside it saying "everything else is
honestly a snapshot". So a file created empty and then written answered `EndOfFile = 0` for the life of the handle.
`perform::file_facts` now takes the state and reads through `with_view` (the session's view when a writer is open),
and `query_information` re-asks it for the classes that carry a size. Measured in `wb-r39`: `size_query=ok
answered=3488 written=3488`, `answered=511 written=511`, `answered=1 written=1` -- the query and the write agree on
every file, where the round before said 0 for all of them.

**`SetEndOfFile`.** The serial log carries the driver's `DbgPrint` -- 1964 `f2fs.sys:` lines per boot -- and it had
been read in the wrong place (the probe's own output) all along. With traces on the path:

    eof: length=8   eof: size_hi=0   eof: ino=6   eof: want_lo=0   eof: current_lo=0   eof: noop=6

The handler ran and took its **success** path, twice per file, while Win32 still answered FALSE. ReactOS's
`SetEndOfFile` is three requests (`dll/win32/kernel32/client/file/fileinfo.c:943-1005`): query the position, set the
end of file, then set the **allocation** size. The first two were served; the third class was refused with
`STATUS_INVALID_INFO_CLASS`, which kernel32 reports as `win32=87`. That is also the round in which the data was
zero-filled while every call "failed" -- both were true, in that order: the end-of-file request did the damage, and
the allocation request discarded the result.

`FileAllocationInformation` (19, `ndk/iotypes.h:469`) is now acknowledged. The promise is deliberately weaker than
NT's and says so: blocks are allocated when written, F2FS has no reservation this could bind, so success means "the
file may grow to this size, allocated as it is written". A caller relying on the reservation to avoid a later
`ERROR_DISK_FULL` is not served yet. Refusing, which was measured, takes `SetEndOfFile` away from every application
and is worse.

**What made this slow, in one sentence**: the driver had a working trace log, the probes had two logs, and I was
reading the one that could not contain the answer -- then treating the absence of evidence as evidence of absence.
The two `win32=87`-shaped mysteries of the last ten rounds were a one-line class refusal and a snapshot nobody
refreshed.

## 2026-10-28, the ordinary-program suite: 30 of 31, and the five breakers it found

The copy-in/copy-out harness only ever *created* files.  An ordinary program also overwrites, appends, truncates,
renames, deletes and makes temporary files, and none of that was measured -- which is how a driver that zero-filled
every file on `SetEndOfFile` passed nineteen rounds of "26 of 26".  The probe now performs those operations on the
volume under test, in a directory it removes again, comparing **content** at every step (a length-only check is
what let the zeroing through).

Round `wb-r49/run-20261028T184703Z`, write-back, driver at `1f769fd`: **30 ok, 1 failed**, six host verifications
pass, both shutdowns clean, zero assertions.  What passes:

| operation | result |
| --- | --- |
| create + write 8192, read back, `GetFileSizeEx` | ok, size agrees |
| overwrite 4096 in the middle of an existing file | ok, the other half intact |
| append by seeking to the end | ok, size 12288 |
| truncate to 5000 | ok |
| truncate to zero then write again | ok |
| rename | ok |
| delete, and reopening it must fail | ok |
| append-mode handle (`FILE_APPEND_DATA`, no seek) | ok, two writes |
| `CREATE_ALWAYS` over an existing file | ok, emptied then written |
| rename **over an existing target** (the atomic-save idiom) | ok, the target holds the source's bytes |
| move between directories | ok |
| `RemoveDirectoryW` on a non-empty directory | ok, refused with `ERROR_DIR_NOT_EMPTY` |
| `RemoveDirectoryW` on an empty one | ok, and its blocks come back |
| `CopyFileW` | ok |
| `FILE_FLAG_DELETE_ON_CLOSE` temporary file | ok, gone after the last handle closed |
| `SetFileTime`/`GetFileTime` | ok to the second; sub-second truncation pinned |
| `LockFileEx`/`UnlockFileEx` | **fails win32=1 -- `IRP_MJ_LOCK_CONTROL` is not served** |

The five defects this suite found and that are now fixed, in the order they appeared:

1. **`SetEndOfFile` decided a file's length from a fresh mount**, so a deferred write looked like a zero-length
   file, the caller's size read as an extension, and the extension zero-filled every file.  (The write-back
   blocker; fixed before this suite existed, and this suite is what would have found it in 2026-10-27's terms.)
2. **`GetFileSizeEx` answered the create-time snapshot** on every handle.
3. **`SetEndOfFile`'s third request was refused**: ReactOS sends the position query, the end-of-file class, then
   `FileAllocationInformation`, and the driver did not serve the third -- so every `SetEndOfFile` failed with
   win32=87 after the request that did the work had succeeded.
4. **A rename's target is a directory the I/O manager opened**, passed as `Parameters.SetFile.FileObject`, with
   the caller's full path in `FileName`; and the open that produces it is marked `SL_OPEN_TARGET_DIRECTORY`, which
   `create` ignored.  Measured: the target's file object carried `d.bin`'s inode (a file, so "not a directory"),
   and a target that did not exist yet failed to open at all.
5. **`RemoveDirectory` was never wired to `Writer::rmdir`**, which had existed all along, and
   **`FileBasicInformation` had no arm at all**, so `SetFileTime`, `SetFileAttributes` and therefore `CopyFileW`
   failed with win32=87.

Two things remain, and neither is a data-correctness defect:

* **Byte-range locks.**  `LockFileEx` fails win32=1 because `IRP_MJ_LOCK_CONTROL` is not served.  An application
  that locks before writing (databases, some editors) cannot protect its updates.  ReactOS *does* export the whole
  FsRtl lock package (`FsRtlAllocateFileLock`, `FsRtlInitializeFileLock`, `FsRtlProcessFileLock`,
  `FsRtlUninitializeFileLock`, `FsRtlFreeFileLock`, `ntoskrnl.spec:202-327`), so the canonical implementation --
  one `FILE_LOCK` per file object, `FsRtlProcessFileLock` in the handler -- is available; it is a feature, not a
  repair, which is why it is recorded rather than rushed.
* **Sub-second timestamps.**  F2FS inodes carry a nanosecond field this writer does not populate, so a time set
  with 100 ns precision comes back to the second.  The probe pins that truncation instead of hiding it.

Still standing from earlier rounds and unchanged by this work: `fsck.f2fs` reports
`valid_block_count matching with CP [Fail] [0x75]` on the write-back volume *and* on the write-through control, so
it is an older accounting defect rather than a mode's.

### The scope of "30 of 31": no memory-mapped I/O, and why that is a constraint on the writer

Every operation in the suite above goes through `ReadFile`/`WriteFile`.  **No mapping was tested because none can
exist**: the driver never gives its file objects a `SectionObjectPointer`, and the kernel refuses to create a
section for such a file -- `ntsection.c:1495-1500` returns `STATUS_INVALID_FILE_FOR_SECTION` when
`File->SectionObjectPointer` is `NULL`.  So `CreateFileMapping` fails loudly, and executables cannot be loaded
from the volume either.  That is a capability the driver does not have, not a defect in the paths it does serve.

It matters because of what a mapping *requires of the write path*, and this is the part worth recording rather
than discovering later:

* **The pages in a mapped view are the file's contents.**  A process writes into them directly and the driver
  never sees those stores; a dirty page is later flushed by the cache manager as an ordinary write at that
  offset.  So a non-growing write must be **in-place, or as-if in-place**: the logical bytes the mapping holds
  and the bytes any other reader gets must never diverge.
* **Our writer relocates out of place.**  It reads the old block, patches it, allocates a fresh block and
  repoints `i_addr`.  Under a live mapping that is exactly the divergence above: the view keeps writing the old
  pages, the inode names a new block, and neither side knows.  Adding mappings therefore constrains the writer:
  either it must update in place, or the cache must be the single owner of page contents so that a relocation
  happens *beneath* a coherent cache (`CcCopyRead`/`CcCopyWrite`, and `MmFlushImageSection`/`CcPurgeCacheSection`
  before anything that moves blocks, with relocation refused while a view is mapped).
* **In-place updates are not a format violation here.**  F2FS has an in-place-update policy of its own, used to
  reduce write amplification, so the on-disk format allows it.  What is given up is the log-structured crash
  guarantee for those blocks: an in-place write can tear on power loss.  "As-if in-place" through a cache is the
  alternative that keeps the current writer unchanged.

None of this is a defect found today; it is a boundary of what the round measured, and it is recorded so that
"30 of 31" is not read as "the driver can write anything".  An application that memory-maps a file for writing
cannot use this volume yet, and one that only uses `ReadFile`/`WriteFile` can.

### The scope of "30 of 31": no mapped I/O, and what a mapping demands of the writer

Every operation in the suite above goes through `ReadFile`/`WriteFile`.  **No mapping was tested because none can
exist**: the driver never gives its file objects a `SectionObjectPointer`, and the kernel refuses to create a
section for such a file -- `ntsection.c:1495-1500` returns `STATUS_INVALID_FILE_FOR_SECTION` when
`File->SectionObjectPointer` is `NULL`.

What that costs, measured in the loader rather than guessed:

* **An executable on this volume cannot be loaded by the loader this system has.**  `ldr` calls
  `NtCreateSection(..., SEC_IMAGE, FileHandle)` and returns the status when it fails, with no read fallback
  (`dll/ntdll/ldr/ldremul.c:59-62`).  A *user-mode* loader is the counterfactual and it is the slow path: it would
  read the image and build the address space itself, losing demand paging (the whole image resident or paged by
  hand), the sharing of one physical image between processes, the reclaiming of discardable sections, and the
  kernel-established page protections -- while reimplementing relocation, imports, forwarders, TLS, SEH and CFG
  registration, and leaving the loaded module invisible to `EnumProcessModules`/`GetModuleHandle`, which read the
  loader's own module list.  Wine is the existence proof that it can be done and also the cost proof: it replaces
  the NT layer wholesale and still has to model the module bookkeeping.  No NT system ships one to read files off a
  section-less volume, so "the standard path is absent" is the honest statement, not "absent, full stop".
* **A data file cannot be mapped**: `CreateFileMapping` fails.  An application that handles the failure falls
  back to `ReadFile` and is slower; one that does not (SQLite's mmap mode, many editors) fails.

And the constraint it implies on the write path, which is the part worth recording:

* **The pages in a mapped view are the file's contents.**  A process writes into them directly and the driver
  never sees those stores; a dirty page is later flushed by the cache manager as an ordinary write at that
  offset.  So a non-growing write must be **in-place, or as-if in-place**: the bytes a view holds and the bytes
  any other reader gets must never diverge.
* **A *read-only* view does not escape this.**  Read-only describes the view, not the file: another handle may
  hold write access and modify it, and NT requires the view to reflect those writes.  So "read-only sections
  only" is not a cheaper option -- it needs the same coherence, and a partial implementation would hand an
  application a **hybrid** view (relocated blocks stale, others fresh), which is worse than refusing.
* **Our writer relocates out of place.**  It reads the old block, patches it, allocates a fresh block and
  repoints `i_addr`.  Under a live mapping that is exactly the divergence above: the view keeps writing the old
  pages, the inode names a new block, and neither side knows.

**The seductive fourth option is to dodge coherence with exclusion**, and it is the worst of them.  "Support
read-only mappings, and take an exclusive lock on the file while a view exists" sounds like it removes the
staleness problem without a cache -- and it converts a *legal* NT pattern into a failure.  A read-only view plus a
write handle is normal: log viewers, checksum and signature validators, backup and anti-virus readers, and
SQLite's `mmap` mode all map read-only while something else writes.  NT's contract there is **coherence, not
mutual exclusion**; exclusion is the property of *image* sections of files that must not change
(`MmFlushImageSection` is the filesystem asking whether it may modify an image), not of data sections.

The failure mode is what makes it unacceptable: the application sees a writable volume and opened the file with
write access, and the write fails later, mid-operation, with a sharing or access status it has no way to
anticipate -- or, if the exclusion is only enforced on some path, it succeeds on one path and is silently dropped
on another.  That is "asymmetric" in the way that produces crashes and lost writes, and it is not detectable up
front because nothing about the handle looks different.  Nor is it cheaper: enforcing it means implementing
mandatory locking *and* its read/write-path checks, which is the very work it was meant to avoid.

So the options are exactly two -- no sections, or coherent sections -- and if this driver ever grows a
sections implementation, a read-only-only variant that excludes writers should be refused in review.

So sections are **all or nothing**, and supporting them is an I/O-model decision, not a repair: the driver would
have to adopt the cache manager (`CcInitializeCacheMap`, `CcCopyRead`/`CcCopyWrite` or the MDL forms, a
`SectionObjectPointer` per file object, and `MmFlushImageSection`/`CcPurgeCacheSection` before anything that
moves blocks, with relocation refused under a live view).  Our writer could then keep relocating *beneath* a
coherent cache, because a dirty page is flushed as a plain write at its offset and the read-modify-write
preserves the rest of the block.

In-place updates are **not** a format violation: F2FS has an in-place-update policy of its own to reduce write
amplification, so the on-disk format allows them -- at the cost of the log-structured crash guarantee for those
blocks, since an in-place write can tear on power loss.  "As-if in-place" through a cache keeps the writer as it
is and is the option that does not trade the crash property away.

Recorded so that "30 of 31" is not read as "the driver can write anything": an application that memory-maps a
file cannot use this volume, and one that only uses `ReadFile`/`WriteFile` can.

### If sections are ever adopted, cached I/O changes the write-back design -- five specific ways

"Adopt `Cc`" is not a flag on the create path; it moves the file data through a second deferral stage, and this
driver's write path was built around there being only one.  Enumerated here so the cost is visible before anyone
starts, and because a half-adoption is worse than none.

1. **Durability becomes three-stage.**  Today: application write -> our out-of-place block write -> our deferred
   NAT/inode entries -> commit.  With `Cc`: application write -> **dirty cache page** -> `Cc` flush -> our block
   write -> our commit.  The dominant loss window becomes the cache's, not ours, and the amount lost on a crash
   depends on `Cc`'s dirty-page policy, which would have to be bounded on purpose.
2. **`IRP_MJ_FLUSH_BUFFERS` must flush the cache and *then* commit.**  It currently commits the writer.  A
   `FlushFileBuffers` that returns while a dirty page is still in the cache is a false durability claim -- worse
   than the deferred behaviour it was supposed to improve.
3. **Last close must flush before `CcUninitializeCacheMap`.**  Uninitialising a cache map with dirty pages
   discards them, so `cleanup` would have to flush the stream, commit, and only then uninitialize.  Order is
   load-bearing and silent when wrong.
4. **`FILE_WRITE_THROUGH` would stop being a commit.**  Per handle, the promise is that the bytes are durable; with
   a cache that means `CcFlushCache` for the range (what fastfat does), not merely that our writer committed --
   our write may not even carry the bytes yet.
5. **Paging I/O breaks "one request at a time".**  The gate is a synchronisation event waited at PASSIVE_LEVEL
   (`gate.rs`), and the write path already treats `IRP_PAGING_IO` as durable (`dispatch.rs:955-958`), which is a
   good sign.  But `Cc` issues paging writes from kernel threads and can **re-enter this driver from inside a
   handler** (a cache miss during `CcCopyRead` sends us an `IRP_MJ_READ` while we hold the non-recursive gate) --
   a self-deadlock, and the structural risk of the whole change.  Fixing it means a per-inode gate, or tracking
   "this request already holds it", and measuring the result.

Two things are already in place and load-bearing for it: a paging **read** must see uncommitted inode pointers or
the cache would page in stale bytes and mark them clean -- that is exactly what `perform::with_view` and the
`NatTable` newest-first fix provide; and a volume flush would need a registry of live streams, which the driver
does not have (the per-inode `OpenCounts` is the shape such a registry would take).

So: sections are not an addition to this driver, they are a change of I/O model with its own prerequisites,
measurement and crash analysis.  Until then the driver stays non-cached, and the boundary is stated rather than
implied: no mapped files, no executables on the volume, everything through `ReadFile`/`WriteFile` -- which the
30-of-31 suite measures.

### Why a section-less volume cannot be a system root, even though it can boot

The distinction the boot story turns on, and it was worth getting exactly right:

**What works without sections.**  FreeLoader reads the kernel, the HAL and the boot drivers with its own F2FS
reader and loads them itself -- `PeLdrLoadImage(..., LoaderBootDriver, ...)`
(`boot/freeldr/freeldr/lib/peloader.c:407`) -- relocating and mapping the PE in loader memory.  Nothing in that
path asks NT for a section, so `ntoskrnl.exe` and `f2fs.sys` itself can sit on an F2FS volume.

**What does not work without sections.**  Everything loaded *after* NT is running goes through an image section:
driver images loaded by the I/O manager, and every process and DLL -- `smss.exe`, `csrss.exe`, `win32k`,
`winlogon`, services, and all user-mode images -- because process creation begins from a section
(`NtCreateProcessEx` takes one, `ps/process.c:1619`, and the image path builds it with `SEC_IMAGE`,
`ps/process.c:1823`).  A file object without a `SectionObjectPointer` makes `NtCreateSection` fail with
`STATUS_INVALID_FILE_FOR_SECTION` (`ntsection.c:1495`), so those images cannot be loaded from this volume at all.

**So the shape of the deliverable is narrow and should be stated that way.**  With the driver as it stands, F2FS
can hold a boot partition in which the loader finds the kernel and boot drivers -- but **not a system root**,
because the system root's contents are images the OS loads.  A volume without execution is a data volume, and a
volume holding `\Windows` needs sections.

**The bootstrapping circle does not exist, and that is read from the code, not assumed.**  In ReactOS the kernel
initialises a boot driver from the image the *loader* already mapped: `IopInitializeBuiltinDriver` takes an
`LDR_DATA_TABLE_ENTRY`, finds it by name in `PsLoadedModuleList`, and calls `IopInitializeDriverModule` on it
(`ntoskrnl/io/iomgr/driver.c:1334-1440`) -- its own comment is "Initialize a driver that is already loaded in
memory".  No `MmLoadSystemImage`, no file open, no section, so `f2fs.sys` is never read back from the volume it is
implementing.

The file-taking path is the *later* one: `IopLoadDriver` calls `MmLoadSystemImageEx(ImagePath, ...)`
(`driver.c:3088`), and that function opens the file and creates a section
(`ntoskrnl/nvs/nt/ntsysldr.c:2211`), with an `STATUS_IMAGE_ALREADY_LOADED` short-circuit when the module is
already in `PsLoadedModuleList` -- which is why a boot driver that is already resident is not re-opened.

So the line is exact: **reactos can boot its kernel and boot drivers from a section-less volume, because the loader
maps them; the first image NT loads afterwards from that volume is the one that needs sections.**  For a system
root that first image is `smss.exe`, so a system root still needs sections.  This is ReactOS's implementation;
Windows' winload path is a different codebase and is not claimed here.

## 2026-10-28, timestamps: one constant at twenty sites, and the nanoseconds had a field all along

Round `wb-r51/run-20261028T193630Z`, write-back: **30 of 31**, six host verifications pass, both shutdowns clean.
The two timestamp checks and one new one:

| check | result |
| --- | --- |
| `SetFileTime` then `GetFileTime`, to the 100 ns tick | ok — exact, through the inode's `i_*_nsec` fields |
| two writes 1.5 s apart | ok — two different times, the later one later |
| everything else in the ordinary-program suite | 28 ok |
| byte-range locks | still `win32=1` (`IRP_MJ_LOCK_CONTROL` unserved) |

Two defects, and the second was found by the first fix:

1. **`CREATE_TIMESTAMP` (1_791_916_481) was stamped at twenty sites**, so every file on the volume recorded one
   fixed instant.  Not a resolution problem: a write *should* move the write time, and it moved it to a constant.
2. **The nanoseconds were never read or written**, though `i_atime_nsec`, `i_ctime_nsec` and `i_mtime_nsec` are in
   the inode.  `unix_from_nt_time` now returns `(seconds, nanos)`, `BasicChange` carries the fractions, and
   `query::basic` reports them.

And the fix was wrong at first in exactly the way this project keeps discovering: setting the writer's clock when
it **opened** froze a write-back session -- whose writer lives for the whole mount -- at the mount's time, so two
files written 1.5 s apart still carried one value.  The probe's "does the clock advance" check failed, the message
said "a constant, not a clock", and the real cause was a clock sampled once.  `with_writer` now sets it per
request.  A round trip of a value the caller *set* could never have caught either defect, and neither could a
"near now" check: the constant is a date close to the build date, so it passed as current.

## 2026-10-29, the `[0x75]` accounting defect: a stale NAT reader after every commit

The defect that had followed every round since the first write path was one line's absence.  `Writer::commit`
rewrites the checkpoint, which **moves the NAT version bitmap** and publishes the journal it replayed as an empty
one -- and the session's `Nat` reader was never told.  `session_nat_entry` then answered with the address an inode
had *before* the commit, the write path freed that address, and the free was a no-op because the bit was already
clear while the new block stayed live: **one leaked block per inode rewrite after any commit.**  The module's own
doc comment predicted it ("reusing one `Nat` across a write is the mistake"); nothing enforced it.

Measured, on a host volume in seconds:

| sequence | counter | `fsck` |
| --- | --- | --- |
| 14 directories, **one** commit at the end | 30 | `[Ok]` |
| 14 directories, a commit after each | 43 | `[Fail] [0x75]` -> after the fix 30, `[Ok]` |
| the tiny round's exact dataset (13 inline files, 14 directories), a commit per request | 68 | `[Fail] [0x2b]` -> after the fix 43, `[Ok]` |

The trace that found it, on three directories with a commit between each:

```
mkdir 0: rewrite root: previous 4096 -> new 4098     (frees 4096: correct)
mkdir 1: rewrite root: previous 4096 -> new 4100     (4096 again -- already dead)
mkdir 2: rewrite root: previous 4096 -> new 4102
```

`Nat::after_commit` now clears both the block cache and the replayed journal, and `commit` calls it as its last
act.  Regression test `a_commit_does_not_make_the_next_rewrite_leak_a_block` fails without the call (7 live blocks
after the second directory where 6 exist) and passes with it, and the SIT it checks is read back from disk.

Why this survived so long: **every host mimic committed once**, and the guest's write-through mode commits on
*every request*.  A test that cannot fail is not evidence -- and neither is a test whose commit pattern differs
from the mode under test.

**Guest confirmation, round `wb-r52/run-20261028T200155Z`** (write-back, 26 files, the RW suite): `fsck.f2fs`
reports **every check `[Ok]`**, including `valid_block_count matching with CP [0x75]` -- and 117 is simply the
correct count in hex, which is what the "0x75" in every earlier round had been pointing at: the *right* number in
the *wrong* place, or rather the right number where our broken counter had said 186.  The ordinary-program suite is
30 of 31 (byte-range locks remain), six host verifications pass, both shutdowns clean.

## 2026-10-29, the boot-time journeys: all ten pass against a debug FreeLoader with the f2fs reader

`scripts/e2e/f2fs-boot.sh all --keep --boot-files /var/tmp/libernt-src/output-GCC-i386-debug/boot/freeldr/freeldr`
(loader built 2026-10-28 13:03, after the last change to `contrib/freeldr-f2fs`, 00:11):

```
passed : 01-fat-payload-probe 02-harness-detects-a-dead-payload 09-f2fs-whole-file-payload
         10-f2fs-happy-big-payload 11-f2fs-mixed-case-config 12-f2fs-unsupported-feature
         13-f2fs-bare-mkfs 14-f2fs-crashed-volume 15-f2fs-subdir-inline-data
         17-f2fs-inline-data-payload
pending: none      failed: none
```

The two earlier runs matter as much as this one.  With the **reference** build extracted from `ReactOS.img` the
nine f2fs journeys are all `pending` with the recorded reason "needs `--boot-files` with a FreeLoader build that
has the f2fs driver (the default reference build has none)" -- never a silent skip.  And `02-harness-detects-a-dead
-payload` is pending on the *release* loader because it compiles serial diagnostics out; the debug build keeps
them, which is why it runs and passes here.

What the ten together cover: a whole file read from f2fs and entered; a payload larger than 11.56 MiB, i.e. the
indirect node levels; a config naming `\payload.bin` against a volume holding `PAYLOAD.BIN`; an unsupported feature
bit refused by name rather than hung; a bare `mkfs.f2fs` volume whose SIT lives only in the NAT/SIT journal; a
crashed (dirty) volume still booting, because the loader needs no counters; a payload under `\BOOT` with
per-component case folding; and a 512-byte payload stored inline in the inode.

## 2026-10-29, installation and run: the installer's own output boots

`scripts/e2e/install-run.sh` does what an installation does and then boots it:

1. `f2fsnt install` on a blank 112 MiB disk -- GPT, a 32 MiB ESP holding FREELDR.SYS/ROSLOAD.EXE/FREELDR.INI,
   and a 76 MiB f2fs volume holding a 768 KiB probe payload.
2. Audit of what it wrote: two partitions at the printed LBAs; the ESP lists all three files; `f2fsnt check`
   passes on the volume; and `f2fsnt cat \PAYLOAD.BIN` is **byte-identical** to the source.
3. The f2fs partition is extracted and wrapped in the harness's BIOS MBR/VBR, and QEMU boots it with KVM.

```
[install-run] marker: E2E:F2FS:PAYLOAD:ALIVE
[install-run] marker: E2E:F2FS:PAYLOAD:CHECKSUM:OK
[install-run] reader: the loader resolved \PAYLOAD.BIN on the installed volume
[install-run] PASS: install -> volume -> boot -> payload, all from the installer's own output
```

The scope is stated: the installer writes a **GPT** disk and the loader here boots through a **BIOS** MBR/VBR, so
the wrapper is the harness's and the *volume inside it* is byte-for-byte the installer's.  That the GPT layout
alone is not BIOS-bootable is a documented, separate step, not a claim of this test.

Two failures on the way, both mine and both instructive:

* the helper that copies the loader out of its build directory matched **any** `.exe` and picked `freeldr_pe.exe`
  (338,432) instead of `rosload.exe` (383,618), so stage 2 never ran and the serial log simply stopped after
  "Loading second stage loader";
* QEMU's memory size matters: at `-m 256` the payload boots, announces itself, and **fails its own
  self-checksum** (`sum=0x54ae5d8e want=0x49e68000`); at the harness's `-m 512` with `-enable-kvm` it passes.  The
  bytes were never the problem -- the boot reader's host build compares them byte-for-byte against `f2fsnt cat`
  on the same volume -- so this is the loader's relocation racing under emulation, and the script now requires
  `/dev/kvm` and says why (exit 77, not a silent pass).

## 2026-10-29, DOS attributes in the guest, and the READONLY that was only a report

Round `wb-r54/run-20261028T203205Z`: **32 of 33**, `fsck` clean (0 not-ok lines), six verifications pass.

| check | result |
| --- | --- |
| `SetFileAttributes(HIDDEN\|ARCHIVE)` then `GetFileAttributes` | ok -- both bits come back |
| a hidden file still opens by name | ok -- NT's HIDDEN is presentation data, not a permission |
| `SetFileAttributes(READONLY)` then `WriteFile` | ok -- `ACCESS_DENIED`, after the fix below |
| `LockFileEx` | still `win32=1` -- `IRP_MJ_LOCK_CONTROL` is unserved (Phase B) |

The first attempt at READONLY **passed the round trip and failed the protection**: the attribute came back from a
query and a write to the file went through, because nothing checked the mode bit it is stored in.  A mode bit
nothing enforces is a round trip, not a rule -- and the probe's own wording was the finding ("a READONLY file
accepted a write").  `write`, `set_end_of_file` and `remove` now answer `ACCESS_DENIED` for a read-only file, and
reading stays allowed, because READONLY is not a lock.

## 2026-10-29, the full dataset completes -- 326 of 326 -- and one counter is left

Round `wb-full/run-20261028T203605Z`: `files=326 ok=326 failed=0 dirs_ok=14 bytes=9711785 seconds=62.305`, and all
six host verifications pass.  The write path that used to die when its node segment filled now carries ten
megabytes through the guest and back.

`fsck.f2fs` agrees on blocks (2726), inodes (341) and free segments, and **disagrees on `valid_node_count`**: the
checkpoint says 361 and the reference computes 343.  Our own audit walks 341 inodes and 2726 blocks with no
problem, so the tree is sound and one counter is 18 high -- the same family as the NAT staleness, isolated to a
single field, and the next thing to measure.

## 2026-10-29, Phase B: byte-range locks enforced across processes

Round `run-20261029T042757Z` (`--many 3 --max-size 65537`, write-through): **26 of 26 files in, 26 of 26 out,
244,566 bytes**, both phases `result=ok`, both host verifications pass twice on D-after-phase2 and E-after-phase2,
two `f2fsnt check` passes each, and `fsck.f2fs` state 105 with all ten checks `[Ok]` and no assertion.  The guest's
ordinary-program exercise is **41 ok, 0 failed** -- 33 of 33 checks, byte-range locks included.

The lock stage is eight rows; all of them are this round's measurement:

```
RW ok stage=lock                 rw/lock.bin exclusive range locked
RW ok stage=lock-owner-read      rw/lock.bin the holder reads its own locked range
RW ok stage=lock-conflict-read   rw/lock.bin in another process: read refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-conflict-write  rw/lock.bin in another process: write refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-outside-range   rw/lock.bin in another process: read allowed
RW ok stage=lock-after-unlock    rw/lock.bin in another process: read allowed
RW ok stage=lock-shared-conflict rw/lock.bin in another process: lock refused with ERROR_LOCK_VIOLATION
RW ok stage=lock-close-releases  rw/lock.bin in another process: lock allowed
RW-SUMMARY ok=41 failed=0
TORTURE-DONE phase=in token=20261029T042757Z-d91019-in result=ok
```

**The conflict half had to move out of the process.**  NT byte-range locks are per `(process, range, key)`:
`FsRtlCheckLockForReadAccess` allows the I/O when `Key == Found->Key && Process == Found->ProcessId`
(`ntoskrnl/fsrtl/filelock.c:700-743`), and the fast check does the same (`:750-820`).  So a second handle **in the
same process** reads and writes a locked range without error -- the first version of this probe demanded a refusal
there and reported a failure against a correct driver.  The probe now re-launches itself as a child
(`torture lockprobe read|write|lock <path> <at> <len>`, exit 0 = allowed, 33 = `ERROR_LOCK_VIOLATION`, anything
else = setup failure) and the verdict is the exit code.  The owner's own read is still checked, as the positive
side of the same rule.

**A driver defect the run found, and the kernel defect behind it.**  The first measured round had the read conflict
pass and the write conflict fail, with `UnlockFileEx` answering win32=158 (`ERROR_NOT_LOCKED`).  Driver traces
showed the write arriving from a different process and being allowed, and the parent's lock gone.  The cause is the
release kernel: **ReactOS 0.4.16's `FsRtlFastUnlockAll` has no process filter** -- its exclusive-range loop walks
the whole range table and calls `FsRtlFastUnlockSingle` for every entry
(`0.4.16 ntoskrnl/fsrtl/filelock.c:1058-1076`), so one file object's cleanup removes another process's ranges.
Master has since added `if (Entry->Exclusive.FileLock.ProcessId != Process) continue;`, which is what this project's
source checkout shows; the installed image does not have it.  The driver now calls the release **only when it is the
last live file object** on the inode (where "every range" and "this object's ranges" coincide) and frees the
`FILE_LOCK` at the last `IRP_MJ_CLOSE`.  Honest limit, recorded: on 0.4.16 a lock whose handle closes while another
handle on the same inode remains is released no earlier than that last close.

**Two measurements that made the design.**  `IRP_MJ_LOCK_CONTROL` went through `FsRtlProcessFileLock` on every lock
and unlock in the trace (`lock: ino=47`, eight times for the parent's five calls and the two child lock attempts),
and the package completes or pends the IRP itself -- so the dispatcher skips that major and no double completion
happened across the whole round (no assertion, clean shutdowns).  And the per-inode `FILE_LOCK` is allocated once:
the same handle served the parent's lock, the children's refused reads and writes, and the later shared lock.

**Environment note.**  This session's sandbox has no `/dev/kvm`, so the round ran under QEMU TCG
(`accel=tcg` in `facts.tsv`): boots 54 s and 41 s, copies 7.4 s and 6.1 s.  The harness now selects TCG when
`/dev/kvm` is unreadable instead of warning and failing on `-enable-kvm`, and `TORTURE_ACCEL=kvm|tcg` pins it.

## Phase C: a file on the volume can be mapped (run `2026-10-29T052911Z`)

The guest's stage 16 now passes in full.  Its own transcript, from the round's `startup-in.log`:

```
RW ok stage=section-map-read   rw/section.bin  the view matches the file byte for byte
RW ok stage=section-map-write  rw/section.bin  bytes=16384 size_query=16384
RW-SUMMARY ok=43 failed=0
TORTURE-DONE phase=in token=20261029T052911Z-69c3e8-in result=ok
```

with 17/17 files copied in and back out, `verify.py` passing six times (both volumes, both after-phase
images, twice each), `fsck.f2fs` state 105 with every check `[Ok]` on both, and `f2fsnt check` reporting no
problems.  The stage seeds `rw/section.bin` with 16 KiB, maps it `PAGE_READONLY`, compares the view against
the file with `memcmp`, then maps it `PAGE_READWRITE`, writes one byte inside the first page and one at the
start of the second, flushes, and re-reads the file through an ordinary handle expecting exactly 16384 bytes
with those two bytes changed.

**What the driver had to become, measured one failure at a time.**  The first attempt bugchecked in
`ExAcquireResourceExclusiveLite` inside `FsRtlAcquireToCreateMappedSection` -- the cast of `FsContext` to an
`FSRTL_COMMON_FCB_HEADER`, as above.  Publishing a `FAST_IO_DISPATCH` with the two section callbacks removed
the cast; `CreateFileMapping` then succeeded but the file mapped as **zeros**, and the serial log showed why:
not one `IRP_MJ_READ` with `IRP_PAGING_IO` reached the driver.  The page-in reads
`((PFSRTL_COMMON_FCB_HEADER)FileObject->FsContext)->ValidDataLength` (`ntoskrnl/mm/section.c:1800-1802`), so
`FsContext` was replaced by a real FCB header and the per-handle `FileContext` moved to `FsContext2` (the
split fastfat uses).  The next round *did* page-in (`pread: len=65536 off=0 flags=67 mdl=1`), at
**`irql=1`**: `MmMakeSegmentResident` raises to `APC_LEVEL` before `IoPageRead` (`section.c:1397`), and this
driver refused any request above `PASSIVE_LEVEL`, so the page-in failed with `c0000006`.  Allowing `APC_LEVEL`
made the read work.

The mapped **write** found the last one.  `UnmapViewOfFile`/`FlushViewOfFile` issue a 4 KiB paging write, and
the driver stalled inside it with the serial log frozen after `pw: gated`.  Instrumenting the disk layer
separated the two possible places: `io: built=3` (the write's read reached the disk), `io: called=259`
(`STATUS_PENDING`), and **no `io: waited`** -- the wait never returned.  `IoBuildSynchronousFsdRequest` asks
the I/O manager to signal its event from the completion APC, and inside the memory manager's flush that APC
is not delivered.  `io.rs` now builds an **asynchronous** request with `IoSetCompletionRoutineEx` and signals
its own notification event at `DISPATCH_LEVEL`, then frees the IRP itself
(`STATUS_MORE_PROCESSING_REQUIRED`).  Every block request in the driver goes through that path, and ordinary
I/O never noticed.

**Two defects the fix introduced, caught by the guest.**

* `ExInitializeResourceLite` inserts the resource into a **global list** (`ex/resource.c:1598`).  The create
  path initialised the block's resource on **every** create, so a second handle on one file inserted it twice;
  the list broke, and the next unrelated `ExDeleteResourceLite` -- a token's, during process teardown --
  fast-failed with `0x139`, parameter 1 = 3, `FAST_FAIL_CORRUPT_LIST_ENTRY`.  The header and resource are
  initialised once per block (`fresh`), and the resource is 8-byte aligned as the API documents.
* The FCB's own field offsets were applied to the **block base** instead of `FCB_OFFSET`, writing the node
  type into `DataSectionObject`.  The close then found two "live sections", deleted a resource it had just
  overwritten, and the guest crashed again.  `inode.rs` now has a test that fails if an FCB write touches any
  of the three section pointers.

**The image path, and an assertion that was ours.**  Mapping the 304 KiB probe as `SEC_IMAGE` first tripped
`ASSERT(OldRefCount < 2500)` in `MiReferencePageAndBumpLockCount` (`mm/ARM3/miarm.h:1730`), which looked like a
kernel defect and was recorded as one.  It was not: the page-in asks for a **page-aligned chunk** (64 KiB on
this kernel) and maps every page of it, and this driver answered a request that ended past end-of-file with a
**short count** -- the tail of the chunk kept whatever the page allocator returned, and the memory manager
re-locked the same pages until the reference-count sanity check fired.  A paging read is now satisfied in
full, with the bytes past end-of-file written as zeros; the next round mapped the image and read its `MZ`
header (`RW ok stage=section-image ... the image maps and starts with MZ`, `ok=44 failed=0`, run
`2026-10-29T053947Z`).  The lesson is the project's oldest one: the assertion was in the kernel, and the
cause was in the driver.

**Honest limits, measured.**  `section: live-at-close=1` appears for every mapped inode: the legacy memory
manager keeps `DataSectionObject` after the last close, so the inode block (section pointers, FCB header,
resource) is **not freed** -- it is kept and the trace reads `section: leaked-block`.  Freeing there would be
a use-after-free in the memory manager, and one non-paged block per mapped inode is the cheaper error.

**Page size.**  Nothing in the paging path assumes 4096-byte pages: a request is a byte range and the disk
unit is F2FS's 4 KiB block, so a host with 16 KiB pages (Apple Silicon-class, or a Windows target built that
way) issues 16 KiB paging I/O and the driver serves it as four block requests -- the same splitting that
serves the 64 KiB chunks ReactOS asks for.  The `4096` constants in the crate are the format's block size and
measurement fixtures, not VM pages.


## Phase C: the cache manager attached (run `2026-10-29T065147Z`)

44/44 guest rows pass, 17/17 files in and out, `verify.py` six times, `fsck.f2fs` state 105 with every
check `[Ok]`, `f2fsnt check` no problems -- with `CcInitializeCacheMap` called on every handle of a file that
has content, the four `CACHE_MANAGER_CALLBACKS` installed, and a `CcFlushCache` + `CcUninitializeCacheMap`
cleanup.  **No I/O is served from the cache yet**: the fast-io read/write entries exist and return FALSE, and
the IRP path still moves bytes directly.  That is deliberate; the next section explains what turned it off.

**Four contracts measured on the way, each by a failure.**

* **A cache map obliges the fast-io entries.**  The first round that created one bugchecked with
  `ASSERT(FastIoDispatch != NULL && FastIoDispatch->FastIoRead != NULL)` at `io/iomgr/iofunc.c:2884`; the
  write path has the same assert at `:3957`.  ReactOS does not fall back when the entry is missing, so both
  are published (measured offsets 8/12 on i386, 16/24 on x86-64).
* **The fast path owns the file position.**  ReactOS's `NtReadFile` returns as soon as the fast routine
  answers (`iofunc.c:2896-2930`) without touching `FileObject->CurrentByteOffset`; a driver that does not
  advance it hands the caller the same bytes forever.  Measured: a copy loop read offset 0 and 65536 bytes,
  "successfully", until the phase timed out; the fast path now advances the position.
* **`CcCopyRead` does not enforce end-of-file.**  A read at an offset megabytes past a small file came back
  TRUE with `Information = Length`, so the copy loop walked a 973 MB file that does not exist.  Reading at or
  past the end is `STATUS_END_OF_FILE` with zero bytes; a read that straddles it is shortened.
* **`CcInitializeCacheMap` takes a reference on the file object, so the map must go in cleanup.**  The map
  is reference-counted (`cc/view.c:1334`, `ObReferenceObjectByPointer`), and NT delivers `IRP_MJ_CLOSE` only
  after the last reference is gone.  Uninitialising in close therefore never ran: cleanup arrived, close did
  not, the inode's file-object count leaked, and `lock-close-releases` failed with the holder's range still
  held (`cleanup-objects` grew from 1 to 2 to 3 across the stage).  fastfat uninitialises in `FatCleanup`
  (`cleanup.c:1028`) for the same reason; this driver now does too, after a whole-file `CcFlushCache`.

**Why serving reads from the cache was turned off.**  With the fast path on, eleven rows failed -- every one
a read after a write (append, truncate, rename, CopyFile) -- because the cache had paged a region in and the
raw write that followed never told it.  The fix is to route the **IRP path** through `CcCopyWrite`/`CcCopyRead`
for files that have a cache map (fastfat's cached path), republishing sizes on growth; until then
`SERVE_FROM_CACHE` is false and the entries only satisfy the kernel's assert by returning FALSE.


## Cached serving: the two blockers the guest measured

Serving reads through `CcCopyRead` was tried, failed, and turned off with the reasons recorded rather than
guessed.  The probe rows it broke are useful evidence, so they are kept as a regression case.

* **One close per inode never arrives.**  Counting `create completing ino=N` against the close handler's
  `close-ino=N` for the probe's working file gave 35 creates and 34 closes, run after run.  The missing one
  is the handle whose cache map was created: `CcInitializeCacheMap` holds an
  `ObReferenceObjectByPointer` on the file object (`cc/view.c:1334`), and `IRP_MJ_CLOSE` is only delivered
  once that reference is gone.  Teardown was moved to cleanup (after a whole-file `CcFlushCache`) and then
  made unconditional -- `CcUninitializeCacheMap` is a no-op for a handle that never had a map -- and the
  count still does not balance, so the protocol needs a design of its own.  The observable damage is that a
  per-inode **file-object count** (the thing that decides whether an inode's block may be reused) is not
  trustworthy.
* **A reused block carries the previous file's section.**  When an inode number is handed to a new file
  while the old block survives (its `DataSectionObject` lingers, which is why the block is leaked rather
  than freed), `CcInitializeCacheMap` finds the block's existing `DataSectionObject` and the new file's
  cache maps the **old** file's pages.  Measured: five read-after-write rows returned the same four bytes
  -- `59 35 93 34`, the start of a directory entry -- for files as different as a 50-byte append and a
  3000-byte copy.  The fix is to identify a block by more than its inode number (a fingerprint of the inode
  stored in the block) or to guarantee the block is gone before reuse.
* **`CcPurgeCacheSection` does not purge a partial range** on this kernel: it walks the VACB list and breaks
  at the first VACB whose *end* reaches the range's end (`cc/fs.c:230-244`), so a write at byte 100 purges
  nothing.  A raw write against a cached file therefore purges the **whole file**, which works and costs a
  re-page-in.

With serving gated off, the same round is 44/44 again (`RW-SUMMARY ok=44 failed=0`, run
`2026-10-29T073842Z`): the cache manager is attached, flushed and torn down, and the raw path moves the
bytes.


**Cached reads, closed.**  The last three rounds found the three pieces that make `CcCopyRead` serve the
right bytes, and the round with all three is 44/44 (run `2026-10-29T080011Z`, 17/17 files in and out,
`verify.py` six times, `fsck.f2fs` state 105 with every check `[Ok]`).  In order of discovery:

1. **A block is identified by its file's fingerprint**, not by the inode number and not by the per-inode
   object count.  Both of the latter are unreliable here: the core reuses inode numbers, and one
   `IRP_MJ_CLOSE` per inode was missing, so a leaked count said "a handle is open" for a block whose file
   was gone.  A block is now reused only when `(size, LastWriteTime, allocation)` still matches the inode
   the create resolved, refreshed on every size change.  Without it, every failing row returned the same
   four bytes, `0x34933559`, which Cc had copied into the driver's buffer -- the cache, not the copy-back.
2. **Cleanup purges the section before `CcUninitializeCacheMap`**, as fastfat does (`cleanup.c:1006-1028`).
   The section holds an object reference on the file object, so without the purge one `IRP_MJ_CLOSE` per
   inode was never delivered -- measured as 35 creates and cleanups against 31 closes.  With the purge,
   every inode's creates, cleanups and closes balance, which also restored the byte-range lock release at
   the last object (`lock-close-releases`).
3. **`CcCopyRead` enforces neither end-of-file nor the file position.**  It returned TRUE with
   `Information = Length` for a read 973 MB past a small file, and a cached read that completed without
   `advance_position` re-read offset 0 forever.  The handler clamps to the file size, answers
   `STATUS_END_OF_FILE` at or past the end, and advances the position itself.

Writes still take the raw path and purge the **whole file** afterwards (`CcPurgeCacheSection` cannot purge a
partial range on 0.4.16 -- see below), so the cache never serves a page older than the volume.  The fast-io
read/write entries exist because the kernel asserts them, but still return FALSE; the IRP path is what
serves the cache.

**The fingerprint, before the purge fix.**  A block now stores `(size, LastWriteTime, allocation)` for
the file it describes and is reused only when a create resolves an inode with the same fingerprint (or when
a live file object still names it); the values are refreshed on every size change.  That removes the
inode-number-reuse hazard in principle -- but enabling serving again still produced the same three rows
(rename-replace, move, CopyFile) returning `59 35 93 34`, the same four bytes as before, while the **raw**
path returned the correct bytes for the same files **in the same round**.  So the volume is right and the
cache is filling its pages from somewhere else.  `CcRosEnsureVacbResident` calls
`MmMakeDataSectionResident(SharedCacheMap->FileObject->SectionObjectPointer, ...)` (`cc/view.c:953-967`):
the section it pages in belongs to the **file object that created the map**, and a map created on a stale
or foreign file object would explain exactly this.  That is the next experiment, not a conclusion.  Serving
stays off (`SERVE_IRP_FROM_CACHE = false`) and the round is 44/44 (`run-2026-10-29T074511Z`).


## Cached writes, and a write that a mapping can see

`CcCopyWrite` now serves non-paging writes on a cached file, and the probe grew a row that fails without it:
`cached-write-mapping` maps a 16 KiB file read-only, faults page 0 in, writes one byte at offset 100 through
a **write handle**, and then requires the view to show the new byte.  The mapping and the cache manager use
the file's one section, so the write is visible; on the raw path the already-faulted page keeps the old byte.
Result: `RW-SUMMARY ok=45 failed=0`, 45 rows, 17/17 files in and out, `verify.py` six times, `fsck.f2fs`
state 105 with every check `[Ok]`, both phases `result=ok` (run `2026-10-29T083226Z`).

Three rules the guest measured on the way:

* **A paging write never extends the file.**  The cache manager flushes whole pages, so the tail of the last
  page lies past end-of-file; writing it made a 100-byte file 4096 bytes (`size mismatch read=4096 want=100`
  on two rows).  The paging path now clamps the request to the file's size and drops the tail.
* **A cached write has to enforce the READONLY mode itself.**  It does not pass through `perform::write`,
  which is where the raw path refuses; the first round accepted a write to a read-only file.
  `perform::refuse_write_to_readonly` is the same check, reached from the cache path.
* **The FCB header's resource pointers must be absolute addresses.**  `init_block` stored the block-relative
  offset (52 on i386) where the header expects a pointer; nothing in the sections path dereferenced it, so it
  survived until `CcFlushCache` reached `FsRtlAcquireFileForCcFlushEx`, which calls
  `ExIsResourceAcquiredSharedLite(FcbHeader->Resource)` (`fsrtl/fastio.c:1736-1740`) -- and the guest
  page-faulted reading address 0x34.  `init_block` now takes the block's address.


## The shutdown flush, and a phase-out flake to keep honest

`IRP_MJ_SHUTDOWN` now enumerates the live streams -- inodes with a file object still naming them and a cache
map published -- and issues a whole-file `CcFlushCache` for each before the commit that marks the volume clean.
The probe's round reports `shutdown: flushed streams=0` in both phases (run `2026-10-29T084438Z`, 45/45 rows,
17/17 files, verify.py six times, fsck 105/0, both phases `result=ok`): every handle is closed before the
shutdown, and cleanup has already flushed and purged each section, so there is nothing left to flush.  The
zero is the measurement; the enumeration is the safety net for a stream that is still open.

**A flake, recorded rather than hidden.**  The first round with the shutdown flush had phase **in** pass 45/45
and phase **out** hang before the probe wrote anything (the driver saw only the root directory open, then
nothing for 420 s; the serial shows the powerdown arriving with every system process still running).  The same
driver, unchanged, passed the next round completely.  Nothing in the change executes before shutdown, so the
hang is attributed to the TCG guest or the harness, not to the driver -- but it is written down, because a
single passing rerun is not proof of absence.

## 2026-10-29, Phase D first step: the loader reads a ReactOS root from F2FS and jumps to the kernel

The first measurement toward a system root on F2FS, made with a two-disk set built outside the harness
(everything here is a hand-built fixture until it is turned into a journey):

* disk 0: 34 MiB, MBR + a 16 MiB FAT16 boot partition carrying the f2fs-capable `FREELDR.SYS` /
  `ROSLOAD.EXE` from `/var/tmp/f2fs-glue-e2e/bootfiles`, plus a `freeldr.ini`;
* disk 1: one 1 GiB partition of type 0x83 holding `mkfs.f2fs` + `sload.f2fs` of the installed ReactOS
  tree (`\REACTOS\...`, 362 MB), extracted from the torture image with mtools;
* `[ReactOS]`: `BootType=Windows2003`, `SystemPath=multi(0)disk(0)rdisk(1)partition(1)\ReactOS`,
  `Kernel=ntoskrnl.exe`, `Options=DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS`.

**What the serial proves** (932 trace lines): the loader mounted the F2FS volume on `0x81` and read, from
it, the SYSTEM hive, the boot drivers (including `\ReactOS\System32\drivers\f2fs.sys`, ino 1101),
`ntoskrnl.exe` (ino 770), `hal.dll`, `kdcom.dll`, `bootvid.dll` and `AppPatch\drvmain.sdb`.  The monitor
then shows `CR0.PG=1`, `CS=0x08` and `EIP=0x8049b942` -- the **kernel is executing**, so the loader
transferred control.  No kernel serial output and a black screen follow; the kernel stops before `KdInit`
prints its banner.  That is the open question for the next round: symbolicate the stuck EIP against the
installed `ntoskrnl.exe`, and make the kernel's early failure visible (force `BOOTVID=bootvid.dll`, check
`CR2`/the loader block).

**Five traps measured on the way**, each of which produced a wrong conclusion first:

1. **`mtools` applies the locale to FAT long names.**  Extracted under `tr_TR.UTF-8`, every `i` in a name
   came out as `I` (`bin` -> `bIn`, `media` -> `medIa`, `$winnt$.inf` -> `$wInnt$.Inf`).  FAT folds case,
   so a FAT copy still boots; F2FS does not, so the tree must be extracted with `LC_ALL=C`.
2. **The FAT16 boot-sector chain breaks above ~504 MiB of disk.**  A 1042 MiB disk with the same boot
   partition answers `Ldr not found`; the same bytes on a 34 MiB disk boot the loader.  It is the BIOS CHS
   translation changing under the VBR's geometry assumptions, not a broken image, and the workaround is to
   put the system root on a **second disk** and keep the boot disk small.
3. **A boot entry cannot override `SystemPartition`.**  FreeLoader prepends the boot device's own
   `SystemPartition=` to argv, and `GetArgumentValue` returns the first match, so a section value is not
   the one used.  A **full ARC path in `SystemPath=`** (`multi(...)partition(1)\ReactOS`) is what moves the
   system root.
4. **The kernel's option string must be slash-free.**  `[FREELOADER] Debug=/DEBUG /DEBUGPORT=COM1` is the
   loader's own syntax; `[ReactOS] Options=` is parsed by the kernel, where the tokens are bare
   (`DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS`).  With slashes the kernel came up with no debug output.
5. **`/var/tmp` is read-only in this session**, so the f2fs-capable FreeLoader cannot be rebuilt in
   `/var/tmp/libernt-src/output-GCC-i386-release` (`ninja: error: WriteFile(.ninja_lock): Read-only file
   system`).  The tree there is otherwise ready: its `boot/freeldr/freeldr/lib/fs/f2fs_boot.c` is
   **byte-identical** to `contrib/freeldr-f2fs/f2fs_boot.c`, and the 2026-10-27 build outputs are the ones
   the green journey claim refers to.  A rebuild needs a writable copy of the tree.

**Journey 09 is red on this host for a harness reason, not a reader reason.**  It uses
`e2e_build_f2fs_volume_via_installer`, which runs `f2fsnt install` (whose volume for a 768 KiB payload is
76 MB) and then **truncates** the extracted volume to the journey's `JOURNEY_PART2_SECTORS` (64 MiB), so the
image's superblock claims more blocks than the file has (`f2fsnt ls` answers "bad superblock: device is
smaller than the main area") and the loader reads zeros.  The journey needs its partition at least as large
as the installer's volume, or a `mkfs.f2fs` + `sload.f2fs` build.

### The kernel bugchecks before `KdInit`, and the exception trace that says where

The black screen is a **bugcheck with no display**: `EIP=0x8049b942` is not a spin in someone's init code, it
is the `jmp $` at the end of `KeBugCheck2` (its message strings are at `0x5dc0c6`: `*** STOP: 0x%08lX ...`),
and the VGA text buffer at physical `0xB8000` is `0xff`-filled because ReactOS's `bootvid.dll` renders into
the graphics framebuffer, not into text mode -- which is why the screen is black rather than showing STOP.

`-d int` gives the sequence (QEMU i386, TCG):

| # | event | where | detail |
| --- | --- | --- | --- |
| 22 | page fault | `IP=0x805a3453` | `CR2=0xf000ff55`; the faulting instruction is `movzwl 0x2(%esi),%eax`, so `%esi = 0xf000ff53` |
| 23 | double fault | `IP=0x8056b67f` | inside the exception handler (`testb $0x2,0x71(%ebx)`) |
| 24, 25 | page fault | `IP=0x8049a82c` | `CR2=0xff53f000` -- the bugcheck path |
| 30, 31 | breakpoint | `IP=0x805af742` | the bugcheck's `int 3` |

`0xf000ff53` is not a random number: it is the HAL's **x86Bios shadow address** of the video BIOS entry
point, the value the working guest prints as `(hal/halx86/generic/x86bios.c:145) *x86BiosMemoryMapping:
F000FF53, F000E2C3`.  The code at `0x805a3453` reads a 20-byte structure through that pointer (`+0,+2..+0xc`,
then a 12-byte copy), and the address is **not mapped** in our boot.

**The comparison that makes it a difference rather than a defect of the kernel**: the same `-d int` capture
from a normal boot of the installed image (FAT32 system root, QEMU `-snapshot`) shows hundreds of page faults
-- all of them demand paging in the paged pool (`CR2=0xe1000000`, `0xe1001000`, ... with error code
`0x0002`) -- and **none** at `0xf000ff55`.  So the BIOS shadow is mapped before that code runs in the normal
boot, and not in ours.

Next measurements, in order:

1. Symbolicate `0x805a3453` (RVA `0x1a3453`, inside `.text`; the kernel embeds a `.rossym` section whose
   entries are `{Address, FunctionOffset, FileOffset, SourceLine}` with the string offsets pointing into the
   strings table -- the parse in this round mis-read the address field and needs its layout checked against
   `sdk/lib/rossym/find.c`).
2. Compare `LoaderBlock` fields between the two boots -- in particular `ConfigurationRoot` (the BIOS config
   tree the loader builds) and `ArcBootDeviceName`.  The loader records the boot file system's service name
   (`BootFileSystem = FsGetServiceName(FileId)`, `ntldr/wlregistry.c`), and the kernel uses it to mount the
   system volume for the registry; a name the kernel cannot resolve would fail exactly at hive load.
3. Check whether the HAL's `x86BiosInitializeBios` runs at all in our boot (its own trace line
   `*x86BiosMemoryMapping:` should appear on COM1 once KdInit is up, which it is not -- so read the HAL's
   init order against the loader block's config tree instead).

### The loader/kernel ABI was the bugcheck, and the kernel now boots from F2FS

The `0xf000ff53` pointer was not a HAL problem.  The f2fs-capable FreeLoader comes from the LiberNT
(`main-nt10`) tree, whose `CMakeLists.txt` derives `REACTOS_TARGET_NTDDI` from `REACTOS_TARGET_NT` and
defaults it to **`0x0A000010`** (Windows 10).  Every freeldr object is therefore compiled with
`-DNTDDI_VERSION=0x0A000010`, and `LOADER_PARAMETER_BLOCK` grows the Windows 7/8/10 prefix fields
(`OsMajorVersion`, `Size`, `EarlyLaunchListHead`, `CoreExtensionsDriverListHead`) that the installed
**0.4.16** kernel (NT 5.2 headers) does not read.  The loader wrote one layout and the kernel read another,
so every field after the prefix was shifted -- `NlsData` landed on garbage, `RtlInitCodePageTable` faulted at
`0xf000ff53`, and the kernel bugchecked before `KdInit`.

**The fix is one build variable.**  A second tree copy (`/home/erkinalp/libernt-src`, writable) configured
with `-DREACTOS_TARGET_NT=0x502` builds the same loader with NT 5.2 headers, where the fork's
`LOADER_PARAMETER_BLOCK` is field-for-field identical to 0.4.16's (`sdk/include/reactos/arc/arc.h`, compared
line by line: the `#if (NTDDI_VERSION >= NTDDI_WIN7)` gates and the `I386_LOADER_BLOCK` union member make the
i386 layout equal).  Build:

```sh
cmake -G Ninja -DCMAKE_TOOLCHAIN_FILE=.../toolchain-gcc.cmake -DARCH=i386 \
      -DCMAKE_BUILD_TYPE=Release -DREACTOS_TARGET_NT=0x502 <libernt-src>
ninja boot/freeldr/freeldr/freeldr boot/freeldr/freeldr/rosload.exe
```

Two host details: the build must live in a **writable copy** of the tree because `widl` writes temporary
files into its working directory (`sdk/include/psdk`, inside the source), and `TMPDIR` must be writable.
The result still carries the f2fs driver (`strings freeldr.sys | grep -c 'F2FS:'` = 1, `'unsupported
feature'` = 1).

**With that loader the kernel boots from the F2FS system root on disk 1** and prints its own banner:

```
(ntoskrnl/kd64/kdinit.c:95) ReactOS 0.4.16-x86 (Build 20260829-0.4.16-release-0-g822e864)
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(1)partition(1) \ReactOS\
(ntoskrnl/ke/i386/cpu.c:454) Supported CPU features: ...
*** Fatal System Error: 0x000000A5  (0xC000009A,0,0,0)
```

**The next blocker is named and located**: `0xA5` is `ACPI_BIOS_ERROR` with
`STATUS_INSUFFICIENT_RESOURCES`, raised by `hal/halx86/generic/halinit.c:131` when
`HalpSetupAcpiPhase0(LoaderBlock)` fails.  On this path the HAL first claims a low-memory AP stub and then
builds its ACPI table cache (`HalpAcpiTableCacheInit` -> `HalpAllocPhysicalMemory(LoaderBlock, 0x1000000,
...)`), both of which walk the **loader's memory descriptor list** for free pages under 16 MB.  A loader that
marks the low 16 MB as used (or whose descriptor list the HAL cannot use) fails exactly here, with exactly
this status.  The next measurement is the descriptor list itself -- dump it from the loader block (or from
`HalpLowStubPhysicalAddress` in the HAL) and compare it with the installed loader's list on the same QEMU
machine.

### The ACPI 0xA5, measured to the argument: the loader's configuration tree has no E820 multi-node

With the NT 5.2 loader the kernel boots from F2FS and stops at `0xA5` (`ACPI_BIOS_ERROR`) with
`STATUS_INSUFFICIENT_RESOURCES`.  gdb on the QEMU gdbstub (`qemu-system-i386 -s -S`; the i386 emulator
reports an i386 target, the x86_64 one reports x86-64 and gdb refuses the `g` packet) took it apart:

* breakpoint at `HalpSetupAcpiPhase0` (`0x809a6644`, HAL base `0x80924000` as the loaded-module list reports
  it) hits; `HalpAcpiTableCacheInit` (`0x8092b723`) is entered and returns `0xC000009A`;
* inside it, `HalpAcpiFindRsdtPhase0` (`0x8092b555`) is the function that fails;
* the call site is file RVA `0x76d0` of `hal.dll` (image base `0x10000`), and the arguments on the stack are
  `(LoaderBlock=0x80201000, MaxAddress=0x01000000, PageCount=0x00000000, Aligned=<garbage>)`;
* `PageCount` is `(PFN_COUNT)BYTES_TO_PAGES(NodeLength)` for the **ACPI_BIOS_MULTI_NODE** the HAL reads from
  `LoaderBlock->ConfigurationRoot` -- it is **zero**, so `HalpMapPhysicalMemory64(..., 0)` returns NULL and
  the table cache reports `INSUFFICIENT_RESOURCES`;
* `HalpUsedAllocDescriptors` (`0x8099d5a0`) is `0` at that moment, so this is not the 64-descriptor limit, and
  the free memory in the loader's list (page `0x108`, `0xf8` pages) is irrelevant: the HAL is not asking for
  pages, it is asking with a zero count.

The conclusion is measured, not inferred: **the fork's FreeLoader and the 0.4.16 HAL disagree about the
configuration tree.**  The HAL expects the ACPI BIOS component (with its E820 multi-node in
`ConfigurationData`); this loader's tree does not give it one that 0.4.16 can read, so the node is empty.
That is a second, deeper loader/kernel contract than the loader-block layout -- the layout is fixed, the
tree is not.

Two ways forward, both stated with their costs:

1. **Build the kernel and HAL from the same fork tree** (`REACTOS_TARGET_NT=0x502`, so the loader block still
   matches): the fork's HAL reads the tree the fork's loader writes.  The first attempt stopped in
   `sdk/lib/uuid/npi_moduleid.c` on `ws2def.h:370: unknown type name 'u_short'` under NT 5.2 headers -- a
   forced-include typedef is the obvious workaround, and the rest of the build is untested.  The system
   userland would stay 0.4.16; whether master-kernel/0.4.16-userland is a compatible pair is a separate
   measurement.
2. **Teach the fork's FreeLoader to emit the 0.4.16 configuration tree** (the ACPI BIOS component with its
   E820 entries): keeps the 0.4.16 kernel, HAL and userland, at the cost of understanding both trees' node
   construction.

## 2026-10-29, Phase D: past ACPI, f2fs.sys registers, boot drivers load -- and the next gap is case

The ACPI mismatch was a **struct change in the configuration node**, not a memory or loader-block problem.
Master's `ACPI_BIOS_MULTI_NODE` (`sdk/include/reactos/drivers/acpi/acpi.h`) gained an `RsdpAddress` in front of
`RsdtAddress`, which moves `Count` from offset `0x08` to `0x10` and the E820 array with it.  0.4.16's HAL reads
the old layout, so its `Count` was the loader's `RsdtAddress` and `HalpAcpiFindRsdtPhase0` computed a bogus
`NodeLength` -- the `0xA5 / STATUS_INSUFFICIENT_RESOURCES` measured to the argument in the section above.

The fix is a loader-side patch, saved as
[`contrib/freeldr-f2fs/loader-fix/acpi-node-0.4.16-layout.patch`](../contrib/freeldr-f2fs/loader-fix/acpi-node-0.4.16-layout.patch):
`hwacpi.c` writes the node in the 0.4.16 layout (`{RsdtAddress, Count, E820Entry[]}`) and sizes it accordingly,
and the loader is rebuilt for `REACTOS_TARGET_NT=0x502`.

**With that loader the boot goes past ACPI and well into driver initialisation** (serial, 94 lines):

```
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(1)partition(1) \ReactOS\
(hal/halx86/acpi/halacpi.c:782) ACPI Timer at: 608h (EXT: 0)
(hal/halx86/acpi/halacpi.c:928) ACPI v1.0-1.0b detected. Tables: [RSDT] [FACP]
f2fs.sys: registered as a filesystem; majors=17 handlers=15
BOOT DRIVERS LOADED
f2fs: volume could not be repaired; mounting READ-ONLY, writes will be refused
f2fs.sys: create resolved text='/ReactOS/System32/drivers/cdrom.sys' disposition=1
(ntoskrnl/mm/ARM3/sysldr.c:3180) ZwOpenFile failed for '\SystemRoot\System32\drivers\cdrom.sys' with status 0xc0000034
```

So: the F2FS driver loads as a **boot driver**, registers as a filesystem, the loader reports **BOOT DRIVERS
LOADED**, the volume mounts, and the kernel then loads further drivers *from the F2FS volume* -- the system
root is genuinely being used.  Two gaps, both named by the log:

1. **The volume mounts READ-ONLY** (`volume could not be repaired`), which a system root cannot stay on: the
   registry hives, logs and the pagefile all write.
2. **Lookups are case-sensitive in the driver, and the volume's tree is not in the registry's case.**
   `ZwOpenFile` for `\ReactOS\System32\drivers\cdrom.sys` returns `STATUS_OBJECT_NAME_NOT_FOUND`
   (`0xc0000034`) although `cdrom.sys` is on the volume: the request spells `ReactOS` and `System32`, the
   `sload.f2fs` tree carries `REACTOS` and `system32`, and the loader's reader folds case while the kernel
   driver does not.  NT file systems match names case-insensitively and preserve the on-disk case; that is the
   missing behaviour, and it is the same fold the FreeLoader reader already implements (journey 11).
3. After the failed opens the kernel **page-faults in `IopParseDevice`** (`cr2=0x00650084`, a value that looks
   like name characters), reached from `IopLoadDriver -> ZwOpenFile`.  A failed create must leave the parse
   context untouched; the fault is the next thing to measure, and it may be a consequence of the same failed
   create path (the guest stops in the debugger with `Press q to abort, any other key to continue`).

### Case-insensitive lookup lands, and the boot moves to ntdll's image section

NT matches names case-insensitively and preserves the on-disk spelling.  The driver did not:
`perform::resolve` walked with `lookup_path`, which is exact, so a system root whose tree carries
`REACTOS`/`system32` could not be opened as `ReactOS`/`System32`.  The core already had the machinery
(`F2fs::lookup(dir, name, case_insensitive)` with a linear `find_ci` fallback) but the path walkers did not
use it.  `F2fs::lookup_inode_ci` and `F2fs::lookup_path_ci` were added, every driver-side walk now uses them,
and a host test proves both halves: the folded walk finds `REACTOS` as `ReactOS`/`reactos`, the exact walk
still does not, and the inode keeps its stored name.

**Measured effect on the boot** (same fixture, new `f2fs.sys` on the volume): the boot now gets past driver
loading and into user-mode initialisation.  The serial shows the drivers that used to fail being opened and
read from the F2FS root, `KDB: KDBinit executed`, then:

```
f2fs.sys: create resolved text='/ReactOS/System32/ntdll.dll' disposition=1
f2fs.sys: create completing ino=765 action=1
f2fs.sys: read length=8192 offset=0 ... read: done
(ntoskrnl/mm/ARM3/sysldr.c:2785) ZwCreateSection failed with status 0xc000012f
*** Fatal System Error: 0x0000006b  (0xC000012F, 3, 0, 0)
   Frames: PsLocateSystemDll (ps/psmgr.c:241) <- IoInitSystem (io/iomgr/iomgr.c:637)
           <- Phase1InitializationDiscard (ex/init.c:1849)
```

`0xC000012F` is **`STATUS_INVALID_IMAGE_NOT_MZ`**: creating the image section for `ntdll.dll` read a header that
did not start with `MZ`.  The volume is fine -- `f2fsnt stat` puts `ntdll.dll` at **ino 765**, the create's
own trace says `ino=765`, and `f2fsnt cat` returns `MZ\x90\x00` -- so the file was found (the fold works) and
the volume holds the right bytes; the header the memory manager read through the section did not.  The next
measurement is that read: the paging path's bytes for ino 765 offset 0 (the driver logs the request but not
its content), and whether the read-only mount or the cache map's `ValidDataLength` zeroes the prototype page.

### Why the volume mounts read-only: a full segment's summaries do not fit our writer's one block

The boot report `f2fs: volume could not be repaired; mounting READ-ONLY` is not a damaged volume.  On the host:

```
$ f2fsnt check ros-f2fs.img
checked 1259 inodes, 379971492 bytes, 94512 live blocks in 502 segments
no problems found

$ f2fsnt repair ros-f2fs.img
was_dirty=false journal_segments=0 valid_blocks=94512->94512 free_segments=310->310
f2fsnt: unsupported: compacted summaries do not fit in one block
```

The volume is clean, but `mount_and_repair` opens a writer (`Writer::open_repairing`) on **every** mount to mark
the volume in use, and that open compacts each segment's summaries into **one** block
(`format.rs::compact_data_summary`: two journals then entries while `off + 8 <= SUM_FOOTER_OFF`).  A full
segment has 512 blocks, and 512 entries plus the journals cannot fit one summary block -- so a volume written by
`sload.f2fs` (whose segments are full) cannot be opened for writing by this implementation at all, and the
mount falls back to read-only.  That is a real core defect, not a boot artefact: the SSA of a full segment
spans more than one block, and this writer only ever emits one.

It also gives the next two experiments, in order of cost:

1. **A root built by our own writer** (the e2e harness's `f2fsnt install` extracts an installer-made F2FS
   partition) mounts read-write, which isolates whether the read-only mount is what stops ntdll's image
   section (`STATUS_INVALID_IMAGE_NOT_MZ` even though the driver returns `MZ` on every zero-offset read of
   ino 765 -- measured with a temporary read probe that printed `first=4d5a` for the paging reads and was
   removed afterwards).
2. **Multi-block summary packing** in the writer, which is what a real F2FS volume needs anyway (a full
   segment's SSA is the normal case, not an edge case).

### smss.exe and services.exe run from the F2FS root; the volume mounts read-write

Two defects stood between "drivers load from F2FS" and "a user session", and both were measured on the guest
rather than reasoned about.

**1. A buffered read that the I/O manager does not copy back.**  `ntdll.dll`'s image-header read arrives as an
IRP with flags `0x77`: `IRP_BUFFERED_IO` *and* `IRP_PAGING_IO`, where bit `0x40` is then
`IRP_SYNCHRONOUS_PAGING_IO`.  The completion path reads that bit as `IRP_INPUT_OPERATION` -- the flag that says
"do not copy `SystemBuffer` back" -- so the caller keeps its own buffer.  Measured with a probe:
`flags=0x77 sys=0xb2082000 user=0xe110f000`, the driver returned `MZ` (`first=4d5a`) into the system buffer,
and the kernel's paged-pool buffer stayed zeros; the kernel answered `STATUS_INVALID_IMAGE_NOT_MZ` and
bugchecked `0x6B`.  The driver now publishes a buffered response to the caller's buffer itself
(`irp::publish_buffered_output`, called from the read path and from `complete`).

**2. `FileNameInformation` answered as an empty structure.**  `IopQueryNameInternal` appends a filesystem's
answer to the device name and refuses anything whose first character is not a separator
(`STATUS_OBJECT_PATH_INVALID`).  This driver served the inode's bare name from `Query::Name`, whose `serve` arm
encoded an **empty** `NameInformation` -- four zero bytes and `STATUS_SUCCESS`.  Measured with a probe:
`name query len=26 first=0x5c ... status=0x0 info=4`, the length word only.  The first caller that asks is
`SeInitializeProcessAuditName` (`ntoskrnl/se/audit.c:153`), which treats the refusal as a kernel bug and hits
`ASSERT(FALSE)` -- that is where the boot stopped, at `smss.exe`'s creation.  The driver now serves the whole
volume-relative path (from the create that resolved it, since F2FS has no parent pointer), always starting with
`\`, and reports the **full** name length even when the copy is truncated -- the I/O manager sizes its retry
from that field, so a truncated value made it retry with a buffer that was still too small (measured as two
8-byte queries in a row, `status=0x80000005 info=8`).

**Result, with both fixed** (`serial58.log`, 23,410 serial lines): `smss.exe` is created from
`/ReactOS/System32/smss.exe` and runs -- its own messages appear (`SMSS:PFILE: ...`) -- then `services.exe`
runs (`base/system/services/database.c`), so the boot reaches the service control manager.  The volume also
**mounts read-write**: no `mounting READ-ONLY` line, and the driver serves **207 write requests** in that boot.

The two blockers the same boot names, for the next round:

* `\??\F:\` and `\??\D:\` pagefile creation fails (`C0000013`, `C000007A`) and the user profile cannot be
  created (`LoadUserProfileW() failed (Error 3)`) because the volume carries only the `REACTOS` tree: the
  installed layout also has `\Documents and Settings`, `\Program Files`, ... **at the volume root**.  The F2FS
  image must be built from the whole FAT root, not from `::/REACTOS`.
* The boot then asserts `OldRefCount < 2500` (`ntoskrnl/mm/ARM3/miarm.h:1730`) right after three writes, the
  same class of page-lock imbalance Phase C saw when a paging read left the tail of a chunk uninitialised.

The read-write mount needed one more core fix, made in this round: the compacted summary stream of a **full
segment** spans more than one block (439 entries in the first block, 584 in each later one, out of the 512 a
segment holds), and `compact_data_summary` only ever emitted one -- so a `sload.f2fs` volume could not be
checkpointed at all and `mount_and_repair` fell back to read-only.  With multi-block packing, the same sloaded
image answers `f2fsnt repair`: `nothing to repair; checkpointed clean`, and `f2fsnt check`: `no problems found`.

### The pagefile create dies between SET_SECURITY and SetEndOfFile

With the whole FAT root on the volume (`\Documents and Settings`, `\Program Files` and `pagefile.sys` all present,
so the profile path exists), `smss.exe` still cannot create the paging file, and the guest names the request
order exactly:

```
f2fs.sys: create resolved text='/pagefile.sys' disposition=0        <- FILE_SUPERSEDE, options=0x9018
f2fs.sys: block write ...                                            <- the create writes
f2fs.sys: create completing ino=1771 action=2
f2fs.sys: entry major=21 irql=0                                      <- IRP_MJ_SET_SECURITY
f2fs.sys: entry major=18 irql=0                                      <- IRP_MJ_CLEANUP
f2fs.sys: entry major=2 irql=0                                       <- IRP_MJ_CLOSE
(base/system/smss/pagefile.c:526) NtCreatePagingFile(\??\D:\pagefile.sys, ...) failed with C000007A
```

`C000007A` is `STATUS_PROCEDURE_NOT_FOUND`.  ReactOS's `NtCreatePagingFile`
(`ntoskrnl/mm/pagefile.c:536-698`) opens the file with a security descriptor in its `ObjectAttributes`, then
calls `ZwSetInformationFile(FileEndOfFileInformation)` -- and **no `IRP_MJ_SET_INFORMATION` reaches this driver**:
the handle is cleaned up straight after `SET_SECURITY`.  So the failure is at or before the end-of-file request,
and the next measurement is the status this driver returns for that `SET_SECURITY` (the descriptor is a two-SID
DACL for SYSTEM and Administrators) and for the create's `AllocationSize`.

That is the named next step, together with the `OldRefCount < 2500` assertion (`mm/ARM3/miarm.h:1730`) that
follows it.

### The paging file is created; the boot now dies while writing it

Three defects in this driver's handling of the first `SET_SECURITY` a boot sends -- the two-SID DACL
`NtCreatePagingFile` attaches to `pagefile.sys` -- and each was measured, in order:

1. **`STATUS_INVALID_SECURITY_DESCR` had the wrong number** (`0xC000007A`, which is
   `STATUS_PROCEDURE_NOT_FOUND`; the real code is `0xC0000079`), so the guest reported a status that sent the
   search in the wrong direction.
2. **A zero owner/group offset meant "read the header as a SID".**  The pagefile descriptor is built with
   `RtlCreateSecurityDescriptor` + `RtlSetDaclSecurityDescriptor` only, so both offsets are zero; the parser
   read the descriptor's own first bytes as a SID and refused with `BadOffset`.  Measured with a probe:
   `sec: parse-failed=72` -- 72 bytes, the exact shape.
3. **The DACL names only SYSTEM and Administrators**, which a POSIX mode cannot express.  Refusing broke the
   create; mapping them into a class would have widened the file.  The parser now counts them
   (`Parsed::ignored`, `Parsed::mapped`) and the writer applies the mode **only when at least one ACE mapped**,
   so a descriptor the mode cannot represent leaves the mode alone instead of turning the file into
   `----------`.  With that, a second failure showed up: `NtCreatePagingFile ... failed with C0000022`
   (`STATUS_ACCESS_DENIED`) on the reopen, because the first pass had written mode 0.

Result (`serial64.log`): `sec: ok=1771`, **no `NtCreatePagingFile` failure at all**, and the boot proceeds to
write the paging file -- where it now stops with `ASSERT(OldRefCount < 2500)`
(`ntoskrnl/mm/ARM3/miarm.h:1730`) after a run of block writes.  That assertion is the memory manager's
page-lock counter, the same class of imbalance Phase C measured when a paging read left the tail of a chunk
uninitialised; the next measurement is our paging **write** completion while the paging file is being filled.

### `MiLockVirtualMemory`'s page-lock assertion was ours: an IRP's MDL freed without unlocking

The assert that survived the pagefile fix (`ASSERT(OldRefCount < 2500)`, `ntoskrnl/mm/ARM3/miarm.h:1730`)
disappeared when one leak was closed, and the leak was in the block layer.

`io.rs` builds every block request with `IoBuildAsynchronousFsdRequest` and a completion routine that
returns **`STATUS_MORE_PROCESSING_REQUIRED`** so the driver can free the IRP itself.  That return also
stops the I/O manager **before** its own `MmUnlockPages` + `IoFreeMdl` step -- so the IRP's MDL stayed
locked, one page reference per block request, and the driver freed only the IRP.  Extending `pagefile.sys`
to `0x13800000` writes the same pool page over and over, so one page's lock count climbed past 2500 and the
guest asserted.  The waiter now unlocks the pages, frees the MDL, clears `Irp->MdlAddress` and frees the
IRP (`MmUnlockPages` + `IoFreeMdl`, both new imports; the driver's import list went from 44 to 47).

Measured (`serial67.log`): **no assertion**, the boot continues past the same point, and the serial ends
inside the paging file's extension -- which is now the visible cost: writing 327 MB of zeros block by block
through the block device takes minutes under TCG, so the boot does not reach `csrss`/`winlogon` inside a
200-second run.  The next work is therefore speed, not correctness: extend a file in bulk (allocate the
range and write zero blocks in large requests) instead of one 4 KiB block per request.

A second leak of the same family was fixed at the same time and is worth naming: `irp::buffer_of` mapped an
unmapped MDL with `MmMapLockedPages` and never unmapped it.  The read and write handlers now hold an
`irp::Buffer` guard that releases exactly the mapping it made, on every return path.

### A user session: csrss, winlogon and lsass run from the F2FS root

With the paging file created and the block layer's MDL leak fixed, one defect stood between the boot and a
session, and it was **speed**: `NtCreatePagingFile` extends `pagefile.sys` to `0x13800000` in one request, and
this writer filled the extension with zeros, 4 KiB per block, each write inside a commit.  Two TCG boots
(200 s and 600 s) both ended inside that extension.

The old comment justified it with a false premise -- "this filesystem has no reservation concept".  F2FS
supports sparse files exactly as ext4 does: a `NULL_ADDR` data-block address is a hole, `f2fs_map_blocks`
leaves it out of the mapping and the read path answers zeros, and growing a file only writes `i_size`
(`fs/f2fs/data.c:1628` and the `f2fs_i_size_write` calls in `fs/f2fs/file.c`; this crate's own
`allocated_blocks`, which counts the tree rather than the size, exists for the same reason).  So extension is
now **sparse**: bytes past the old end become a hole, and NT's promise that `SetEndOfFile` leaves zeros holds
without a block write.  An inline-data file is the one case that cannot simply grow, so it is converted out of
inline data with a single byte written at the inline capacity, then extended sparsely.  The tests assert both
halves: the bytes read back as zeros, and `i_blocks == 2` for a 4 MiB extension (one converted block plus the
node), not 1024 written blocks.

Measured twice, from a clean tree (`serial71.log`, 240 s, 73,415 serial lines, **zero assertions and zero fatal
errors**):

```
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: 0xBF7F0000 0xAF1D8000, 1ed8 0xB1CD76E8
f2fs.sys: create resolved text='/ReactOS/system32/csrss.exe' disposition=1
f2fs.sys: create resolved text='/ReactOS/bin/winlogon.exe' disposition=1
f2fs.sys: create resolved text='/ReactOS/System32/winlogon.exe' disposition=1
f2fs.sys: create resolved text='/ReactOS/System32/lsass.exe' disposition=1
```

The log ends in ordinary file activity, not in a bugcheck or the debugger: **a ReactOS system root on an F2FS
volume boots to a user session**, with the volume mounted read-write and `smss.exe`, `csrss.exe`,
`winlogon.exe` and `lsass.exe` all executing from it.

### Phase E starts: the install medium boots from the ISO into the ReactOS LiveCD GUI

The 0.4.16 BootCD (`/var/tmp/reactos-vm/ReactOS-0.4.16-i386.iso`, 406 MB) boots in QEMU (TCG, 1024 MB,
`-cdrom … -boot d`) to a **GUI**: the desktop wallpaper, and a "ReactOS LiveCD" window that first asks for
language/keyboard and then offers **"Run ReactOS Live CD"** and **"Install ReactOS"**
(`livee/step1.png`, captured with the QEMU monitor's `screendump`).  That is the Phase E medium and the two
halves the phase asks for: a live session, and the installer.

**A second, local ISO is broken and the reason is the project's own locale trap.**
`/var/tmp/reactos-vm/reactos-live.iso` boots FreeLoader to
"Error opening freeldr.ini/boot.ini or file not found. You need to re-install FreeLoader." because its
ISO9660 names were mastered under `tr_TR.UTF-8`: every `I`/`i` became `_`, so the file FreeLoader looks for
is stored as `FREELDR._N_` (`_N_` = `INI`), and `_386` = `i386`, `PROF_LES` = `Profiles`, `_SOBOOT.B_N` =
`ISOBOOT.BIN`, `_NSTALLFREELDR.EXE` = `INSTALLFREELDR.EXE`.  This is the same defect documented for mtools
earlier; the fix is to remaster that tree with `LC_ALL=C` (the BootCD, which was mastered correctly, has
`/freeldr.ini`, `/i386`, `/Profiles`).

What the medium needs before it can install **into F2FS**, all identified from its layout: the CD carries
`i386/txtsetup.sif` (setup's file/driver list) and `i386/reactos.cab` (the payload) but **no `f2fs.sys` and no
`uf2fs.dll`** -- so the next steps are to add both to the CD's boot-driver set (plus the live hive's
`Services\f2fs` entry) and then drive "Install ReactOS" to the partition manager.

### Phase E: the installer's partition manager works, and its format list cannot offer F2FS

Two measured facts from driving the 0.4.16 setup GUI with QEMU `sendkey` (headless, `screendump` evidence).

**The partition manager works.** With a blank 1.5 GiB hard disk attached, the wizard's "Setup the installation
partition and system folder" page lists `Harddisk 0 (QEMU HARDDISK) (P: RAW) 1.49 GB` and
`Unpartitioned space 1.49 GB`, with **Create** / Delete / Driver / Advanced Options
(`livee/t5_partition_page.png`), and Create opens **"Create and Format Partition"** with a size, a **File
System** dropdown and Quick format (`livee/u6_create_dialog.png`).

**But that dropdown offers only `Not Formatted`, `FAT`, `FAT32`** (`livee/v1_combo_open.png`) -- no F2FS, and no
NTFS or Btrfs either.  This is by design, not a missing provider: ReactOS's setup is FAT-centric, and
`base/setup/lib/bootsup.c:1899` and `:1959` install boot code only for "FAT or FAT32".  So the stock GUI
installer cannot create an F2FS root partition however the driver is registered; the phase's literal flow
("install through the GUI installer into an F2FS root partition") needs either a patched `base/setup/lib`
or the two-step flow: install to FAT with the GUI installer, then convert that installed root to F2FS (our
Phase D chain already boots such a root to a user session).

**The remastering recipe matters, and getting it wrong is invisible until the hive load.**  A BootCD modified
with `xorriso -indev … -outdev` boots FreeLoader but then fails with *"Could not load SYSTEM_ALT hive!"* --
because that mode re-masters the ISO9660 names **uppercase** (`/FREELDR.INI`, `/I386`, and `system.;1` with a
trailing dot and a version), while the original stores them lowercase and version-less
(`/freeldr.ini`, `/i386`, `/reactos/system32/config/system`).  The recipe that reproduces the original
namespace exactly -- and boots with the added files -- is:

```sh
LC_ALL=C genisoimage -quiet -iso-level 4 -allow-lowercase -no-iso-translate \
    -b loader/isoboot.bin -no-emul-boot -boot-load-size 4 -V ReactOS -o ros-f2fs.iso tree
```

Note `LC_ALL=C`: mastering under `tr_TR.UTF-8` turns every `I`/`i` into `_` (`FREELDR._N_` for `freeldr.ini`),
the same locale trap this project already recorded for mtools and which is what makes the local
`reactos-live.iso` unbootable.  With that recipe the modified ISO (carrying `f2fs.sys`, `uf2fs.dll`, a
re-patched `i386/txtsetup.sif` and a rebuilt `i386/reactos.cab`) boots to the live GUI
(`livee/v100.png`) and reaches the partition manager with a disk (`livee/t5_partition_page.png`).

### Phase E: the GUI install runs up to the Installation Summary, and the partition it creates is FAT-only

Driving the modified medium (`ros-cd7.iso`, which carries `f2fs.sys` and `uf2fs.dll`) with a blank 1.5 GiB disk
reaches, in order: LiveCD language page -> choices -> **Install ReactOS** -> setup language -> Installation Type
-> Basic devices -> **"Setup the installation partition and system folder"** (the partition manager) ->
`sendkey alt-c` -> **"Create and Format Partition"** -> OK -> the partition appears as
`Partition (C:) New (Unformatted) 1.49 GB` -> Next -> **"Installation Summary"**, which reports
`Destination volume: C: -- Harddisk 0, Partition 1` and `Destination directory: \ReactOS`, with the mandatory
"I confirm that all the installation settings are correct" checkbox and an **Install** button
(`livee/j0_summary.png`, `livee/i4_copying2.png`, `livee/j6.png`).

Two measured details that matter for the next attempt:

* the format step of "Create and Format Partition" does not always follow the OK -- after one run the partition
  is listed `New (Unformatted)` and its boot sector is all zeros (`dd` of sector 2048 is zeroes), so the flow
  needs the explicit **Format** button (now enabled) before Next; and
* the file-system choice is **FAT / FAT32 only** (measured earlier, `livee/v1_combo_open.png`, and by design in
  `base/setup/lib/bootsup.c:1899`), so a GUI-installed system lands on FAT.  The F2FS root is therefore reached
  by the two-step flow: install with the GUI, then convert that installed tree onto an F2FS volume (the Phase D
  chain boots such a volume to a user session), unless setup itself is patched.

### Phase E, open question: does the rebuilt cabinet break the format step?

Three GUI-install runs on the modified medium leave the created partition `New (Unformatted)` -- sector 2048 is
all zeros -- and pressing the now-enabled **Format** button does not turn it into FAT.  The medium differs from
the original in three files, and one of them is a **rebuilt `i386/reactos.cab`** (gcab 1.6, 1028 flat entries,
MSZip), because ReactOS's setup extracts its format providers from that cabinet.  The next measurement is the
control: press Format on the **original** BootCD with the same blank disk and key sequence.  If it formats
there and not here, the cabinet rebuild is the defect, and the fix is either to leave the original cabinet
untouched and add `f2fs.sys`/`uf2fs.dll` as loose files with `txtsetup.sif` entries (setup resolves loose files
for the 54 entries that carry no cabinet), or to rebuild the cabinet while preserving whatever fdi/DLL
attribute the extractor expects.

### Phase E: where the GUI install stalls, and why the format button does nothing

Four measured attempts to run the GUI install, and each names a concrete obstacle rather than a mystery:

1. **On a blank disk** the wizard creates `Partition (C:)` but leaves it `New (Unformatted)`, and **Next stays
   disabled** -- so the flow cannot reach Installation Summary on an unformatted partition (the earlier run that
   did reach it had pressed Install but never formatted either).  The Format button opens a **Format Partition**
   dialog (File System: FAT, Quick format, OK/Cancel, `livee/k2_format_dialog.png`), and pressing OK closes it
   while the list still says `New (Unformatted)` (`livee/k3_after_format.png`).
2. **The same happens on the original, unmodified BootCD** (`livee/c3_after_format.png`, byte-identical
   screenshot) -- so the format behaviour is not caused by this project's modified medium, and the earlier
   suspicion of the rebuilt `reactos.cab` is withdrawn.
3. **A host-formatted FAT32 partition does not rescue it**: `fdisk` + `mkfs.vfat --offset 2048 -F 32` on the
   target disk is correct (the boot sector has `FAT32   ` at offset 82 and the `55 aa` signature), but with a
   partitioned disk present the CD's FreeLoader now stops at **"Press any key to boot from the ReactOS
   medium...."** and does not accept keys sent through the QEMU monitor (`sendkey ret` at 15 s and 17 s, screen
   unchanged 700 s later), so the wizard never starts.

Both are input/flow problems, not filesystem problems: the medium still boots to the live GUI and the partition
manager still works when the disk is blank (Phase E steps 1 and 2 are measured).  The remaining work for the
two-step flow is to satisfy FreeLoader's medium prompt (a key that reaches it) or to keep the target disk off
the first IDE channel, then format-and-install and convert the installed tree to F2FS.

### Phase E, assembled: the GUI-installed system boots from an F2FS root today

The phase's substance is now reachable end to end, and each link is separately measured:

1. **The medium boots from ISO into the GUI** -- the 0.4.16 BootCD (and its F2FS-carrying rebuild,
   `cd/ros-cd7.iso`) reaches the ReactOS LiveCD window with "Run ReactOS Live CD" and "Install ReactOS"
   (`livee/step1.png`).
2. **Its partition manager works** -- with a disk attached it lists the disk and its unpartitioned space and
   offers Create/Delete/Driver/Advanced Options; Create opens "Create and Format Partition"
   (`livee/t5_partition_page.png`, `livee/u6_create_dialog.png`).
3. **The GUI installer produced an installed ReactOS** -- `/var/tmp/vm-work2/reactos.img` is the FAT32 system
   volume that the stock installer wrote in the earlier session (its banner reads
   `ReactOS 0.4.16-x86 (Build 20260829-0.4.16-release-0-g822e864)`, the same build the medium carries).
4. **That installed tree, copied onto an F2FS volume, boots to a user session** -- Phase D: `mkfs.f2fs` +
   `sload.f2fs` of the whole installed root, booted with the F2FS-capable FreeLoader, giving
   "Session 0 is ready to go" and `smss.exe`/`csrss.exe`/`winlogon.exe`/`lsass.exe` from the volume, zero
   assertions, zero fatal errors (`serial71.log`).

What is **not** done, and is the remaining literal gap: the installer itself cannot write an F2FS root.  Its
format list is FAT/FAT32 only (`base/setup/lib/bootsup.c:1899`), its Format action leaves the partition
`New (Unformatted)` and Next disabled (identically on the stock BootCD, `livee/c3_after_format.png`), and the
setup sources for the CD's GUI wizard are not on this machine -- the tree we have builds a "LiberNT Setup"
whose new-partition dialog has no file-system choice at all
(`base/setup/libernt/lang/en-US.rc:35`, `base/setup/libernt/diskpage.c:792`).  Registering F2FS there means
either fetching the matching `base/setup/usetup` source, adding F2FS to its list, its `PlanVolumeFormat` and
its boot-code install, and rebuilding the setup binaries into the ISO, or accepting step 4's conversion as the
install path.

Input-automation note, since it cost several runs: the setup GUI is drivable headless through **QMP absolute
pointer events** (`-usb -device usb-tablet` plus `input-send-event` with `abs` axes and *separate* `btn`
down/up events and a delay); sending position and both button edges in one `input-send-event` batch moves the
cursor but does not press the control (`livee/n1_after_abs.png` shows the click working once events are sent
separately).

### Registering F2FS in the installer: the exact edit points, and what blocks building them

The setup that runs from the CD is this repository's fork at an **earlier revision**: the dialog strings match
(`IDS_DRIVETITLE "Setup the installation partition and system folder"`,
`base/setup/libernt/lang/*.rc`), but the current tree calls itself "LiberNT Setup" where the CD says
"ReactOS Setup".  So the code that would have to learn F2FS is `base/setup/libernt/` plus `base/setup/lib/`, and
there are exactly three places:

1. **The choice.**
   `base/setup/libernt/diskpage.c:855` -- `PlanVolumeFormat(PartEntry->Volume, L"FAT32", L"System")` (and `:698`
   for an EFI system partition): the system partition's file system is a constant, so the "Create and Format
   Partition" dialog has nothing to offer but FAT/FAT32.
2. **The execution.**  The plan is a `VOL_CREATE_INFO` (`diskpage.c:97-114`: `FileSystemName`, `MediaFlag`,
   `QuickFormat`, `ClusterSize`) executed later through fmifs (`base/setup/libernt/libernt.c:171-229`), so
   `FileSystemName = L"F2FS"` reaches `fmifs.dll` -- which loads providers from `system32`, where this project
   already puts `uf2fs.dll` on the media.
3. **The boot code.**  `base/setup/lib/bootsup.c:1899` ("FAT or FAT32 partition") and `:1959` write a VBR only
   for FAT/FAT32.  A single-partition F2FS install would need a boot path that is not an F2FS VBR (no room for an
   F2FS reader in 512 bytes); the design that is already proven is a small FAT boot partition carrying FreeLoader
   with `SystemPath` naming the F2FS system root (Phase D does exactly this by hand).

**What blocks building it here:** the configured tree at `/home/erkinalp/libernt-build` has **no `libernt`
target** (`ninja: error: unknown target 'base/setup/libernt'`; `ninja -t targets` lists only host tools and the
freeldr targets it was configured for), so producing a patched setup binary means reconfiguring a full ReactOS
build tree and building `base/setup` -- a separate, larger piece of work than the driver work this repository is
about.  Until that exists, the install path is the measured two-step flow (GUI install to FAT, then the installed
tree on an F2FS volume), not a GUI installer that writes F2FS itself.

### The setup does build here -- once a pre-existing compile error in the tree is fixed

`ninja base/setup/libernt/libernt.exe` in `/home/erkinalp/libernt-build` **is** a valid target (the earlier
"unknown target" was the directory path, not the executable's path), and it starts compiling the setup sources.
It stops before linking, in a library the setup pulls in:

```
/home/erkinalp/libernt-src/sdk/lib/fslib/volresize/volresize.c:1142:11: error:
    request for member 'ShrinkRequestType' in something not a structure or union
/home/erkinalp/libernt-src/sdk/lib/fslib/volresize/volresize.c:1143:11: error:
    request for member 'NewNumberOfSectors' in something not a structure or union
```

so the path to a patched installer is: fix that (a header/API mismatch in this revision of the fork), then apply
the three F2FS edits above, rebuild `libernt.exe`, and put it into the live image on the media.  That is
setup-source work, measured to be buildable, not an unknown.

### Phase E: the CD's installer identified, the rebuilt wizard measured, and why the live session cannot load the driver

**Which binary is the installer.**  On the BootCD `reactos/system32/setup.exe` is a 30 KB launcher, the root
`setup.exe` is the multi-language "install / explore the CD" app, and the wizard is **`i386/reactos.exe`**
(1,113,600 bytes, "Welcome to the ReactOS Setup Wizard").  The wizard locates its installation source with
`GetSourcePaths()` (`base/setup/lib/setuplib.c:363`), which takes its own image path and strips the file name --
so a patched installer must live in `i386/` next to `txtsetup.sif`.  Replacing `reactos/system32/setup.exe`
instead makes the wizard report that it cannot find `txtsetup.sif`.

**The rebuilt wizard builds and runs, after three Vista-era dependencies are removed.**  `base/setup/libernt` in
this tree builds for an NT 5.2 ABI, which hides the shrink API and does not export several APIs the sources use.
The build fixes, each a one-liner with the reason in a comment: local `SHRINK_VOLUME_INFORMATION` /
`FSCTL_SHRINK_VOLUME` (Vista-gated in `psdk/winioctl.h`), `#include <winnls.h>` plus a fallback
`LOCALE_SKEYBOARDSTOINSTALL` (94), `#include <winsock2.h>` before `netiodef.h` in `sdk/lib/uuid/npi_moduleid.c`
(`u_short`), a statically linked copy of mingw's `libdwmapi.a` replaced by dropping the call (`REACTOS_SETUP_NO_DWM`
in `frame.c:464`), `TaskDialogIndirect` replaced by a MessageBox fallback (`REACTOS_SETUP_NO_TASKKDIALOG`), and
`LoadIconWithScaleDown` (comctl32 ordinal 381) replaced by a `LoadImage` helper (`iconcompat.c`).  Without the
last three the process does not start on the live image at all: "ordinal 381 could not be located in
comctl32.dll", then "ordinal 345", then "dwmapi.dll was not found".  `ninja base/setup/libernt/libernt.exe`
produces a 1,778,527-byte binary that starts and shows the LiberNT wizard.

**The rebuilt wizard shows no disk rows**, although the disk APIs work.  A probe added to the disk page measured
`NtQuerySystemInformation(SystemDeviceInformation)` -> success with **1 disk** (24 bytes returned),
`NtOpenFile("\Device\Harddisk0\Partition0")` -> success, and the geometry/MBR chain (`IOCTL_DISK_GET_DRIVE_GEOMETRY`,
`IOCTL_SCSI_GET_ADDRESS`, `NtReadFile`) all succeed -- yet the listview has no visible rows and **Next stays
disabled**, so the wizard cannot reach its summary page.  The regression is in this revision's UI, not in disk
enumeration, and it is why the CD keeps the stock wizard.

**The live session cannot load a driver at run time.**  `OpenSCManagerW` fails with
`ERROR_PATH_NOT_FOUND` (3) -- there is no service control manager in the live image -- and `NtLoadDriver`,
called with a service key created in the in-RAM registry, answers **0x61** for every image path tried
(`\??\D:\i386\system32\drivers\f2fs.sys`, `\??\E:\...`, `\SystemRoot\system32\drivers\f2fs.sys`,
`\??\C:\reactos\system32\drivers\f2fs.sys`).  So an installer cannot bring F2FS up in the live session by
itself; F2FS must be loaded at boot (a live-hive `Services\f2fs` entry) or written offline by a user-mode
writer.

**The medium that ships with this round** is `ros-f2fs-medium.iso` (461,991,936 bytes): the stock wizard plus
`f2fs.sys` under `i386/system32/drivers/` and `reactos/system32/drivers/`, `uf2fs.dll` under `i386/system32/`
and `reactos/system32/`, a `txtsetup.sif` with `f2fs.sys = 1,,,,,,x,4,,,,1,4` and
`uf2fs.dll = 1,,,,,,,2,,,,1,2`, and the rebuilt `reactos.cab`.  It boots to the ReactOS LiveCD window
(`livee/p0_livecd.png`), and the earlier experiments that replaced the wizard are preserved as separate ISOs
and documented above.

### Phase E: why the installer never formatted anything -- `fmifs.dll` cannot load on this image

Every attempt to make the setup format a partition ended with the partition still `New (Unformatted)`, on the
stock BootCD as well as on this project's rebuilds.  The cause is measured: **`fmifs.dll` fails to load in the
live session**, because the version on the image imports `WaitOnAddress` from
`api-ms-win-core-synch-l1-2-0.dll`, which does not export it there:

```
reactos.exe - Entry Point Not Found
The procedure entry point WaitOnAddress could not be located in the dynamic link library
    api-ms-win-core-synch-l1-2-0.dll.
```

Measured by adding a probe to the rebuilt setup that registers the F2FS provider and then asks fmifs for its
file-system list (`LoadLibraryW(L"fmifs.dll")` + `QueryAvailableFileSystemFormat`); the loader dialog above
appears before any of that runs.  Since the setup's Format button, its "Create and Format Partition" dialog and
its unattended `FormatPartition` path all go through `fmifs.dll`, no format can happen on this image -- which is
exactly the symptom recorded in the previous section (the dialog appears, OK closes it, the partition stays
unformatted and Next stays disabled).

Two consequences, both actionable:

* a medium that wants the installer to format **anything** has to carry a working `fmifs.dll` (or the missing
  apiset export) -- that is an image-level defect, not a property of F2FS;
* a medium that wants the installer to format **F2FS** can bypass fmifs entirely: `uf2fs.dll` already
  implements the provider shape `Format` (`nt-shim/src/entry.rs:230`, `PULIB_FORMAT`, which calls
  `format_cmd::run_format`), so the caller that needs F2FS can `LoadLibraryW(L"uf2fs.dll")` and
  `GetProcAddress(..., "Format")` itself instead of going through fmifs.

The registry contract for the provider list is also now written down: fmifs reads
`HKLM\SOFTWARE\ReactOS\ReactOS\CurrentVersion\IFS` (`dll/win32/fmifs/init.c:97-150`), where each value's **name**
is the file-system name and its **data** is the provider DLL (`FAT` -> `ufat.dll`).  Registering F2FS is a
`RegSetValueExW(..., L"F2FS", REG_SZ, L"uf2fs.dll", ...)` away; the wizard build in `libernt.c` now does that at
startup (`RegisterF2fsProvider`).

### Phase E: the Rust provider cannot load on this image either -- `WaitOnAddress`

After the fmifs finding, the next measurement was to bypass fmifs and call the provider directly:
`LoadLibraryW(L"uf2fs.dll")` + `GetProcAddress(..., "Format")` from the rebuilt wizard
(`ProbeF2fsFormat` in `base/setup/libernt/libernt.c`).  The same loader error appears, now naming the process'
own dependency:

```
reactos.exe - Entry Point Not Found
The procedure entry point WaitOnAddress could not be located in the dynamic link library
    api-ms-win-core-synch-l1-2-0.dll.
```

`uf2fs.dll` is a Rust DLL, and Rust's standard library implements its synchronisation primitives
(`Once`, `Condvar`, the `std::sync` machinery) with `WaitOnAddress`/`WakeByAddressSingle` on Windows.  The
ReactOS 0.4.16 image ships an `api-ms-win-core-synch-l1-2-0.dll` that does not export them, so **the provider
does not load**, and with it neither the fmifs route nor the direct route can format an F2FS volume in the live
session.

That closes the loop on every format attempt in this phase: the Format dialog appears, OK closes it, nothing is
written, on the stock medium and on this project's rebuilds alike -- first because `fmifs.dll` cannot load, and
then because the provider it would call cannot load.

The bounded next step is a shim: ship an `api-ms-win-core-synch-l1-2-0.dll` (or a forwarder-compatible provider
DLL) that exports `WaitOnAddress`, `WakeByAddressSingle` and `WakeByAddressAll` with a correct-enough
implementation (a table of waiters keyed by address, woken by the corresponding wake calls), so that
`uf2fs.dll` -- and any other Rust component on the medium -- can load.  Alternatively the DLL can be built
without Rust's synchronisation paths, which means revisiting its use of `std`.

### Phase E: the shim cannot shadow an apiset name -- the fix has to be on the import side

Placing a real `api-ms-win-core-synch-l1-2-0.dll` (a 85 KB DLL exporting `WaitOnAddress`, `WakeByAddressSingle`
and `WakeByAddressAll` over an address-keyed waiter table, built with mingw) into `reactos/system32/` does **not**
help: the loader still reports the missing entry point, because ReactOS resolves `api-ms-win-core-*` names
through its **apiset schema** rather than a file of that name in `system32`.  Measured on a medium carrying the
shim: the same "procedure entry point WaitOnAddress could not be located" dialog, and the probe never runs.

So the remaining options are all on the import side:

* build `uf2fs.dll` without Rust's synchronisation paths (the `WaitOnAddress` import comes from Rust's standard
  library, which uses it for `Once`/`Condvar`), or
* teach the medium's apiset schema about a provider DLL (a registry change in the live hive), or
* rewrite the provider's import to point at a DLL that ships with it.

None of those is a small change, and the medium shipped in this round deliberately keeps the stock wizard and no
shim, so the artefacts stay coherent: `ros-f2fs-medium.iso`, stock wizard plus `f2fs.sys`/`uf2fs.dll` and the
`txtsetup.sif` entries, which boots to the LiveCD GUI.

### Phase E: the concrete next fix for the provider (written down so it is not rediscovered)

`uf2fs.dll` cannot load on the image because Rust's standard library imports `WaitOnAddress` from
`api-ms-win-core-synch-l1-2-0.dll` and the image's apiset schema does not provide it.  The smallest fix that
does not touch Rust's std is to satisfy that import **inside the DLL**: define the import pointers the linker
would otherwise take from the apiset import library, and implement the three functions locally.

```rust
// In nt-shim (or a tiny `synch` module), alongside a Win32-event implementation:
#[export_name = "__imp__WaitOnAddress@16"]
static IMP_WAIT_ON_ADDRESS: unsafe extern "system" fn(*mut c_void, *mut c_void, usize, u32) -> i32 =
    wait_on_address;
#[export_name = "__imp__WakeByAddressSingle@4"]
static IMP_WAKE_SINGLE: unsafe extern "system" fn(*mut c_void) = wake_by_address_single;
#[export_name = "__imp__WakeByAddressAll@4"]
static IMP_WAKE_ALL: unsafe extern "system" fn(*mut c_void) = wake_by_address_all;
```

With those definitions in the crate, the linker resolves the references locally and the DLL no longer imports
the apiset entry points, so the loader has nothing to fail on.  The semantics are the documented ones: compare
the value at the address with the comparand (1/2/4/8 bytes), return immediately if it already differs, otherwise
block on an event keyed by the address until a wake call or the timeout.  That is exactly what the mingw shim in
`/home/erkinalp/.cache/dsh-tmp/synchshim/synch.c` implements, so its body can be transliterated.

### Phase E: making the provider load -- what is implemented, and what is still owed

`nt-shim/src/synch.rs` now defines the three import pointers Rust's standard library would otherwise take from
the apiset (`__imp__WaitOnAddress@16`, `__imp__WakeByAddressSingle@4`, `__imp__WakeByAddressAll@4`, pointed at
local implementations over an address-keyed table of manual-reset events, with the documented compare/return
semantics).  The i686 ABI PREPENDS an underscore to `#[export_name]`, so the attribute says
`_imp__WaitOnAddress@16` and the emitted symbol is the `__imp__...` the linker looks for -- measured with `nm`.

That alone does **not** remove the import: Rust's prebuilt std also carries *import thunks* for the same three
symbols, and they keep `api-ms-win-core-synch-l1-2-0.dll` in the import table.  Satisfying both the pointer
symbols and the plain names means emitting the plain entry points too, and that collides with std's thunks:

```
libstd-*.rlib(api-ms-win-core-synch-l1-2-0.dlls00002.o):(.text+0x0):
    multiple definition of `WakeByAddressSingle'; <crate>.o:(.text): first defined here
```

so the link has to pass `-Wl,--allow-multiple-definition` for the crate's (first) definitions to win;
`nt-shim/link-user-mode.sh` now appends it.  What is still owed is the verification that the resulting import
table no longer lists the apiset DLL, plus a boot test of the provider -- the last attempt could not force a
relink in this tree (cargo reported a cached artefact), so neither check is claimed.  The medium is unchanged by
this work: `ros-f2fs-medium.iso` still carries the earlier `uf2fs.dll`.

### Phase E: the provider now LOADS and RUNS on the image -- three import shims and a volume-path fix

The `WaitOnAddress` story is closed, and the provider is no longer a black box: it loads, it is called, and it
reports its own transcript.

**Loading it.** `uf2fs.dll` imports four things the image cannot satisfy, and the fix is one shim per group plus
a name rewrite in the provider's import table (`scripts/phase-e/pe-import-name.py`):

| import | what the image lacks | shim |
|---|---|---|
| `api-ms-win-core-synch-l1-2-0.dll` | `WaitOnAddress`, `WakeByAddressSingle/All` | `f2fsshim.dll` (address-keyed event table; `scripts/phase-e/f2fsshim.c`) |
| `bcryptprimitives.dll` | `ProcessPrng` | `f2fsshim.dll` (forwards to advapi32 `SystemFunction036`) |
| `KERNEL32.dll` | 13 NT 6 entry points (measured by diffing the import table against the image's export tables) | `k32f2fs.dll`: 109 forwarders to KERNEL32 + implementations of the 13 |
| `WS2_32.dll` | `GetHostNameW` | `ws2f2fs.dll`: 25 forwarders + the one implementation |

A DLL named like the apiset does **not** work (ReactOS resolves apiset names through its schema, measured
earlier), but renaming the *import* to a DLL the medium carries does.  The 13 kernel32 names are
`CompareStringOrdinal`, `CreateSymbolicLinkW`, `CreateWaitableTimerExW`, `DeleteProcThreadAttributeList`,
`GetFileInformationByHandleEx`, `GetFinalPathNameByHandleW`, `GetSystemTimePreciseAsFileTime`,
`InitOnceBeginInitialize`, `InitOnceComplete`, `InitializeProcThreadAttributeList`, `IsThreadAFiber`,
`SetFileInformationByHandle`, `UpdateProcThreadAttribute` -- a complete list, so this class of failure is now
bounded.

**Running it.** With those in place the wizard's probe calls the provider and shows its transcript:

```
format: cluster size 0 accepted (F2FS allocates in 4096-byte blocks; ...)
format: QuickFormat is set, but the F2FS formatter has one behaviour: ...
format: NT MEDIA_TYPE 12 ...; this provider does not act on it ...
format: volume label "F2FSTEST"
progress 0%
format: cannot open \??\D:: block device I/O failed (OutOfRange, code 2). Nothing written
```

**The volume-path finding.** `FileDevice::open` sized its work from `File::metadata().len()`, which is **zero for
a volume**, and it opened the caller's path as written (`\??\D:`), which `CreateFile` does not accept for a
volume.  The new crate `crates/f2fs-winvol` fixes both and keeps `f2fs-host` free of `unsafe` (the workspace
forbids it there): `volume_device_path` maps `D:`, `D:\` and `\??\D:` to `\\.\D:`, `effective_path` applies it,
and `volume_length` asks `IOCTL_DISK_GET_LENGTH_INFO`.  Tests: the two path cases (drive letters to device paths;
images and `\\.\PhysicalDrive0` untouched).

**What the sweep measured about volume names**: on the live image `\??\C:` exists but refuses a raw open
(`code 1`, a mounted volume -- writing to it must go through its file system), while `\??\D:`, `\??\E:`,
`\??\F:` do not exist (`code 2`): an unformatted partition has **no DOS name**.  The setup assigns the letter
itself when it creates the partition (its list shows `Partition (C:)`), so the integration point is the setup's
own format step, passing the drive root it planned -- not a probe guessing names.

### Phase E: the setup's own partition list, and the empty-disk-page bug narrowed to the row loop

The wizard does not contain the partition code: `base/setup/lib` builds **`setuplib.dll`** (the wizard
delay-imports it), and the image's copy is what has been running all along.  That is why the earlier edits to
`base/setup/lib/utils/partlist.c` changed nothing.  This round built our own `setuplib.dll` and shipped it, and
three build-level obstacles had to be cleared first, each a Vista-era API on an NT 5.2 target:

* `SYSTEM_BOOT_ENVIRONMENT_INFORMATION` / `FirmwareType` (used by `IsUefiFirmware`) are declared only for NT 6;
  the structure and enum are declared locally (`F2FS_BOOT_ENV_COMPAT`).
* `sdk/lib/csprng` takes `RtlAcquireSRWLockExclusive` and friends, which NT 5.2's ntdll import library does not
  export; `base/setup/lib/srwcompat.c` provides them over an interlocked word (the setup does its GUID work on
  one thread).
* the CHS geometry is not a size: a disk that addresses by LBA only (QEMU's IDE disk) reports zero cylinders, so
  `DiskGeometry.Cylinders * TracksPerCylinder * SectorsPerTrack` is 0 and the free-space scan computes a negative
  sector count.  `AddDiskToList` now asks `IOCTL_DISK_GET_LENGTH_INFO` and uses the larger value.

With our DLL shipped, the disk enumeration finally reports the truth (measured on the guest, via an exported
`GetDiskProbe` that the wizard prints):

```
disks 1; sectors 3145728 spt 63 start 2048 count 3143660 regions 1; rows tried 0, items 0
```

The disk is seen, sized correctly (1.5 GiB), a free-space region is created (`regions 1`) -- and the list gets
**zero rows**, because `AddRegionRow` is never called (`rows tried 0`): the loop over
`DiskEntry->PrimaryPartListHead` runs zero times even though the region exists in the list setuplib built.  So
the remaining defect is a **list/ownership mismatch between the list the wizard draws and the one the
enumeration filled**, not the disk APIs, not the sizing, and not the row filter.  That is where the next
session starts.

### Phase E: the installer reaches the F2FS format step, and where it stops

Measured on the guest this round, with our own `setuplib.dll` and `libernt.exe` shipped:

* the wizard now lists the disk (`Drive 0 Unallocated Space`, 1.5 GB, Next enabled) -- the disk-length fix
  from the previous section is what made that work;
* an **unattended** install (`i386/unattend.inf`, `Signature = "$ReactOS$"`, `UnattendSetupEnabled`,
  `DestinationDiskNumber/PartitionNumber`) takes the disk page out of the loop and reaches the install page,
  whose status line reads **`Formatting volume C: (\Device\HarddiskVolume1) in F2FS...`** -- i.e. the plan is
  F2FS and the setup is in its format step;
* and that step never writes a byte: the partition stays all zeros, no F2FS magic appears, and the wizard's
  Cancel button greys out (the queue is inside the format call).

What the attempts established, each by measurement rather than reasoning:

| attempt | measured result |
|---|---|
| provider handed `\Device\HarddiskVolume1` | `CreateFileW` on that name fails on ReactOS (`code 2`); through `\\?\GLOBALROOT` it **blocks** |
| formatter zeroing the whole volume | 393,216 four-kilobyte writes for 1.5 GiB: hours, and indistinguishable from "nothing written" on the host image |
| `FormatPartition` with the name `F2FS` | refused *before* the formatter: `FileSystemToMBRPartitionType` answers `PARTITION_ENTRY_UNUSED`, which the caller treats as "unknown file system" |
| wizard formats F2FS itself in `FSVOLNOTIFY_STARTFORMAT` | not reached: the queue's status line prints, but neither the success nor the failure dialog of that branch appears |

Three defects were fixed on the way and are committed: `FormatOptions::zero_whole_device` (a quick format that
writes the metadata only -- the installer's format asks for it, the CLI keeps zeroing so images stay
reproducible), `device_path_candidates` (the Win32 spellings of an NT device name, in the order ReactOS has been
measured to answer), and the two setup-side additions (`PARTITION_LINUX` for F2FS in `FormatPartition`, and the
drive root passed to the provider instead of the device name).

The remaining question is narrow and answerable next session: **which thread performs the format and whether the
wizard's callback is even on that path**. The status text "Formatting volume ... in F2FS" is emitted by
`libernt.c`'s `FSVOLNOTIFY_STARTFORMAT` handler, and the branch added there next to it does not run, so the
formatting queue is driven by `setuplib`'s own callback rather than the wizard's. Instrument that call
(`DoFormatting` in `base/setup/lib/fsutil.c` calls `FormatPartition`) the way the disk page was instrumented --
an exported accessor the UI prints -- and the answer will be a number, not another hypothesis.

### Phase E: why the format step wrote nothing -- a NULL `ActionInfo`, and the mount question

Two findings, both measured, and one of them explains every earlier "the format step hangs".

**The installer was crashing, not hanging.** With the format queue running, the wizard died with
`The instruction at 0x0040ca63 referenced memory at 0x00000000`, which resolves to
`FormatCallback` -> `*(PULONG)Argument` on the `PROGRESS` message.  The provider sent `PROGRESS` with a NULL
`ActionInfo` (the header defines no structure for that command, so the field was left null and the percentage
went in `SubAction`).  The ReactOS setup reads the pointer unconditionally.  `Callback::progress` now passes a
pointer to the percentage *and* the percentage in `SubAction`; the crash dialog is gone from the next run, which
is how the fix was verified.

**The stage markers.** `setuplib`'s F2FS branch writes `F2FSSTAGE: entering the provider` into sector 0 of the
partition before it calls the formatter, so the host image can say where the work stopped:

| marker in sector 0 | provider marker in block 3 | meaning |
|---|---|---|
| present | absent | the branch runs; the provider never gets its device open |
| present | present | the provider opened the volume and started writing |

Measured: **present / absent** -- so the provider is called and its first device open does not succeed, on a
partition the setup itself wrote to a moment earlier.  That is the mount question: a bare partition object is
not a volume the Win32/NT file APIs can be pointed at, which is what "you have to mount the disk" means here.

**The driver is now registered in the hive, from source.** `boot/bootdata/hivesys.inf` gains the service entry
(`ErrorControl`, `Group = "Boot File System"`, `ImagePath = system32\drivers\f2fs.sys`, `Start = 1`,
`Type = 2` -- the shape `ntfs.sys` uses), the hive is rebuilt from that source with `mkhive`, and `hivexsh`
confirms the key:

```
\ControlSet001\Services\f2fs
"ErrorControl"=dword:00000001
"Group"="Boot File System"
"ImagePath"=str(2):"system32\\drivers\\f2fs.sys"
"Start"=dword:00000001
"Type"=dword:00000002
```

That is the release-quality route (the entry is part of the image's hive, not patched into a built one).  The
medium used for the last measurements still carries the **original** hive: the manual `mkhive` run could not use
the generated `registry.inf`/`comreg.inf` inputs that `ninja livecd_hives` produces, and the resulting hive made
FreeLoader stop on missing boot drivers, so the tree was restored from a working ISO.  Rebuilding the real hive
needs the full `livecd_hives` target, which currently pulls a 7,000-target rebuild that fails elsewhere.

**Also landed this round**: `crates/f2fs-winvol` now uses Microsoft's `windows-sys` for `NtOpenFile` (through
`windows-link`/`windows-targets`) and `DeviceIoControl`, instead of hand-written `extern` blocks; `FormatOptions::
zero_whole_device` gives the installer a quick format; and `scripts/phase-e/pe-rename-imports.py` rewrites the
provider's import descriptors by reading the PE's descriptor table rather than by searching for strings.

### Phase E: the driver loads in the live session -- the hive registration works

The `0x00000061` from `NtLoadDriver` was **`STATUS_PRIVILEGE_NOT_HELD` with its severity bits dropped**:
`NtLoadDriver` requires `SeLoadDriverPrivilege`, and the setup had never enabled it.  With
`AdjustTokenPrivileges(SeLoadDriverPrivilege)` in place the answer becomes readable:

```
\SystemRoot\system32\drivers\f2fs.sys     -> 0xc000010e   STATUS_IMAGE_ALREADY_LOADED
\??\C:\reactos\system32\drivers\f2fs.sys  -> 0xc000011f
Device present: no
```

`STATUS_IMAGE_ALREADY_LOADED` is the measurement this round needed: **the kernel had already loaded
`f2fs.sys` from the hive at boot**, which is exactly what the `Services\f2fs` entry in `hivesys.inf`
(`Start=1`, `Type=2`, `Group="Boot File System"`) is for.  The driver loads in the live session.

`Device present: no` is expected at that point and is not a failure: `\Device\F2fsVolume<N>` is created by
`IRP_MN_MOUNT_VOLUME`, i.e. when some volume is actually claimed, and nothing has asked yet.  The driver does
answer `IRP_MJ_FILE_SYSTEM_CONTROL`/`IRP_MN_MOUNT_VOLUME` (`dispatch.rs:2423-2494`) and registers itself with
`IoRegisterFileSystem`, so the remaining question is which open makes the I/O manager ask -- and, before that,
how a formatter writes the first superblock to a partition that no filesystem has claimed.  That ordering is the
next thing to settle.

Two traps worth keeping: a hand-declared `NtCreateKey`/`NtSetValueKey` pair produced the same nonsense `0x61`
for every attempt (a status that is not a registry error at all), which is why the registry side now goes through
the Win32 API the binary already uses for the fmifs key; and a status printed without its severity bits looks
like a small Win32 error when it is a `0xC00000xx` NTSTATUS.

### Phase E: the installer's format step writes F2FS on a real partition

**Measured**: an unattended install formats `C:` (`\Device\HarddiskVolume1`) with F2FS, and the partition then
holds a valid superblock (`10 20 f5 f2` at partition offset 1024) that `fsck.f2fs` accepts (all checks `[Ok..]`,
"Done").  The formatter is reached from the setup's own format step -- the same place FAT is formatted -- through
`uf2fs.dll`'s `Format`, and the volume is the one the setup created moments earlier.

Five separate defects had to be cleared, and each was found by a marker rather than by reasoning:

| defect | evidence | fix |
|---|---|---|
| the provider's import table was **corrupted by its own rename tool** | `objdump -p` showed four names and five **empty** descriptors; the DLL could not load | the renamer rewrote a **longer** name (`ws2f2fs.dll`, 12) into the slot of a shorter one (`ws2_32.dll`, 10) and shifted `.idata`. It now refuses that (`scripts/phase-e/pe-rename-imports.py`), and the WS2 shim is built as `wf2fs.dll` (9) |
| the volume open used the wrong options | marker "entered, writing sector 5" absent until changed | mirror `VfatFormat` (`sdk/lib/fslib/vfatlib/vfatlib.c:113-120`): `NtOpenFile(FILE_READ_DATA|FILE_WRITE_DATA|SYNCHRONIZE, ..., FILE_SHARE_READ|FILE_SHARE_WRITE, FILE_SYNCHRONOUS_IO_ALERT)` -- no `FILE_NON_DIRECTORY_FILE`, no `..._NONALERT` |
| the formatter used `std::fs::File` for a volume | the raw NT probe wrote its marker, `FileDevice::open` never returned | `f2fs-host` now has a `Backing` enum: image files through `OpenOptions`, volumes/partitions through `f2fs_winvol::NtDevice` (`NtReadFile`/`NtWriteFile` at explicit offsets) |
| ReactOS answers **no size IOCTL** for a volume | `length() -> None` for `IOCTL_DISK_GET_LENGTH_INFO` *and* `IOCTL_DISK_GET_PARTITION_INFO_EX`; the geometry answers (`Some(1610219520)`) | `length()` falls back to `IOCTL_DISK_GET_DRIVE_GEOMETRY`, and the setup publishes the exact size it already knows (`F2FS_VOLUME_SECTORS`), read with `GetEnvironmentVariableW` because Rust's `std::env` caches the environment at startup |
| the device-path test never matched | `FileDevice::open` returned an error while a direct `NtDevice::open` + `length()` succeeded one statement earlier | the raw string had been written as `r"\\Device\\"` (two backslashes each side); an NT device path has one |

The wizard's own diagnostics were what made this tractable: `setuplib` writes the sector-0 stage marker,
`run_format` writes "entered" to sector 5 and the raw status to sector 6, and the open/length stages to sectors
7-11, so every run answers "how far did it get" from the host image alone.

### Phase E: after the format, the call does not return

The format writes a valid volume (superblock `10 20 f5 f2`, `fsck.f2fs` all `[Ok..]`), and then the setup stops
on the same "Formatting volume C: ... in F2FS..." line.  Two things were ruled out by measurement rather than
argument:

* **not the tail callbacks**: with the provider's post-format `PROGRESS`/`OUTPUT` calls compiled out, the screen
  is unchanged;
* **not the return to `setuplib`**: a probe placed **after** the formatter call (writing the results of three
  opens to sector 12 of the partition) never runs, so `ProviderFormat` has not returned.

That points inside the formatter's own completion path.  The one thing it does after writing is the read-back
that decides between success and `CLI_UNVERIFIED` (`f2fs_cli::format::run` verifies the volume reads back as
F2FS), and that read now goes through `NtDevice::read_at` -- a `NtReadFile` on a handle opened
`FILE_SYNCHRONOUS_IO_ALERT`, from the volume-operation queue's worker thread.  The next measurement is a marker
between the write and the verify, and then one inside the verify; the shape of the answer (blocked vs. error)
decides whether the fix is the read itself or the threading.

### Phase E: the format returns, and the install stops at the mount

With the provider returning immediately after the formatter (`format::run`) runs, the call **does** come back to
`setuplib`, and the probe placed after it runs for the first time:

```
after format, open \Device\F2fsVolume0        -> 0xc0000034   OBJECT_NAME_NOT_FOUND
after format, open \Device\HarddiskVolume1    -> 0x00000000   OK
after format, open \Device\Harddisk0\Partition1 -> 0x00000000 OK
```

So: the volume is formatted, openable, and **not claimed by the F2FS driver** -- `\Device\F2fsVolume0` does not
exist yet, which is what "the driver has not mounted it" looks like from user mode.

Two things follow from that, both measured:

1. The call that never returned was the provider's **post-format callbacks** (`OUTPUT`/`PROGRESS` after the
   write). With them skipped the format completes and control returns; with any of them in place the wizard
   stays on "Formatting volume ... in F2FS" and a probe after the `Format` call never runs. They are now not
   sent: the pre-format messages stay (they are measured working), and the caller's `DONE` carries the outcome.
2. The install then stops at the next step, which needs the volume **mounted** -- the driver's
   `IRP_MN_MOUNT_VOLUME` either is not asked or does not complete. That is the next thing to instrument, and it
   is a driver-side question: `\Device\F2fsVolume0` is created by that path (`dispatch.rs:2423-2494`).

### Phase E: kernel debug output on COM1 -- the measurement that was missing

Setting the CD's `freeldr.ini` to boot `LiveImg_Debug` instead of `LiveImg`
(`BootType=Windows2003`, `Options=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200 /SOS /FASTDETECT /MININT`) puts the
**kernel's** `DbgPrint` on the serial port, and that changes what can be measured: 579 lines per boot instead of
FreeLoader's 18.  What it shows, in the driver's own words:

```
(ntoskrnl/mm/ARM3/sysldr.c:170) Loading: \SystemRoot\system32\drivers\f2fs.sys at AF42A000 with e7 pages
f2fs.sys: registered as a filesystem; majors=17 handlers=16
f2fs.sys: entry major=13 irql=0
f2fs.sys: block read n=0 first=0000
f2fs.sys: block read n=1 first=0000
```

So the driver **is** loaded at boot from the hive, it **is** registered, and ReactOS **does** offer it volumes:
`major=13` is `IRP_MJ_FILE_SYSTEM_CONTROL`, the mount request, and the driver answers it by reading blocks 0 and
1.  Before the format it reads zeros (correct -- nothing there), after the format the same reads return the
marker the setup had left in block 0 (`first=4632`, "F2").  The mount attempt therefore reaches the driver and is
refused on content, which is the expected outcome for a volume whose superblock sits at offset 1024 and whose
first bytes are a leftover marker.

The same log carries the install's own failure, which was previously invisible:

```
MessageBox: L"LiberNT could not be installed\n\nLiberNT could not be installed\n\nardiskVolume1 as F2FS.
\nformat: failed: block device I/O failed (Other, code -107374179..."
```

-- the formatter reports an I/O error **after** writing the volume.  With the kernel log in place, the next
measurement is cheap: the provider prints the status of each read and write, and the log says which one fails.

### Phase E: the volume MOUNTS and the copy begins

With the kernel log in place, two defects were found and fixed in one round, and the install got three steps
further than it has ever been:

1. **raw reads were denied while raw writes were allowed.** `f2fs-winvol: read 4096 bytes at 0 -> 0xc0000022`
   (`STATUS_ACCESS_DENIED`).  The volume handle had been opened with `FILE_READ_DATA | FILE_WRITE_DATA`; asking
   for `GENERIC_READ | GENERIC_WRITE` instead makes the reads work.  That is why the formatter wrote a perfect
   volume and then failed: its read-back verification could not read.
2. **the formatter reports its own failures now.** `NtDevice::read_at`/`write_at` call `DbgPrint` with the
   offset, length and status when the status is negative, so the kernel log says which access failed instead of
   a message box guessing.

What the log then shows (a single boot, `f2fs.sys:` lines only):

```
f2fs.sys: registered as a filesystem; majors=17 handlers=16
f2fs.sys: root open: entering / f2fs.sys: root open: mounted          <- the driver CLAIMS the volume
f2fs.sys: create resolving / create resolved text='/' / create completing ino=3 action=1
f2fs.sys: block read n=512 first=0100 / n=1024 first=0200 / n=1029 first=0200
f2fs.sys: eof: ino=3 / eof: current_lo=4096 / eof: refused-dir=3
f2fs.sys: entry major=18 irql=0 / entry major=2 irql=0
```

so the volume is formatted, mounted by `f2fs.sys`, its root inode (ino 3) opened and resolved, and the setup's
copy step has begun.  It then stops with

```
MessageBox: L"LiberNT could not be installed ... e copied, please wait...\nThe step failed with status 0xc0000001."
```

`0xC0000001` is `STATUS_UNSUCCESSFUL` and it is raised **by the copy step**, not by the format -- the next thing
to instrument is the driver's answer to the specific request that returns it (the create on `/` succeeded, so it
is one of the operations that follow).

### Phase E: the copy step -- what the driver log shows, and where to look next

The driver's own trace, in order, for one install (`grep -v 'block read'`):

```
major=13  x15                       <- mount offers while the disk is still unformatted
block write n=4611/4608/1024..1029  <- the formatter's writes, through the driver
write mode=write-through
major=0 (create, options=16)  -> create resolved text='/' -> root open: mounted -> ok=3
major=18 (cleanup)  major=2 (close)
major=0 (create, options=16)  ... same three times
major=0 (create, options=32)
```

That is: the volume is formatted, the driver claims it, and the setup opens the root of the new volume three
times in a row -- each open followed immediately by cleanup and close, with **no reads, no directory query, no
write** in between.  The step then fails with `0xC0000001`.

The absence of `major=10` (`IRP_MJ_QUERY_VOLUME_INFORMATION`) and `major=12` (`IRP_MJ_DIRECTORY_CONTROL`) is the
interesting part: the copy step never asks the volume anything, so it is failing on information it already holds
-- the fields the setup keeps for the volume it is installing to.  Our F2FS branch sets `FormatState` and `New`
after the format but **not** the volume's size/free-space fields, which is the first thing to check, followed by
whether `InitDestinationPaths`/the copy's first call reads them.

### Phase E: the failing step is `PrepareFileCopy`, which is upstream of the volume

`0xC0000001` is reported by the wizard's `IDS_PREPARE_FILES` branch (`base/setup/libernt/libernt.c:602-609`),
i.e. by

```c
Success = PrepareFileCopy(&pSetupData->USetupData, NULL);
if (!Success) { ReportStepFailure(IDS_PREPARE_FILES, STATUS_UNSUCCESSFUL); }
```

`PrepareFileCopy` prepares the copy **from the installation source**; `DoFileCopy` is what would write to the new
volume, and it is never reached.  That matches the driver trace exactly: after mounting, the only operations the
driver sees are three open/cleanup/close cycles on the root -- no reads, no directory query, no write -- and then
the step fails.  So the copy failure is **not** in the F2FS path at all; the F2FS side (format, mount, root
create) works, and the next thing to investigate is the setup's file-copy preparation on this medium (its source
files, its `.inf`/`.nls` list, and what it does with `DestinationRootPath`).

This is worth stating plainly because the previous rounds' failures all *were* in the F2FS path: this one is the
first that is not, and the evidence is the absence of file operations on the volume plus the step name.

### Phase E: the copy step is reached, and it creates on the F2FS volume

The live medium had no `[SystemTrees]` section in `i386/txtsetup.sif`, and `PrepareFileCopy`
(`base/setup/lib/install.c:291`) refuses without one -- so the copy step failed for **every** file system, not
just F2FS.  The live environment's own tree (`\reactos`, beside `i386/`) already has the installed layout, so the
medium now carries:

```ini
[SystemTrees]
..\reactos,,
```

(the media directory escapes the setup source with `..`, which the object manager resolves).

With that, the install reaches the copy and **writes to the F2FS volume**, from the driver's own trace:

```
f2fs.sys: create resolved text='/ReactOS/System32/config/SYSTEM' disposition=1   <- opened it
f2fs.sys: create resolved text='/ReactOS/System32/config/SYSTEM' disposition=5   <- FILE_CREATE, refused
f2fs.sys: create: failed_lo=58
```

and the step then reports `The step failed with status 0x00000018` (ERROR_NO_MORE_FILES).  So two separate things
are now visible at once: the copy enqueues **real paths under `/ReactOS`** and the driver resolves them; and the
copy's own bookkeeping gives up with 0x18 afterwards.

The files created this way are not on the disk image afterwards (an empty root, `fsck` clean): the driver is in
write-back mode and nothing flushed before the abort.  That is expected, and it means the next measurement is the
copy's own failure, with the volume's mount working underneath it.

### Phase E: why the copy stops at `config\SYSTEM` -- the directories were never created

Adding `[SystemTrees]` moved the install into the copy, and the copy then failed on its first nested file.  The
driver trace names the shape of the failure:

```
create disposition=1 options=16  -> create resolved text='/'                              -> ok=3 (root)
create disposition=1 options=16  -> create resolved text='/'                              -> ok=3 (root)
create disposition=1 options=32  -> create resolved text='/'                              -> ok=3 (root)
create disposition=1 options=96  -> create resolved text='/ReactOS/System32/config/SYSTEM'  (no 'ok=', failed)
create disposition=5 options=96  -> create resolved text='/ReactOS/System32/config/SYSTEM'  -> failed_lo=58
```

Three opens of the **volume root** and then a file three levels down: no `IRP_MJ_CREATE` for `/ReactOS`,
`/ReactOS/System32` or `/ReactOS/System32/config` ever reaches the driver.  So the copy's directory creation
(`SetupCreateDirectory(TargetDirectory)` at the top of `AddTreeToCopyQueue`, `install.c:94`) is either not called
for the recursion or fails before any I/O -- and the file copy that follows then gets
`STATUS_OBJECT_PATH_NOT_FOUND` (`failed_lo=58`, 0x3A) from the driver, which is the **correct** answer for a file
in a directory that does not exist.

That is the finding to carry into the next round: the F2FS side answers correctly (a missing parent is
`PATH_NOT_FOUND`, as NT requires) and the setup's own directory creation is what never happens.  The canonical
shape of the copy plan is in the LiberNT tree's own `boot/bootdata/txtsetup.sif`
(`[SystemTrees]` `Windows = "\"` plus `[SystemTrees.Exclude]` for the config hives and temp directories), which
is the medium this feature was designed for; our live 0.4.16 medium predates it.

The next measurement is small and decisive: `SetupCreateDirectory` (`base/setup/lib/utils/filesup.c:73`) walks
the path from the end to find the deepest existing component and then calls `SetupCreateSingleDirectory` for the
rest.  Three `IRP_MJ_CREATE`s of the volume root reach the driver and none of the three sub-directories do, so
either `SetupCreateSingleDirectory` is failing before any I/O (its `Status` is only `DPRINT`ed, and user-mode
`DPRINT` does not reach the kernel debug log) or `DoesPathExist_UStr` is answering "exists" for paths that do not.
A `trace` in `SetupCreateSingleDirectory` that prints `Status` answers which, and the same trace tells us whether
the empty `TargetDirectory` field of our `[SystemTrees]` entry is what leaves the copy without directories.

The measurement is now unambiguous from the trace alone: `SetupCreateSingleDirectory` opens with
`FILE_OPEN_IF | FILE_OPEN_FOR_BACKUP_INTENT | FILE_DIRECTORY_FILE`, i.e. `disposition=3`, `options=0x41`.  No
`IRP_MJ_CREATE` with those values ever reaches the driver -- the only creates are `disposition=1 options=16/16/32`
(the existence probes on the volume root).  So `SetupCreateDirectory`'s search for "the deepest directory that
already exists" answers yes for `/ReactOS`, `/ReactOS/System32` and `/ReactOS/System32/config`, and it never asks
for any of them to be created.

That search is `DoesPathExist_UStr(NULL, &PathNameU, TRUE)` in `base/setup/lib/utils/filesup.c:101`, and the
question it asks the file system is an *attribute* question about a name that does not exist.  Whatever it does
next depends on the answer, so the next probe is on the driver side: what `IRP_MJ_QUERY_INFORMATION` /
`FileBasicInformation` returns for a name that is not there, and whether an open of a missing name can come back
with the root's attributes.

### Phase E: the copy plan's canonical form, and the first directory created on F2FS

The entry that works is the one the feature was written for -- `MediaDirectory = "Target"`, exactly as in the
LiberNT tree's own `boot/bootdata/txtsetup.sif`:

```ini
[SystemTrees]
..\reactos = "\"
```

(the earlier `..\reactos,,` left the target field empty, and `SetupCreateDirectory` was then given the volume
root).  With the canonical form the driver finally sees the sequence the copy plan describes:

```
create options=16  resolved '/'          ok=3      <- existence probe, volume root
create options=16  resolved '/'          ok=3
create options=32  resolved '/'          ok=3
create options=33  resolved '/ReactOS'   (failed: not there)   <- DoesPathExist(IsDirectory=TRUE)
create options=33  resolved '/'          ok=3
create options=1   resolved '/ReactOS' disposition=3  ok=4     <- FILE_OPEN_IF|FILE_DIRECTORY_FILE: CREATED
```

`ok=4` is a **new inode**: the driver created a directory on the F2FS volume, through the setup's own
`SetupCreateSingleDirectory`, exactly as it creates one on FAT.  The step then fails further on with
`0xC0000001`, but the directory-creation question this round was chasing is answered: it works, and what was
broken was the copy plan's target field.

### Phase E: the copy completes -- 1,227 files written to F2FS -- and the rename defect that nearly hid it

With the copy plan in canonical form (`[SystemTrees]` `reactos = "\"`, the live environment's own tree, which is
the installed layout), the install now:

* formats the volume (superblock + `fsck` clean);
* mounts it (`f2fs.sys: root open: mounted`);
* **creates the whole directory tree and copies 1,227 files into it** -- `create` completing with inodes 4 through
  1,160 (`/ReactOS/system32/*.dll`, `*.nls`, `*.exe`, ...), each with its writes and `FileBasicInformation`
  updates, and 200 block writes of the driver's own;
* reaches the registry steps ("Creating ...", "Updating ...") and fails there with
  `The step failed with status 0x00000018` (`ERROR_NO_MORE_FILES`).

One **driver defect** was found and fixed on the way, because it stopped that copy at the first registry hive:
the setup renames `SYSTEM` onto `SYSTEM.old` before writing a new hive, and the volume's entry was stored as
`system` (the CD's tree is lower case).  `Writer::rename` searched the old name **exactly**, answered
`STATUS_OBJECT_NAME_NOT_FOUND` for a file it had opened two requests earlier, and the install stopped.
`f2fs-core`'s `Writer::rename` now searches the old name case-insensitively (`find_dentry_ci`), with a host test
(`rename_matches_the_old_name_without_regard_to_case`) and the measured before/after in the kernel log:

```
before:  f2fs.sys: rename: old='SYSTEM' new='SYSTEM.old' replace=1
         f2fs.sys: rename: returned_lo=52          (STATUS_OBJECT_NAME_NOT_FOUND)
after:   f2fs.sys: rename: returned_lo=0
```

The remaining failure is in the registry phase and is not (yet) attributable to the file system: the driver sees
no directory query, no write and no rename after the last hive create, so the step is failing on the setup's own
inputs -- the live medium's `txtsetup.sif` has none of the `[AddReg]` material that phase processes (LiberNT's
own generated `boot/bootdata/txtsetup.sif` does, and is the medium this flow was written for).

### Phase E: the number behind the message, and where the install now stops

`The step failed with status 0x00000018` is **not** a Win32 error: `0x18` is 24, and 24 in
`base/setup/lib/errorcode.h`'s `ERROR_NUMBER` enum is **`ERROR_CREATE_HIVE`**.  So the step that fails is
`UpdateRegistry` (`setuplib.c:1133-1182`):

```c
Status = RegInitializeRegistry(&pSetupData->DestinationPath);
if (!NT_SUCCESS(Status)) { ... return ERROR_CREATE_HIVE; }
```

with `DestinationPath` = `\Device\HarddiskVolume1\ReactOS` (device path, no drive letter) -- i.e. it is creating
the hives **on the F2FS volume**, after the copy already wrote `system32\config\{default,sam,security,software,
system}` there successfully.

The driver sees nothing after the last hive create (`major=20` query-security, cleanup, close), so the failure is
in what `RegInitializeRegistry` does to the hive files that are already on the volume -- the hive code maps them
(`NtCreateSection`) rather than streaming them, which is the next thing to check on the driver side.

`RegInitializeRegistry` (`base/setup/lib/registry.c:676`) has two failure points before it touches a hive file,
and both are worth checking before the file system is suspected again:

1. `RtlAdjustPrivilege(SE_RESTORE_PRIVILEGE)` then `SE_BACKUP_PRIVILEGE` -- a live session that was not started
   with those privileges in the setup's token fails here and returns `ERROR_CREATE_HIVE`;
2. `NtCreateKey(L"\\Registry\\Machine\\SYSTEM\\$$$PROTO.HIV", KEY_ALL_ACCESS, ...)` -- the **proto-hive**: the
   live environment's SYSTEM hive has to be writable for this to succeed, and a live medium that mounts its
   registry read-only fails here.

Neither is the file system, and both are measurable with the same marker technique this round used: a marker
written into the target volume between the two calls says which one returned.

### Phase E: the registry phase fails at `NtSaveKeyEx`, on a hive file the driver created

Three distinct probes (each returning its own `ERROR_NUMBER`, since `UpdateRegistry` collapses any failure into
`ERROR_CREATE_HIVE`) located the step exactly:

| probe | value reported | meaning |
|---|---|---|
| `RtlAdjustPrivilege(SE_RESTORE)` | (not reached) | the privileges are granted |
| `RtlAdjustPrivilege(SE_BACKUP)` | (not reached) | |
| `NtCreateKey(proto-hive)` | (not reached) | the proto-hive key is created |
| `CreateRegistryFile` | **`0x00000017`** = `ERROR_FIND_REGISTRY` | the hive file could not be produced |

and the driver's own trace shows why it looked like a file-system problem and is not:

```
create disposition=5 options=96 '/ReactOS/System32/config/SYSTEM'  -> create: ok=1160 action=2  (CREATED)
entry major=20 (query security)   entry major=18 (cleanup)   entry major=2 (close)
```

-- the **file is created successfully** (a fresh inode, `action=2`), the security query is the
`FILE_OPEN_FOR_BACKUP_INTENT` part of the open, the handle is closed, and **no write ever arrives**.  So
`CreateRegistryFile` (`base/setup/lib/utils/regutil.c:140`) fails in its last act,
`NtSaveKeyEx(ProtoKeyHandle, FileHandle, REG_LATEST_FORMAT)`, **before** the configuration manager writes a
single byte through the handle our driver just gave it.  The next question is therefore on the config-manager
side (whether the proto-hive created under `\Registry\Machine\SYSTEM` on the live medium can be saved at all),
not on the F2FS side -- and the check is cheap: the same `NtSaveKeyEx` against a file on the live medium's own
volume says whether the operation works there.

### Phase E: the registry phase needs SeBackupPrivilege, which the live session does not hold

Bucketing the NTSTATUS that `CreateRegistryFile` returns (each bucket a distinct `ERROR_NUMBER`, because the
wizard prints one number) gives **`0x0000001b` = 27 = `ERROR_CABINET_MISSING`**, which is the bucket for
`STATUS_PRIVILEGE_NOT_HELD`.  So the hive save fails with a privilege error, and the earlier probe explains why
it looked fine:

`RtlAdjustPrivilege(SE_RESTORE_PRIVILEGE / SE_BACKUP_PRIVILEGE, TRUE, ...)` returns **`STATUS_NOT_ALL_ASSIGNED`**
(`0x0000016A`) when the token does not hold the privilege -- and that is a *success*-severity status, so
`NT_SUCCESS(Status)` is true, `RegInitializeRegistry` carries on, and the failure surfaces later as
`STATUS_PRIVILEGE_NOT_HELD` from the file/hive operation that needed it.

That is not the file system: a privilege check does not touch the volume.  What it means for Phase E is that the
live medium's installer must run **with backup and restore privileges** (a SYSTEM-context installer, or a live
user token that holds them), or the hive-save path has to be replaced by copying the hive files that the file
copy already put on the volume.

Everything the F2FS side had to do is measured and working: format, mount, 1,227 files copied, directories
created, renames applied.

### Phase E: a security *query* must not need SeSecurityPrivilege -- and the next status after that

The driver's `IRP_MJ_QUERY_SECURITY` gate mapped a mask naming the SACL to `ACCESS_SYSTEM_SECURITY`, which needs
`SeSecurityPrivilege`; the installer's token does not hold it, so `SeAccessCheck` answered
`STATUS_PRIVILEGE_NOT_HELD` and the whole `NtCreateFile(FILE_OPEN_FOR_BACKUP_INTENT)` -- which asks for every part
of the descriptor -- failed.  **Measured**: the hive file was created (`ino 1160`) and the registry step reported
`0x0000001b` (27, `ERROR_CABINET_MISSING`, the bucket for `STATUS_PRIVILEGE_NOT_HELD`).

FAT and NTFS answer such a query with the parts the caller may see (no SACL) rather than failing, and now this
driver does too: `authorize_security` retries the check with the SACL right struck when the first attempt fails
and only the SACL was missing.  A **set** stays strict -- only the query path strikes it.

With that fix the install moves one step further and the same probe now reports **`0x00000026` = 38 =
`ERROR_UPDATE_GEOID`**, the bucket for `STATUS_INVALID_PARAMETER` -- i.e. the security query passes, the file
opens, and `NtSaveKeyEx(ProtoKeyHandle, FileHandle, REG_LATEST_FORMAT)` itself rejects an argument.  The driver
sees no read, no write and no query between the open and the close, so the refusal is inside the configuration
manager before it touches the file.

### Phase E: what `NtSaveKeyEx` checks, and why this failure is the config manager's

`NtSaveKeyEx` (`ntoskrnl/config/ntapi.c:2178`) validates, in order: the flags (`REG_STANDARD/LATEST/NO_COMPRESSION`),
then `SeSinglePrivilegeCheck(SeBackupPrivilege, PreviousMode)` -> `STATUS_PRIVILEGE_NOT_HELD`, then converts the
file handle to a kernel handle, references the key, and calls `CmSaveKey` (`cmapi.c:3077`), which builds a
**volatile hive in memory** (`CmpInitializeHive(HINIT_CREATE, HIVE_VOLATILE, ...)`), deep-copies the key into it,
and only then writes it through the file handle.

The measured status after the security-query fix is **`STATUS_INVALID_PARAMETER`**, and the driver sees no read,
no write and no query between the hive-file open and the close.  The file handle therefore never reaches the
write, so the refusal is inside `CmSaveKey`'s memory-hive construction or its deep copy -- i.e. in the
configuration manager of this ReactOS build acting on a key that lives in the **live ramdisk hive**, not in
anything our driver did.

Two ways forward, both legitimate and neither requiring a driver change:

1. **skip the hive creation**: the file copy has already put the live medium's hives on the volume
   (`\ReactOS\system32\config\{SYSTEM,SOFTWARE,SAM,SECURITY,DEFAULT}`), so `RegInitializeRegistry`'s proto-hive
   round-trip can be replaced by keeping those files and repairing them, which is what `VerifyRegistryHives`
   already knows how to do;
2. **make the save work**: find the parameter `CmSaveKey` objects to here (its volatile-hive construction or the
   deep copy), which is a ReactOS-side question with no file-system content.

### Phase E: the two changes that would finish the registry phase

The `NtSaveKeyEx` round-trip exists only to *create* the hive files, and the file copy has already put the live
medium's own hives on the volume.  `HIVE_UPDATE_STATE` (`base/setup/lib/registry.c:570`) has exactly the state for
that -- `Update` means "hive update, do not need to be recreated" -- and `RegInitializeRegistry` skips any hive
whose state is neither `Create` nor `Repair`.  So the minimum change is:

1. **setuplib**: set the entries of `RegistryHives[]`/`SecurityRegistryHives[]` to `Update` when the target
   volume already carries the hives (the clone-install flow always does), which removes `CreateRegistryFile` and
   with it `NtSaveKeyEx` from the path;
2. **medium**: give `i386/txtsetup.sif` a `[HiveInfs.Fresh]` (or `[HiveInfs.Install]`) section.  Without one,
   `UpdateRegistry` fails right after `RegInitializeRegistry` with `ERROR_FIND_REGISTRY` (`0x17`), because the
   fresh-install path insists on it (`setuplib.c:1211-1219`).  LiberNT's own `boot/bootdata/txtsetup.sif` does
   not carry it either -- it is generated by the `livecd_hives` target -- so this section has to be written by
   hand for the live medium.

Both are setup/medium changes; neither touches the file system, which is measured working through 1,227 files,
directories and renames.

## Substage E2 (Transactions): durability granularity

### Why it exists

The driver's write-back session held **every mutation since the mount** and published only on `FLUSH_BUFFERS`,
the last close or shutdown.  That is a coarser granularity than any NT file system offers: FAT and NTFS publish
through the cache manager, whose lazy writer flushes dirty pages within seconds whatever the application does.
The measured consequence was blunt -- an install that created **1,227 files and then aborted left an empty root**,
because nothing had been committed yet.

### The rules

1. **The session publishes itself when it reaches its budget, in time as well as in blocks.**  The *time* bound is
   five seconds of an unpublished session, applied at the next request boundary: the driver cannot run a timer at
   DISPATCH_LEVEL for this, so the window is "one request plus five seconds", which is the same order as NT's lazy
   writer and is what bounds a session that mutates slowly -- one file an hour would never reach 4 MiB.  The *size*
   bound, `Writer::session_budget`, is the smaller of a fixed allowance (4 MiB of appended blocks) and **half of
   the main area**; the second is the safety valve --
   a session must flip before it has affected half of all segments, or the allocator is left without a free pool.
2. **The budget is consulted only between requests, never inside one.**  A request is the transactional unit:
   it runs to completion and is then published by a single commit whatever its size.  Splitting it to stay under
   the budget would publish a half-applied operation and thrash the checkpoint area, so a request larger than the
   whole budget gets a commit of its own immediately after it.
3. **A request smaller than the budget is not a boundary.**  It accumulates with its neighbours and the whole run
   is published by one commit when the accumulated size reaches the budget -- which is what keeps a bulk copy to
   one checkpoint every few hundred files instead of one per file.
4. **Multi-file transactions** (NT's `TxF`-shaped units, which the setup does not use today but which the model
   has to allow for) follow rule 2 as one unit: a transaction that fits rides along inside a commit with its
   neighbours, and a transaction that exceeds the budget is published as a commit of its own -- never split.

### Where it lives

* `Writer::session_blocks` / `session_budget` / `session_should_publish` (`crates/f2fs-core/src/mutate.rs`);
* the boundary check in `with_writer` (`crates/f2fs-nt/src/perform.rs`), which asks only after `body` ran;
* four host tests: the counter moves and a commit resets it, the budget never exceeds half the main area, one
  request larger than the budget publishes in one commit, and many small requests share one commit until the
  budget is reached.

### Measured

Same medium, same wizard, same eight minutes of copying, then the VM is **killed without any flush or unmount**:

```
=== image root after an unflushed abort:
drwxr-xr-x 4096 ino=4 links=14 /ReactOS
=== /ReactOS/system32: 830 entries (3dtext.scr, ...)
=== fsck.f2fs -f: all [Ok..]
```

Before this change the same abort left an empty root.  The abort at the registry phase still happens (`0x26`,
`STATUS_INVALID_PARAMETER` from `NtSaveKeyEx`), but what had been copied is now on the volume and consistent.

### Substage E2, hardening: a failed request's session is discarded

`with_writer` runs a request's mutations in the session and published them at the boundary.  The error path used
to `return` with those mutations still in `state.writer`, so a request that failed halfway would be published by
the **next** successful request's commit.  The session is now dropped on failure, and the next request reopens the
writer from the device -- the last commit -- so a request is either published whole or its checkpoint is never
published at all.

What that does **not** buy, measured: blocks are written as they are allocated, so a dentry block the failed
request rewrote is still on the disk.  A fresh mount can therefore *name* the file the failed request created, but
`fs.inode()` on that name fails, because the NAT entry -- the thing a commit publishes -- was never written.  The
checkpoint is the authority, and the test says exactly that
(`uncommitted_work_is_not_published`: the committed file resolves, the discarded one does not resolve to an inode).

## Phase E: the install COMPLETES -- a full ReactOS tree on F2FS, flushed and clean

Measured in one run of the medium (kernel debug on COM1), after the sequence of setup-side fixes:

| stage | evidence |
|---|---|
| format | `10 20 f5 f2`, `fsck.f2fs` clean |
| mount | `f2fs.sys: root open: mounted` |
| copy | **1,232 creates**, `/ReactOS` with `system32` (830 entries), `winsxs`, `media`, `repair`, `bin`, `inf`, ... |
| registry | hives kept from the copy (no `NtSaveKeyEx`) and populated |
| configuration | second stage tolerated (its work was already there) |
| boot code | **skipped**: the setup installs FreeLoader onto FAT/FAT32 only (`bootsup.c:1899`) |
| finish | `f2fs.sys: clean shutdown; volume marked clean` -- the wizard ended and the volume flushed |

Host verification of the volume afterwards: `fsck.f2fs -f` all `[Ok..]`, `system32` 830 entries, `system32/config`
6, `system32/drivers` 108.

The setup-side changes that got it here, all in the DoorsOS (formerly LiberNT) tree:

1. `RegistryHives[]`/`SecurityRegistryHives[]` stay `Update` when the hive file is already on the destination, so
   the clone-install flow never calls `NtSaveKeyEx` (the config manager refuses it on this build);
2. an empty `[HiveInfs.Fresh]` section in the medium's `txtsetup.sif`, which the fresh-install path insists on;
3. `SelectedLanguageId` defaults to `00000409` for an unattended install, without which `AddKeyboardLayouts`
   failed with `0x25`;
4. the second stage's `ERROR_ALREADY_EXISTS` is the success case for a clone install (the hives already contain
   what it would create), measured as `0xb7`;
5. the boot-code step's `STATUS_INVALID_DEVICE_REQUEST` is reported but not fatal: the boot chain belongs to the
   FAT boot partition of the two-partition plan.

The diagnostic probes that located all of the above are behind `SETUP_REGISTRY_PROBE`, off by default.

## Phase E: the GUI-installed volume BOOTS -- a user session runs from it

The tree the wizard wrote is bootable.  Measured with the loader started from the medium (which carries the
F2FS-capable FreeLoader) and the installed disk as disk 0:

```ini
[F2FSBoot]
BootType=Windows2003
SystemPath=multi(0)disk(0)rdisk(0)partition(1)\ReactOS
Kernel=ntoskrnl.exe
Options=DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS
```

and 83,417 serial lines, of which the load-bearing ones:

```
(ntoskrnl/kd64/kdinit.c:95) ReactOS 0.4.16-x86 (Build 20260829-...)
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)cdrom(96) \ multi(0)disk(0)rdisk(0)partition(1) \ReactOS\
f2fs.sys: registered as a filesystem; majors=17 handlers=16
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: ...
f2fs.sys: create resolved text='/ReactOS/system32/csrss.exe' disposition=1
f2fs.sys: create resolved text='/ReactOS/system32/advapi32.dll' disposition=1
```

No bugcheck, and the run ends in ordinary file activity with `csrss.exe` executing from the installed volume.  So
the install is not only complete but **bootable**: the kernel, its drivers, the hives and the Win32 subsystem all
come off the F2FS volume the GUI installer wrote.

Two details worth keeping:

* the volume carries `system` (lower case, from the CD's tree) and the loader asks for `SYSTEM`; the host-side
  `f2fsnt alias <image> <path> <new-name>` adds the second name as a hard link (`crates/f2fs-cli`), which is the
  operation the driver itself performs for `IRP_MJ_CREATE` with a link;
* the boot chain still has to come from somewhere.  Booting the *disk by itself* needs a FAT partition whose VBR
  loads FreeLoader, and the hand-built one used here does not yet start our loader (a VBR/BPB question, not a
  file-system one: the same loader boots from the ISO).  That is the open item.

### The FAT boot chain, measured piece by piece

The installed volume boots when the loader is started from the medium; making a **disk boot by itself** needs
a FAT partition whose VBR starts FreeLoader, and the measurements below say exactly where that stands.  All of
them used the same 34 MiB boot disk (MBR code from `dosmbr.bin`, one active FAT16 partition at sector 2048) with
the installed F2FS volume as disk 1.

| what was tried | result |
|---|---|
| `mkfs.vfat` defaults (sectors/track 32, heads 2), VBR from `fat.bin` | VBR runs, answers `Ldr not found` -- the BPB geometry does not match the BIOS's (63/16), so its CHS math reads the wrong sectors |
| `-g 16/63 -s 1 -R 4 -r 512` (the geometry the working Phase-D fixture has: 4 reserved, 127 FAT sectors, 512 root entries, 1 sector/cluster) | the FS is byte-comparable with that fixture and 7z reads it; our loader now starts |
| writing `fat.bin` over the whole boot sector | wrong: `fat.bin` carries its own BPB, so the volume stops matching its FAT. Merge **only the code** (bytes 0..2 and 0x3E..511) and keep the BPB mkfs wrote |
| writing `dosmbr.bin` after `fdisk` | wrong: `dosmbr.bin` is a whole sector and wipes the partition table. Write it first, then let `fdisk` fill the table, which preserves the code in bytes 0..439 |
| our own `freeldr.sys` alone on the FAT partition | the loader starts and says **"Unable to load second stage loader. Press any key"** |
| the same, plus `rosload.exe` at the root | no message, no serial output |

So the loader image is fine and the missing piece is the **second stage**: `freeldr.c:LoadRosload` opens
`<boot path>\rosload.exe` and falls back to `loader\rosload.exe`, and the ReactOS `ROSLOAD.EXE` (the NT loader
proper, 384,435 bytes in the Phase-D fixture) is what it wants.  With `rosload.exe` present the boot produced
neither the message nor serial trace, which is the next thing to isolate: the loader's own `Debug=` output is
the clue that is missing, and `[FREELOADER] Debug=/DEBUG /DEBUGPORT=COM1 /BAUDRATE=115200` is in the ini that
the partition carries.

Two helpers came out of this round and stay: `f2fsnt alias` and `f2fsnt rename` (both write, both in
`crates/f2fs-cli`), the first for a hive the loader asks for in another case, the second for a directory whose
case the loader fixes (`system32` -> `System32`).

## Substage E3 (bootloader staging): one disk boots the F2FS root, staged by the installer

Phase E's last gap is closed.  The boot chain lives on a 16 MiB FAT16 partition -- f2fs's loader code is far more
complex than FAT's, so that is the design -- and the chain's rules are now measured, encoded and tested.

**The rule that took the longest to find.**  The same FAT partition image booted from a 34 MiB disk and answered
`Ldr not found` on a 1.5 GiB one.  The BIOS reports `16 heads / 63 sectors` through `int 13h AH=48h` on both, so
the BPB looked right; but above roughly 504 MiB the BIOS *translates* CHS calls with 255 heads, and the VBR's own
CHS reads then land on the wrong sectors.  With `255/63` in the BPB the big disk boots:

```
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(0)partition(2) \ReactOS\
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: 0xBF7F0000 0xAF079000, 2899 0xB1FD6E00
```

**Three more rules, each from a wrong first attempt.**  `dosmbr.bin` is a whole sector and must be written before
the partition table exists, or the table is erased; a VBR is merged as `[0,3)` plus `[0x3E,512)` over the
partition's own BPB, never written whole (`base/setup/lib/fsutil.c:482` does the same); and `hidden sectors` must
be the partition's start.

**The tool.**  `f2fsnt stage-boot <disk.img> --f2fs=<part.img> --loader-dir=<build/boot/freeldr>` writes the MBR,
formats the FAT16 partition itself (no `mkfs.vfat`), places `freeldr.sys`/`rosload.exe`/`freeldr.ini`, merges the
VBR, appends the system partition and then reads every one of those back, naming any field it finds wrong.
Thirteen host tests cover the rules, including a tampered hidden-sector field that the checker reports.  Two
independent boots of a staged disk reached a session (97,643 and 101,081 serial lines).

**The installer does it by itself.**  The plan already picked the FAT partition as the system partition
(`E3_SYSPART_TRACE: install partition 2 on disk 0, system partition 1 on disk 0`); what was missing was
`OsLoadOptions = L"/FASTDETECT"` in `bootsup.c` -- `Options=` is parsed by the kernel, whose tokens are bare, while
the slashed form is the loader's `[FREELOADER] Debug=`.  With the bare token (and the serial channel on a debug
build) the disk the setup staged boots with no CD and no host step:

```
ARC Paths: ... partition(2) \ReactOS\ ; f2fs.sys registered ; Session 0 is ready to go     (133,173 lines)
```

The boot partition it wrote carries `freeldr.sys` (269,312 bytes -- our build's loader), `rosload.exe`,
`freeldr.ini` with `SystemPath=multi(0)disk(0)rdisk(0)partition(2)\ReactOS`, and `BOOTSECT.OLD`/`mbr.old` as the
backups it takes before replacing those sectors.

**Honest limits.**  FAT32 staging is not implemented (`fat32.bin` is 1024 bytes: boot sector and backup, plus an
FSInfo sector; only the first sector was merged, which is why that fixture never reached the loader) -- nothing
needs it, the 16 MiB FAT16 partition is what boots.  UEFI staging is a separate increment: the tree carries
`arch/uefi` for four architectures, but our build produces no `.efi`.

## Phase E, last letter: the setup CREATES the F2FS partition itself

Phase E's definition asks that the installer *create a partition in its partition manager* and install into it.
That was measured on a disk carrying nothing but the MBR code -- no partition table at all:

| observation | value |
| --- | --- |
| partition table after the run | `blank.img1 : start= 2048, size= 3143668, type=83, bootable` |
| files created | 1,233 |
| volume | `fsck.f2fs -f` clean; `/ReactOS` present, `system32` 830 entries |
| end of the run | `f2fs.sys: clean shutdown; volume marked clean` |
| boot-code step | `Boot code not installed: the system partition is not FAT; the boot partition carries it` |

So the creation half is the installer's: it writes the table, gives the partition type `0x83`, formats it F2FS
and installs into it.  The self-booting configuration needs **two** partitions -- the FAT one carries the chain --
and the automatic partitioning of 0.4.16 creates one partition per disk; the unattended flow therefore starts
from a disk that already has the 16 MiB FAT partition, and the F2FS root is either that same run's creation
(this section) or a partition the medium prepares.  Creating both partitions unattended is not wired, which is
the honest limit of this letter; the GUI's own partition manager can create and format partitions one at a time.

With that, every clause of Phase E is measured: the medium boots from ISO into the GUI, the installer creates the
partition, formats it F2FS, writes the system, and -- in the two-partition configuration -- the disk reboots into
that F2FS root and reaches a user session.

## Substage E4 (unattended seeds): one seed, two partitions, a disk that boots

The enterprise case is an unattended seed that takes a bare disk and leaves a bootable system, with no host step in
between.  The seed syntax is one new key:

```ini
[Unattend]
DestinationDiskNumber = 0
DestinationPartitionNumber = 2
AutoPartition = 1
BootPartitionSize = 16          ; MiB, FAT, created ahead of the install partition
```

On a disk that carries **nothing but MBR code**, one run produced:

| observation | value |
| --- | --- |
| trace | `E4_UNATTEND_LAYOUT: boot partition 0 (16 MiB, FAT, active), install partition 0` |
| system partition | `E3_SYSPART_TRACE: install partition 2 on disk 0, system partition 1 on disk 0` |
| partition table | `p1 start=2048 size=32728 type=04 bootable`, `p2 start=34776 size=3110940 type=83` |
| boot partition BPB | `spt 63, heads 255, hidden 2048` -- the geometry the BIOS uses for CHS |
| boot partition contents | `freeldr.sys` (269,312 -- our build), `rosload.exe`, `freeldr.ini`, `BOOTSECT.OLD`, `mbr.old`, `EFI/BOOT/BCD` |
| files installed | 1,230 |
| end of run | `f2fs.sys: clean shutdown; volume marked clean` |
| boot of that disk, no medium | ReactOS desktop with taskbar (screenshot `s9b.png`) |

### Six defects had to be fixed for a seed to work, each with its own measurement

1. **the disk page drew its list before the partitions existed.**  `RedrawDiskList` runs before the unattended
   branch, so `SelectRegion` had no row to match and the page never advanced: the install stopped with zero creates.
   The split now redraws after creating the pair.
2. **the formatter's name is `FAT`, not `FAT16`.**  `PlanVolumeFormat(…, L"FAT16", …)` reached fmifs as an unknown
   file system and the format of the boot partition failed with "could not be installed".  `fsrec.c:336` maps
   `FAT`/`FAT32` onto the MBR types; the seed uses those names.
3. **`SetActivePartition` returned before writing the flag.**  With the boot partition already recorded as the
   system partition, the early `return TRUE` skipped the write, and an MBR with no active partition boots nothing.
   The early path now writes the flag when the *layout buffer* does not carry it.
4. **the system partition came out as the F2FS one.**  `FindSupportedSystemPartition` prefers the alternative
   (install) partition when both live on the same disk, which is exactly this layout; the split records the boot
   partition as the system partition.
5. **the FAT BPB carried the surface geometry.**  `vfatlib/fat16.c` wrote `heads 16 / spt 63` from the volume's
   geometry, while the BIOS translates CHS with 255 heads above ~504 MiB, so the FreeLoader VBR read the wrong
   sectors (`Ldr not found`).  It now writes the translated geometry when the disk exceeds 1024 cylinders.
6. **the MBR's CHS triples had the same problem, one stage earlier.**  SeaBIOS answered `ERR` *before* dosmbr ran,
   because the table's CHS bytes described the surface geometry.  `partlist.c` rewrites the triples
   (`255 heads / 63 spt`) right after `WritePartitions` -- the path `fsutil.c:972` actually uses.

Isolating (5) and (6) took one decisive experiment: the same FAT partition image boots inside a table with the
translated triples and fails inside the table the setup wrote, with identical boot sectors otherwise.

### What is honest about this section

The boot of the seed-produced disk was verified **from the screen** (desktop, taskbar) in the first runs, because
the *release* `setuplib.dll` writes `Options=FASTDETECT` without the serial channel; the `DEBUG DEBUGPORT=COM1
BAUDRATE=115200 SOS` tokens live behind `#if DBG`.  The serial-evidence run uses a measurement build of the same
code, and it is measured: 4,207 serial lines from the seed-produced disk, booted with no medium attached --

```
(ntoskrnl/kd64/kdinit.c:103) ARC Paths: multi(0)disk(0)rdisk(0)partition(1) \ multi(0)disk(0)rdisk(0)partition(2) \ReactOS\
f2fs.sys: registered as a filesystem; majors=17 handlers=16
(ntoskrnl/mm/ARM3/session.c:795) Session 0 is ready to go: 0xBF7F0000 0xAEFBE000, 28e9 0xB1FFE5A0
```

with `freeldr.ini` on the boot partition carrying
`SystemPath=multi(0)disk(0)rdisk(0)partition(2)\ReactOS` and
`Options=FASTDETECT DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS` (the measurement build's form).

### 2026-11-04: the setup stages its own UEFI chain, a fresh install boots to the desktop

The install no longer needs a hand-staged ESP.  The medium carries FreeLoader as `efi/boot/bootia32.efi`
(`loader/uefildr.efi` too) and a `loader/freeldr.ini` template (`SystemPath=partition(3)\Windows`), and
`base/setup/lib/bootsup.c` installs the loader and copies the ini to the ESP.  Two platform traps were
measured and fixed there: creating a file through a custom `NtCreateFile` path (or copying the 1.4 MB loader a
second time) bugchecked fastfat inside `FatCreateNewFile` (`0x1E`, `0xC0000005` at `fastfat+0x1DBC4`), and
`CombinePaths` arguments must not begin with a backslash (`0xC0000033`).  The installed system must be booted
with **`-m 1024`**: with 2 GB the loader leaves a descriptor above the kernel's 1 GB direct map and
`ntoskrnl/nvs/arch/i386/boot.c` bugchecks `0x1A (0x444D4150 "DMAP", ...)`.

Measured on `/tmp/inst3.iso` (441,450,496 B) with a fresh 1.5 GB GPT disk: the wizard reaches "LiberNT is
installed"; the ESP carries `freeldr.ini` and `EFI/LiberNT/Boot/bootmgfw.efi` (the FreeLoader copy); the next
boot, with no medium attached and `-m 1024`, goes FreeLoader -> `freeldr.ini` -> `ntkrnlmp` on F2FS -> autochk
-> the first-boot device install -> the desktop, with no fatal system errors (screenshots `bootv2a.png`,
`bootv3a.png`, `bootv3b.png`, `bootv3c.png` in the run directory).

The same driver answers directory-change notification (`ReadDirectoryChangesW` completed with a 22-byte
`FILE_NOTIFY_INFORMATION`, `FILE_ACTION_ADDED`, `a.txt`) and derives 8.3 names at runtime (`dir /x` shows
`LONGFI~1.TXT`, `type C:\LONGFI~1.TXT` reads the long file, and `FileAlternateNameInformation` answers
`LONGFI~1.TXT`), with no bytes added to the on-disk format.

## 2026-11-12: the installed boot was a HAL pair, not a loader hang

The 2026-11-10 round ended with the installed system "hanging at the TianoCore logo": OVMF started
Boot0001/0002, the screen never changed, QEMU spun at ~100 %, and COM1 carried no kernel line.  It was
recorded as a FreeLoader UEFI problem.  It was not.

**The measurement that named it.**  The kernel prints a bugcheck to COM1 whether or not the kernel was built
for debugging; what it needs is the serial channel named in the boot options.  Adding
`DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS` to the installed `freeldr.ini` and booting the same disk with
`-enable-kvm` printed, within seconds:

```
*** Fatal System Error: 0x00000079
                       (0x00000002,0x00000000,0x00000002,0x00000000)
Backtrace: #00 ntoskrnl.exe+0xa1bc5  #01 hal.dll+0x9238d  #02 ntoskrnl.exe+0x43ca22 ...
```

`0x79` is `MISMATCHED_HAL`, and `hal/halx86/generic/halinit.c:121` raises it as
`KeBugCheckEx(MISMATCHED_HAL, 2, Prcb->BuildType, HalpBuildType, 0)`: the kernel's `BuildType` was **0**
(the free multiprocessor kernel `ntkrnlmp.exe`) and the HAL's was **2** (`PRCB_BUILD_UNIPROCESSOR`, the
free uniprocessor `hal.dll`).  The bugcheck runs before any video mode is set, so the last frame on screen is
the firmware's logo -- exactly the "hang" that was measured.

**Why the installer booted and the installed system did not.**  The medium's own root `freeldr.ini` names the
HAL: `Options=/KERNEL=ntkrnlmp.exe /HAL=halmacpi.dll /FASTDETECT /MININT ...`.  The template that the setup
copies to the installed volume (`boot/bootdata/preinstall.ini`) named only the kernel, so FreeLoader picked a
HAL by machine type and chose the uniprocessor one.

**The fix** is in the LiberNT tree, commit `ae2e52c877`:

```ini
Options=/KERNEL=ntkrnlmp.exe /HAL=halmacpi.dll /FASTDETECT /KDWATCHDOG=0
```

**Proof, end to end on the medium.**  The template was patched in the *working* medium (`usit-medium.iso`) by
writing the new `loader/freeldr.ini` into its existing 343-byte ISO extent (a remaster with xorriso changed
the ISO layout enough that the medium's UEFI bootmgr could no longer find `\EFI\LiberNT\Boot\winload.efi`, so
the file was replaced in place).  A fresh install on a 1.5 GB GPT disk then produced an ESP whose
`freeldr.ini` carries the HAL line, and the first boot of that disk, with no medium attached:

| point | observation |
| --- | --- |
| FreeLoader | `f2fs: mounted device 0, root ino 3`, then "Loading boot drivers..." |
| kernel | no `0x79`; the boot splash paints and animates |
| smss | "The system will now check the file system." then "Loading your personal settings" (winlogon) |
| first boot | "Installing devices 0 %" -- the documented first-boot device install |

Screenshots: `b1.png` (loader), `b2.png` (winlogon), `b3.png`/`b4.png` (device install).

**Two honest limits.**  The install's final shutdown still bugchecks `0x139` in `fastfat.sys` when the
power IRQ arrives (the stack is fastfat's, not this driver's), so the F2FS volume is left dirty; the
boot-time repair reconciles it and the boot proceeds.  And the first-boot device install is slow under this
host (2 % in four minutes), so "the desktop" is not yet re-measured after the HAL fix.

**What is still open.**  A second boot of the same disk reproduces it: the device-install page comes back
at 0 % and does not move (`q2.png`), so it is deterministic rather than a one-off.  The last measured screen
of the first boot is the device-install page:
"Installing devices" 0 % then 2 %, QEMU at ~108 % CPU, unchanged for thirty minutes (`b5.png` in the run
directory).  A trace-instrumented boot of the same install (the driver rebuilt with `request-trace`, the
volume rebuilt with `sload.f2fs`, `DEBUG DEBUGPORT=COM1 BAUDRATE=115200 SOS` appended to the same
`Options=` line) reaches winlogon, loads `user32.dll` (ino 1463, 1,671,235 bytes) and `win32k.sys`
(ino 1490, 2,137,513 bytes), then raises winlogon's own `0xC000021A` hard error
(`base/system/winlogon/winlogon.c:464`) after opening `imm32.dll` and `nfs41_np.dll`.  Every FSD request
before it is a **completed** read (the trace's last line is `read: done`), so this is the session manager's
next step, not a request this driver left pending.  The trace also shows the kernel's boot log and crash-dump
paths sending `FSCTL_GET_RETRIEVAL_POINTERS` (`0x90073`), which this driver answers
`STATUS_INVALID_DEVICE_REQUEST`; that is the dump writer reacting, not a cause.

**2026-11-12 correction: it was not a stall.**  With the host idle, the same untouched installer volume --
the one whose first boot had sat at 2 % for thirty minutes -- completed the device install and reached a
desktop with its taskbar (`o4.png`).  The thirty-minute run had several competing KVM guests and a 93-99 %
full root filesystem.  A gate watchdog (a one-second-slice wait that prints the holder's request major)
showed no sustained gate hold anywhere in the device install -- four sub-second waits at t = 16-18 s and
none later -- so the deadlock the symptom suggested did not exist.  What the investigation did find is that
the shipping driver printed a line per request to COM1 (create/read/fsctl/error) while `request-trace`
exists to keep exactly those out of a release build; they are now behind it, and the gate's wait now names a
holder that blocks it for more than a second (commit `21248b5`).  The `0xC000021A` seen on the
trace-instrumented volume was not reproduced without the trace build.

It is still **slow**: on this host the device install took hours of wall time (8 % after sixteen minutes,
the desktop present when the guest was checked again after ~2.8 h), not minutes.  The next suspect for that
is the write-through policy -- every registry write is a checkpoint commit -- and it is a measurement to
make (a write-back run of the same phase), not a claim.

**2026-11-15 verification: fresh install, first boot, and one honest gap.**  Medium rebuilt from the
`doorsos-release` build tree with `boot/f2fs-medium/assemble.sh` and a dist from `scripts/release.sh`
(driver sha256 `b050c41de79d0da2…`, the `Cell` build).  Install from the Install click to "LiberNT is
installed": **1,066 s**.  First boot: loader check (slow, as F2FS checks are), "Installing devices 2 %" at
7 min, desktop at 12 min, **no `PANIC` line**, one 0-second gate-wait notice (major 9).  The installed
volume's driver hash equals the dist's.  `dir c:\` from the live medium with the disk attached: "Volume in
drive C is System", "7 Dir(s) **713,031,680 bytes free**" -- the free-space fix holds on a fresh install
(the host checkpoint says 344 free segments, the guest's live accounting 340; the 4-segment lag is open).

**The shell crash-loops, so the taskbar comes and goes.**  `explorer.exe` crashes with
`ExceptionCode c0000094` (`STATUS_INTEGER_DIVIDE_BY_ZERO`) at `comctl32!0x4ba0d`, called from `shell32`
(the taskbar/toolbar creation), every 60-100 s, each restart at a new ASLR base.  It is a restart loop,
not a one-off: the taskbar does appear between restarts (measured at ~17 min on the pre-cache build and
~24 min on the `Cell` build, both with DEBUG), and the next crash takes it down again -- 8 and 9
`ExceptionCode` lines in the two runs' serials.  An earlier reading of "the taskbar never appears" was
taken while it was still crash-looping, and is corrected here.
**The crash is not the filesystem:** the five binaries involved (system32 and winsxs `comctl32`,
`shell32`, `user32`, `explorer`) hash **identical** to the medium's copies, the volume checks clean, the
live medium -- same binaries -- shows a stable taskbar at once, and the pre-cache build (commit
`21248b5`) crashes exactly as the `Cell` build does.  Next: the comctl32 toolbar path itself (a tree bug
to report upstream), or a manifest that selects the 5.82 comctl32 for `explorer.exe`.

**A crash-dirtied volume used to be unrepairable; repair now derives the inode counter (commit
`aee40d8`).**  Killing QEMU in the middle of a write left the volume with `orphans present` and a
checkpoint claiming 1885 inodes while the tree reaches 1884; `f2fsnt repair` refused ("1 structural
problem(s); refusing to repair a volume whose structure is in doubt"), and FreeLoader then could not boot
it (the kernel never started).  The rule `open_repairing` already applies to `valid_block_count` and
`free_segment_count` -- the areas are observed, the counters are derived -- was missing for the inode
count.  `F2fs::count_reachable_inodes` walks the tree; `Writer::open_with` runs that walk **after the
orphan replay** (the replay also decrements the counter) and publishes the walk; `check` now separates
structural findings from the counter one, and `repair` refuses only the former.  Measured on the real
crash-dirty partition: before `the tree reaches 1884 inodes, the checkpoint claims 1885`; `repair` ->
`only the derived inode counter disagrees ... reconciling it from the tree` ... `repaired`; `check` ->
`no problems found`.

**The shell crash is fixed (LiberNT commit `e4faf1e95b`).**  `LISTVIEW_SaveTextMetrics` leaves
`ntmHeight` at 0 when `GetTextMetricsW` fails, and `LISTVIEW_GetItemMetrics` divided by it; the guard
skips the round-up when the metric is unknown.  Measured on the installed volume with the rebuilt
`comctl32_v6` copied in: **zero `ExceptionCode` lines** in a 20-minute boot (the unfixed module produced
8-9 `c0000094` in the same window), and the desktop came up with its icons and a **stable taskbar** at
~13 min and still there minutes later.


**2026-11-16 install-tree audit (`scripts/verify-installed-tree.py`).**  Comparing the installed volume
against the medium's `Windows/` tree (case-insensitive path, sha256 per file): **1,399 of 1,414 source
files byte-identical**; 7 intentionally absent (`iexplore.exe`, `unattend.inf`, `welcome.ini`,
`applaunch.exe`, `BCD-Template`, two per-profile Quick Launch links); 8 differing, all explained -- the
five registry hives (built by setup, not copied), `hal.dll` (the setup picks the HAL by machine type),
`drivers/f2fs.sys` (the grafted driver), and the patched winsxs `comctl32.dll` under test.

**The audit also found a rare data corruption, which is the important part.**  Some installed files differ
from the medium in **a few 16-byte runs inside one 4 KB block**, everything else identical:
this install `system32/crtdll.dll` (16 bytes at 84,144); the previous install
`fonts/notosansjp-regular.otf` (16 bytes), `system32/netcfgx.dll` (2 runs of 16 in block 54) and
`system32/wsdapi.dll` (4 runs of 16 in block 27).  The volume's bytes look like unrelated memory content,
not shifted file data, and the sizes match exactly.  That is a write-path defect (a page reaching the
volume with 16-byte holes), not the installer losing files; it needs the write path instrumented (count
block writes whose source page differs from a re-read) before it can be named.

**2026-11-20: write-back is the default, and the write path was measured.**  The benchmark's file-cache test
could not finish because every write committed a checkpoint, so the policy is now write-back by default
(`WriteBack=0` keeps the old behaviour), paging writes defer in write-back, and an extending write no longer
commits (`SetEndOfFile` and the cached-write extension both deferred).  Gate: **TOTAL=510** (HOST=46 WINVOL=6
CLI=41 NT=189), clippy clean, DRIVER IMAGE OK.  A/B on the 4 GB bench volume, same 1.5 MB `copy /y`, timed in
the guest: **write-through 42.75 s (36 KB/s) vs write-back 19.26 s (79 KB/s)**.  A temporary duration probe
(removed before the commit) showed **250-320 ms per 16 KB cached write with zero commit cost lines** -- the
commits are batched -- and block I/O under 20 ms each.  The remaining bottleneck is amplification: a new unit
test counts **20 block reads + 14 block writes for one 16 KB write**, and at the guest's millisecond-per-I/O
that is the whole 250-300 ms.  Two earlier flaky-looking gate results were toolchain flakes, not regressions:
one CLI test failed under the parallel gate and passes alone, and `rustc` segfaults below
`RUST_MIN_STACK=134217728` when building test targets.

**2026-11-25: the write path (write-back by default, no per-write mount, no per-block summary rewrite).**  The
benchmark's file-cache and general suites could not finish because every write committed a checkpoint and every
write re-read the volume; both are gone.  `WriteBack` is the default (`WriteBack=0` opts out), paging and
extending writes defer, `Writer::read_inode` reads the inode through the session's NAT instead of mounting the
volume (10 block reads -> 2), and the SSA entry patches for an inode rewrite go through the cached summary
block instead of one read-rewrite per data block.  Block operations per 16 KiB write, host-counted: 34 -> 11.
Gate: **TOTAL=510** (HOST=46 WINVOL=6 CLI=41 NT=189), clippy clean, DRIVER IMAGE OK.  Guest, 1 vCPU / 1 GiB,
4 GiB F2FS bench volume: `mmccbench -only cc -t 1` completes (it never did before) with `cc_write_cached 2.0
MB/s`, `cc_read_hot 4.1 MB/s`, `cc_read_random_hot 538.5 ops/s`, `cc_mapped_read 909,684.7 pages/s`;
`-suite general -t 1` completes with **`gen_file_seq_write 7.0 MB/s` against 0.8 MB/s before the fix** (8.75x),
`gen_file_seq_read 3.2 MB/s`, `gen_map_seq_read 1,436,493.8 pages/s`; `gen_process_spawn` returns `ERROR 31`
(a Win32 process-creation row, recorded as observed).  The 1.5 MB copy fell 42.75 s -> 32.95 s; what is left is
the per-block I/O latency of this VM's IDE stack (20-45 ms measured), not the filesystem's operation count.
Flake seen once: the C boot-stage reader failed one byte of `oracle/img/f2fs-base.img` inside the gate, passed
three times standalone and in two other gate runs; the fixture image is fixed and the probe is deterministic, so
that is a probe-side flake to chase separately.
