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

## What this evidence does *not* cover

* File **contents**: a read IRP is now issued and completes, and the bytes it delivers are wrong (above).
  Nothing yet reads a file's contents through the driver and gets the image's bytes, so anything comparing
  them is still a claim about the core rather than about NT.
* The security handlers, `SET_SECURITY` included, are untested on the target.
* Writes through the driver (`IRP_MJ_WRITE`, create-with-content, delete): every write-intent entry point
  returns `STATUS_NOT_IMPLEMENTED` before it reaches the data path.  That is a measured refusal, not an
  unimplemented end -- the ends exist and are refused.
