# An F2FS reader for FreeLoader (BIOS installs)

Putting the boot on f2fs means FreeLoader must read it, and FreeLoader is C with a very small interface:
`DEVVTBL` is `Open`, `Read`, `Seek`, `GetFileInformation`, `Close`, plus a mount probe and
`GetVolumeSize` (`boot/freeldr/freeldr/include/fs.h`).  `f2fs.c` would sit beside `btrfs.c`, `ext.c` and
`ntfs.c`, and be wired into `fs.c`'s mount list.

Read-only is not a limitation here, it is the whole job: the bootloader never writes.

## What must be read, in order

| step | where | notes |
|---|---|---|
| superblock | 1024 bytes into the volume | magic `0xF2F52010`; the field at 0x24 is `block_count`, and `cp_blkaddr`/`nat_blkaddr`/`main_blkaddr` come from here |
| checkpoint | `cp_blkaddr` (pack One) and `cp_blkaddr + 512` (pack Two) | both packs are candidates; take the higher `checkpoint_ver` whose checksum holds.  A bootloader that reads only pack One will fail on the volume whose last commit alternated |
| **NAT journal** | in the checkpoint's data summary block | **mandatory, even for reads.**  `mkfs.f2fs` puts the *root inode's* NAT entry here, so skipping it gives a volume where `/` does not exist.  With `CP_COMPACT_SUM_FLAG` the layout is `\|nat_journal\|sit_journal\|hot\|warm\|cold\|` and the NAT half is at offset 0; without it, at `SUM_JOURNAL_OFF` of the *hot data* summary block |
| SIT, SSA | — | not needed to read.  SIT would only be needed to *write*, and SSA for validation |
| inode | `NAT[nid].block_addr` | the root is `root_ino` = 3 |
| node tree | inode `i_addr[923]`, then `i_nid[0..2]` direct nodes, `i_nid[2..4]` indirect, `i_nid[4]` double-indirect | 1018 addresses per node; the same arithmetic as `f2fs-core`'s `group_slot` |
| dentries | inode data, or **inline in the inode** | small directories are inline (flag bits in `i_inline`); a reader that only looks at data blocks will see an empty root |
| names | hashed with `f2fs`'s `tea_hash_name`, and compared byte-wise | lookups use `hash_code` first, then compare the name |

## The two things a naive reader gets wrong

1. **Skipping the NAT journal.**  Every freshly formatted volume hides its root inode there.  This is the
   same finding that made a bare `mkfs.f2fs` volume unmountable in the Rust core, and a bootloader hits it
   on the *first* boot of the *first* install.
2. **Exact-case lookups.**  f2fs is case-sensitive; FreeLoader asks for `freeldr.ini`, `ntoskrnl.exe`,
   `SystemRoot\...` with whatever case the install wrote.  So the reader needs the same policy the driver
   uses -- exact match first, then a case-insensitive fallback -- or an install that chose `FREELDR.INI`
   boots only by luck.  This is why the "aware reads" decision matters beyond the driver: it is a *boot*
   requirement.

## Case-aware lookup: a consequence of human-edited configs

`freeldr.ini` is meant to be edited by humans, like `boot.ini` and `grub.cfg` -- and that makes case
folding a robustness requirement rather than a nicety, in two places:

* **the filename itself**: someone will write `FreeLDR.ini` or `FREELDR.INI`;
* **every path inside it**, which is also typed by a person: `\reactos\SystemRoot=...` pointing at
  `\ntoskrnl.exe` that the installer wrote in another case.  This is a one-line edit that looked correct
  on Windows -- where the NT driver folds the case for them -- and stops the machine booting.

So the rule is: resolve **every component** exact-match first, then case-insensitive.  Exact-first is not
politeness: a f2fs volume may legitimately hold `README` and `readme`, and folding must never shadow the
exact name.  Where several entries fold to the same match, take the lexicographically smallest and be
deterministic.

And the failure has to be useful, because the person reading it is in recovery holding the config they just
edited:

