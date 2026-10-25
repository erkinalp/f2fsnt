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

## The ACL round trip is a host test, not a VM one

`security_round_trips_through_the_nt_layer` drives `query_security` and `set_security` -- the same two
functions the `IRP_MJ_QUERY_SECURITY`/`SET_SECURITY` handlers wrap -- over a volume the project formatted, and
asserts `0755 -> 0640, uid 4242, gid 4343` reads back.  The handlers themselves have been built and linked
into both driver images but **not exercised on ReactOS**; that is stated in STATUS.md rather than implied.

## What this evidence does *not* cover

* File **contents** have never been read or written through NT.  The read IRP is never issued, so there is
  nothing to compare.
* The security handlers, `SET_SECURITY` included, are untested on the target.
* Writes through the driver (`IRP_MJ_WRITE`, create-with-content, delete) are unimplemented ends, not merely
  untested.