```
f2fs: not found: \reactos\ntoskrnl.exe  (no case-insensitive match either)
      \reactos contains 14 entries
```

That distinguishes the three things it could be -- wrong path, wrong case, or wrong volume -- where
"file not found" distinguishes none of them.

## Boot-relevant constraints

* 4 KiB f2fs blocks are eight 512-byte sectors; reads go through FreeLoader's `disk_read` (INT 13h on
  BIOS), which is where the 64 KiB DMA boundary and retry behaviour live -- `btrfs.c`'s `disk_read` helper
  is the model.
* No writes, no checkpointing, no allocation of blocks: only reads, and a bounded amount of memory
  (`MmAllocateMemory`), so the node cache has to be small and direct.
* A volume that needs repair still has to *read*: since the reader never trusts the counters, a volume
  whose `valid_block_count` is wrong is readable anyway -- which is exactly the case where the OS driver
  would mount read-only.

## The stability contract (this is the hard requirement)

On Apple Silicon the **internal ESP is the only boot source**, so booting anything else means copying the
EFI loader onto that ESP.  A bug in `f2fs.c` is then not *permanent* -- recovery mode (or another OS, or a
USB on other hardware) can delete the boot entry and replace the file -- but it costs a recovery boot on
the very machine that will not start, which on a headless or kiosk system is a site visit.

So the standard is not "it never breaks"; it is two things that survive the correction:

* **it never breaks silently**: a version string and a named reason on screen, because the person reading
  them is in recovery wondering what to replace;
* **it is updated only for on-disk format changes**, since the format is what actually stays put -- a
  two-year-old loader reading a current volume is the normal case, and that is the property to protect.

So the reader is written to a **frozen contract**, not to the current code's convenience:

* **Read path only**, and only the stable half of the format: superblock, checkpoint (both packs, chosen
  by version with the checksum verified), NAT journal, NAT, inode, dentry, data.  No SIT, no SSA, no
  counters.
* **It does not depend on the counters at all.**  A volume whose `valid_block_count` disagrees with the
  SIT -- dirty, half-repaired, or left read-only by the OS driver -- is still bootable, because nothing on
  this path consults them.  That is a deliberate stability property: the loader works on volumes the
  writer refuses.
* **Every feature bit is classified once**, and the classification is the deliverable:
  * supported: `inline_data`, `inline_dentry`, `extra_attr` (honour `i_extra_isize`, or the inode layout
    shifts under you), everything else that changes no read-path structure;
  * rejected **by name, with a message**: compression, verity, encryption, and any unknown bit.  A loader
    that prints "unsupported feature bits 0x…" is recoverable; one that hangs is not.
* **No writes, no allocation of blocks, bounded memory.**  A boot loader that needs a heap the size of the
  volume is not a boot loader.
* **Bounded loops and no trusting of counts**: a corrupt `n_nats`, name length or block count must end in
  a message, not a walk off the end.

### Recovery is a FAT operation *on PC*, and the layout should keep it that way

**Scope, because the two platforms differ -- but less than it looks.**  This section holds for BIOS and
UEFI on PC hardware, where the boot partition is FAT by the firmware's rule.

On **Apple Silicon there is no FAT partition on the internal disk at all**: iBoot understands only APFS,
and every partition of the internal GPT is an APFS container.  But the chain is one link longer than "iBoot
loads our loader":

```
SecureROM -> iBoot (NOR stage, understands APFS) -> iBoot stage 2 (macOS's bootloader)
          -> a macOS-shaped "shell" volume whose *kernel* slot holds our first stage
             (signed per machine, installed with macOS tooling)
          -> our shim, which has ordinary block access, chainloads the real loader
          -> FreeLoader, and from there the payload
```

Per Asahi's platform documentation, iBoot's second stage cannot be replaced but the kernel can, so a
third-party OS bootstraps from "a volume with just iBoot and a few files to convince Apple's boot
infrastructure that it is a legitimate OS", and after that stage "we can chainload to anything we want
from filesystems more standard in Linux land".

Two consequences that matter here:

* **Hosting is still not reading.**  Nothing we write needs an APFS parser: iBoot does the APFS part, and
  from the shim onward we have full block access.
* **On Apple Silicon, f2fs can host FreeLoader -- but should not.**  Technically the shim can read
  anything, so a FAT partition is not required.  Operationally, though, the easy recovery path is "boot
  the big macOS and replace the file", and macOS cannot write f2fs; putting the loader there would leave
  only recoveryOS.  So the loader and its config belong on a filesystem macOS mounts out of the box (a
  plain APFS volume in the container), and only the payload belongs on f2fs.

That gives a three-tier split by *cost to replace*, which is the property that matters when something is
broken:

| piece | lives on | cost to replace | changes? |
|---|---|---|---|
| shim (per-machine signed, "kernel" slot) | APFS shell volume | re-signing, boot policy | **never** -- so it stays minimal: find the loader, load it, jump |
| FreeLoader + `freeldr.ini` | plain APFS volume | file copy in macOS | only for on-disk format bumps |
| payload (`ntkrnlmp.exe`, `SystemRoot`) | **f2fs** | needs the reader (the OS's own job) | freely |

Recovery is recoveryOS (a fuller macOS with a root shell, though SIP/AMFI restrict what may touch the boot
policy), with DFU below it for the cases where iBoot itself is gone -- so "not brickable" holds, and the
cost of a bad loader is a recovery boot either way.

What still holds everywhere: the *f2fs* side of the dependency graph is only the payload, and the reader
is a self-contained thing with a `f2fs_dev_read` callback, so it does not care who hosts it.


The recovery procedure is: delete the boot entry, copy a working loader onto the ESP, add the entry back.
Note what that does *not* involve -- f2fs tooling, a Linux live image, or a working f2fs reader.  That is a
property of the layout, not of luck, and it should be preserved deliberately:

* **Everything needed to reach the diagnostic lives on FAT**: the loader itself and its config
  (`freeldr.ini`).  Only the *payload* -- `ntkrnlmp.exe`/`ntoskrnl.exe`, `SystemRoot` -- comes from the
  f2fs volume.  If the config lived on f2fs, a reader bug would also take away the file that tells the
  loader what to do, and recovery would need f2fs tools -- exactly the dependency we are trying to avoid.
* **The loader is one file with no sidecars**, no install-time state, and nothing written back to the ESP.
  Replacing it is a copy, not a reinstall.
* **The diagnostic names the file and its version**: "f2fs: unsupported feature bits 0x… (loader 1.3), use
  a newer boot loader" tells someone in recovery precisely which file to replace.  A hang tells them
  nothing, and a wrong-but-alive boot tells them less.

This is also why the f2fs reader must be *hungry for nothing*: the less it needs from the volume to start
talking, the more of the failure surface fits on the one partition any OS can mount.

### What that means for our formatter

`f2format` must keep a **boot-safe baseline** it never crosses by accident: `inline_data` and
`inline_dentry` are fine (and default), `casefold` stays off unless asked for, and the features a v1
loader rejects stay off unless the user opts in *knowing* their loader predates them.  A volume that the
OS driver accepts and the frozen loader cannot read is the failure mode to design out, not to debug later.

### Apple Silicon specifically

The volume may live on a *different* disk from the ESP, so the probe must be prepared to be offered every
partition of every disk and to say "not mine" cheaply and quickly -- no writes, no long scans, no
assumption that the boot volume is disk 0.

## Verification plan

The Rust core is already the oracle: `f2fsnt ls -R`, `f2fsnt cat` and `f2fsnt stat` read the same fields
from images built by `mkfs.f2fs` + `sload.f2fs`.  So the same image, read by both, gives a diff of
"names, inodes, sizes, bytes" without needing a filesystem-level oracle twice.  Then the real test: a
QEMU BIOS install whose boot partition *is* the f2fs volume, booted with a FreeLoader built with `f2fs.c`.
