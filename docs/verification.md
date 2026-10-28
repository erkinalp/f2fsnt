# What is verified, and what is not

This file exists for one reason: a claim in this repository should be checkable by
someone who does not trust me. Everything below is either backed by a test that
adjudicates against the reference tools, or listed as a boundary. Nothing is claimed
on the strength of having read the Linux implementation.

## The rule

The reference tools are the authority, not this code:

| tool | role |
| --- | --- |
| `mkfs.f2fs` | formats the ground-truth images |
| `sload.f2fs` | writes a fixture tree into one |
| `fsck.f2fs -f` | **the adjudicator**: a volume is accepted when `fsck` reports no `[FIX]`, no `[ASSERT]`, no `Error:` and no `[Not Ok`/`[Fail]` line |
| `dump.f2fs -d 1` and `-i N` | the independent decoder, used to corroborate field-by-field |

`oracle/build-image.sh` regenerates `oracle/img/f2fs-base.img` (256 MiB, `-l f2fsnt`)
plus the fixture via `sload.f2fs`, checks it with `fsck.f2fs`, and captures
`oracle/logs/dump-base.txt`. `oracle/img/f2fs-xattr.img` (64 MiB, `-C file_contexts`)
covers the xattr index.

Two habits the tooling forces, both learned the hard way: `dump.f2fs`'s `-s`, `-a`,
`-n` and `-b` print *nothing* in this version (only `-d 1` and `-i N` work, the latter
run with `< /dev/null`), and `fsck.f2fs` must be run with `-f` to reach its repairing
path rather than stopping early.

## Reading a real image

`crates/f2fs-host/tests/oracle.rs` is the external suite; it is skipped with a printed
`SKIP` when the reference tools or images are absent, so it never silently passes.

| what it proves | test |
| --- | --- |
| geometry, areas and checkpoint fields agree with `dump.f2fs` | `structure_agrees_with_dump_f2fs` |
| every path in the fixture reads back byte for byte — 624 inodes, 620 files, 27,701,042 bytes of content | `every_fixture_path_round_trips_byte_for_byte` |
| the inline-data flag and the size agree | `inline_data_flag_implies_the_size_fits` |
| the fixture's 601-entry directory really is hashed across dentry blocks | `large_directories_use_multiple_dentry_blocks` |
| a literal colon in a name survives | `literal_colon_names_round_trip` |
| a read-only device is reported read-only rather than failing | `a_read_only_device_is_reported_read_only` |
| the extended attributes on the `-C file_contexts` image agree with `dump.f2fs`, `i_xattr_nid` included | `xattrs_agree_with_dump_f2fs` |
| SIT, SSA and the node tree agree with the checkpoint | `sit_and_ssa_agree_with_the_checkpoint_and_the_node_tree` |
| names at the UTF-16 boundary re-encode without loss | `every_name_survives_the_utf16_boundary` |
| NT paths resolve against a real volume | `nt_paths_resolve_against_a_real_volume` |
| the probe says mountable/unmountable for the right images | `probing_real_images_gives_the_right_verdict` |
| a formatted volume is accepted | `a_formatted_volume_is_accepted_by_fsck_f2fs` |

## Writing to one

Every write-path test ends by running `fsck.f2fs` and requiring *repair-free* output
with exact counters — `valid_block_count`, `valid_node_count`, `valid_inode_count`,
`free segment_count matched with CP`, `SIT valid block bitmap checking`, `next block
offset is free` and `other corrupted bugs` all `[Ok..]`. A test that only compared
bytes would not notice a volume that fsck has to rescue.

| operation | test |
| --- | --- |
| create a file | `fsck_f2fs_accepts_a_volume_this_writer_created_a_file_in` |
| store a multi-block file | `fsck_f2fs_accepts_a_volume_this_writer_stored_a_data_file_in` |
| unlink | `fsck_f2fs_accepts_a_volume_this_writer_unlinked_from` |
| mkdir | `fsck_f2fs_accepts_a_volume_this_writer_made_a_directory_in` |
| truncate (shrink) | `fsck_f2fs_accepts_a_volume_this_writer_truncated_a_file_in` |
| rename | `fsck_f2fs_accepts_a_volume_this_writer_renamed_a_file_in` |
| create and remove a whole lifecycle, ending at the exact formatted baseline | `fsck_f2fs_accepts_a_volume_after_a_full_create_and_remove_lifecycle` |
| segment switching *and* a level-1 direct node: a 1200-block file spanning three data segments | `fsck_f2fs_accepts_a_volume_with_an_indirect_file_spanning_segments` |

That last one exercises three things at once and is the strongest claim here: the
volume is `0x4b4` blocks, `0x3` nodes, `0x2` inodes and `0x10` free segments, fsck
repairs nothing, and every byte reads back through the inode's own addresses and
through the direct node.

## The tools built on that core

* `f2fsnt ls -R` lists 620 files and `cat` reproduces 27,668,274 bytes byte for byte
  against the fixture tree, and `f2fsnt check` reports `no problems found` on the real
  `mkfs`+`sload` image (exit 0). The audit is a *check*, so the test that matters is
  that it passes on a healthy volume — which is how its first version was falsified:
  it demanded one block address per block the size implies, and a real hashed
  directory legitimately has `i_addr[3] == 0`.
* `f2format`'s output is accepted by `fsck.f2fs` repair-free and the feature it set is
  visible to `dump.f2fs`; `--dry-run` is proven to write nothing by hashing the image
  before and after (identical).

## The format's rules, established by measurement

These are the non-obvious facts this repository depends on. Each was found by
measuring the reference tools, and each is enforced somewhere: a reader that ignored
any of them would misread a real volume.

| fact | where it matters |
| --- | --- |
| a data block's summary names its **holder**: the inode for a block in `i_addr`, the direct node for one past it, with the index *within that node* | `ssa.rs`, `fs.rs::data_block_ref`, `mutate.rs` |
| that summary's `version` mirrors the **holder's** NAT version, so moving a node obliges carrying its data blocks' versions | `mutate.rs::rewrite_inode`, `set_ssa_version` |
| the compacted data summary is `[HOT_DATA's NAT journal][COLD_DATA's SIT journal][the three cursors' entries]`, not a copy of a summary block | `format.rs::compact_data_summary` |
| F2FS mixes two bit orders: MSB-first for SIT `valid_map` and the SIT/NAT version bitmaps, LSB-first for the dentry bitmap | `bit.rs` |
| SIT and NAT have two homes selected by one bit per block in the checkpoint's tail, written before the CRC covers it | `checkpoint.rs`, `format.rs::write_pack` |
| `i_addr` is not always an address array — a symlink stores its target there, an inline file its content, an inline-dentry directory its entries | `f2fsnt check` |
| a missing address is legal twice over: a sparse hole, and a hashed directory's unused bucket slot | `f2fsnt check` |
| `i_blocks` counts the direct node as well as the inode's own node | `mutate.rs::create_block_file` |
| an emptied segment that is not a *current* segment becomes free, because fsck recomputes that count | `mutate.rs::free_block` |
| a compacted pack's summary blocks are located **arithmetically** from the checkpoint: `start_sum_block` is `cp + cp_pack_start_sum`, and `sum_blk_addr(sbi, NR_CURSEG_NODE_TYPE, i)` is `cp + cp_pack_total_block_count - 4 + i`, with `alloc_type = SSR` giving each data cursor a whole block and `LFS` packing them flat | `format.rs::write_pack`, `mutate.rs::commit` |
| a **current** segment's summary lives only in the checkpoint pack -- the kernel writes a segment's SSA block when the segment is *closed* -- so a writer rebuilding a pack from the SSA area must first complete those entries from the live pack | `mutate.rs::complete_current_summaries` |
| a name belongs in the block its **hash and level** select, not in whichever block has room: level 0 covers blocks 0-1, level 1 covers each bucket's two, and a directory therefore has **legitimate holes** | `dir.rs::dir_block_index`, `mutate.rs::place_dentry` |

## Boundaries — what is *not* verified

Stated plainly, because a boundary that is not written down looks like coverage.

* **No Windows host.** `f2fs-nt` is compile-verified (`cargo check --release -p
  f2fs-nt --target x86_64-pc-windows-msvc`) and nothing more: no IRP is ever
  dispatched, and the dispatch table deliberately implements zero majors, which
  `nothing_claims_to_be_implemented_that_is_not` asserts. There is no IRP-based
  `BlockDevice`, so the driver cannot yet read a volume it claims.
* **No live mount.** `/dev/fuse`, `/dev/loop*` and root are all absent on the build
  host, so no kernel ever mounts one of these volumes. All access is through the
  crate's own `BlockDevice` and the reference tools.
"* **Writing into a volume built by the reference tools is verified too.**  Every
  write-path test used to begin with `format`, which hid two faults that only a *foreign*
  volume can show -- its cursors one and two are empty on a volume this repository
  formats, so parts of the pack layout are unobservable, and it declares LFS where
  `sload.f2fs` declares SSR.  `fsck_f2fs_accepts_a_volume_from_sload_that_this_writer_renamed_in`
  now renames names inside the fixture's 601-entry directory and requires fsck to be
  silent.

* **Indirect nodes are one level deep.** A file past `923 + 1018` blocks is refused
  (`a_file_needing_a_second_level_of_indirect_nodes_is_refused`), not truncated.
* **`truncate` refuses across a direct node**, because shrinking into one has to
  rewrite it and carry the version of every block it still holds.
* **Refused, by design, rather than attempted:** multi-device volumes; superblock
  checksum formatting; `rmdir` of a non-empty or inline-dentry directory; creating in
  an inline-dentry directory; cross-directory `rename`; truncating a directory;
  growth via `truncate`; a second level of indirect nodes.
* **No roll-forward recovery.** A dentry is written in place, so a crash between
  metadata writes can leave an entry naming a nid the surviving checkpoint does not
  map. The copy flip makes the *metadata* atomic; the dentry is not.
* **One dentry block per directory chain** — the bucket layout is read correctly, but
  no additional index level is ever built by the writer.
* **ACLs used to be listed here as "not implemented", and that is no longer true.**  This
  entry said the representation was specified in `nt-integration.md` §6.3 "but no code
  decodes or synthesises one".  Both halves now exist and are tested: the POSIX ACL blob
  round-trips through `xattr` (§"Access control lists"), and `ntsec` encodes and decodes a
  `SECURITY_DESCRIPTOR_RELATIVE` and maps the two ways (§"Windows security descriptors").
  The boundary that replaced it is narrower and is stated where it belongs: the driver
  enforces the descriptor on the two security majors and not on the data path, which is why
  `FILE_PERSISTENT_ACLS` is not advertised.
* **`xattr` *writing* has no independent oracle.**  `setfattr`/`getfattr` are not installed,
  so the write path is checked by our own reader and by `dump.f2fs` rather than by a second
  tool that could disagree with both.
* **Sparse files cannot be created**; holes are only read tolerantly.
* **The initial free-nid scan is not reproduced** (`nat.rs`), which bounds how
  quickly the writer finds a free node id after a volume is heavily used.
* **`f2format --features`** can write `extra_attr` and nothing else; every other
  feature is refused by name, because claiming a feature the writer does not honour
  produces a volume that is wrong from birth.

## Extended attributes

Reading them is oracle-verified (`xattrs_agree_with_dump_f2fs`), and **writing them is
implemented for one of the two places a stream can live**:
`fsck_f2fs_and_dump_f2fs_agree_on_the_xattrs_this_writer_sets` adds `user.probe` to the
reference image's root and requires `dump.f2fs` to decode both that and the
`security.selinux` `sload.f2fs` had already put there, with `fsck.f2fs` repair-free.

**Which place is decided by `INLINE_XATTR`, and the two are not interchangeable.** The files
this writer creates set it (`create_inline_file` mirrors `sload.f2fs`:
`INLINE_DATA | INLINE_DOTS | INLINE_XATTR`), so every reader -- this one and `dump.f2fs` --
looks in the inode body's inline area and *never* at a node; a node written for such an inode
is unfindable. Conversely, writing the inline area is **refused**: an attempt produced a
volume `fsck.f2fs` rejects with `SIT valid block bitmap checking [Fail]`, while the same
volume without the write is clean, so the fault is in that write. An inode with
`i_inline == 0` -- which `create_file` makes for block-backed files, and which the fixture's
root has -- takes the node path, and that is what is verified.

Three more things the implementation depends on, each measured from a real node rather than
inferred from the code around them:

* the footer's `flag` carries the marker in its **high** bits:
  `flag >> OFFSET_BIT_SHIFT == XATTR_NODE_OFFSET`, whose value is **524287**; a real node has
  `flag = 0xFFFFFFF8`.  So the flag to write is the offset *shifted left*;
* the xattr node's **NAT entry names the owning inode** (`nat.ino = 3` for the fixture's
  root), exactly as a direct node's does.  `fsck_chk_xattr_blk` passing `F2FS_FT_XATTR` to
  `sanity_check_nid` does not mean the entry stores that type;
* the node **counts in `i_blocks`**, and the body is a 24-byte header (`h_magic`,
  `h_refcount`, `h_reserved[4]`) followed by entries of stride `align4(4 + name + value)`,
  terminated by a zero entry.

Two boundaries follow from the same mechanism, and both are **refusals rather than silent
loss**, because in each case the alternative was a write that looked successful and was not:

* a second `set_xattr` in one session is refused.  The node's new address is buffered until
  `commit` while the read goes through the device, so the second call would read the old
  stream, replace one entry, and write the rest away -- it did, before the guard;
* an inode with no inline area and no free name slot... is not a case: the node simply grows
  by adding an entry to the stream.

**The trap that cost two rounds' measurements**: `fsck.f2fs` repairs **in place**, and a
failure at `fsck_chk_xattr_blk` zeroes `i_xattr_nid`.  Comparisons of "my node" against the
fixture's were therefore readings of the repaired image and showed nothing.  Preserve a copy
before running fsck, or measure a fresh one.  The same applies to the *bisect* that found the
node path working: removing the write and re-running regenerates the image, which is why that
run was trustworthy and the earlier ones were not.

## Access control lists

An F2FS ACL is an **xattr blob**: `system.posix_acl_access` (index 2) or
`system.posix_acl_default` (index 3), whose content is the kernel's
`posix_acl_xattr` format -- a version word and eight bytes per entry
(`struct posix_acl_xattr_entry`), with no padding and no terminator, so the entry count is
the length divided by eight.  Both the layout and the tag and permission values come from
`include/uapi/linux/posix_acl_xattr.h` and `posix_acl.h` rather than from memory.

`dump_f2fs_decodes_the_acl_this_writer_sets` writes a six-entry extended ACL through
`set_xattr` and requires `dump.f2fs` to decode it -- `e_name_index:2`, `e_value_size:52` --
with `fsck.f2fs` repair-free.  `f2fs-core::acl` is the codec: `parse`/`encode`, the tag and
permission constants, `PosixAcl::from_mode`, and the kernel's `posix_acl_equiv_mode` test as
`to_mode_if_equivalent` (a mode's ACL is exactly owner/group/other; anything with a named
entry or a mask is extended and the mode alone cannot express it).

Two things this needed, and one that is still missing:

* **an empty `e_name` is legal and required** for the three indices whose prefix *is* the
  whole name -- `system.posix_acl_access`, `system.posix_acl_default` and `system.advise`.
  `xattr::build` rejected it, which made ACLs unwritable; that was the blocker;
* writing one needs an inode that takes the **node** path, so this is verified on a fixture
  inode with `i_inline == 0` (see the xattr section above for why an inline inode cannot be
  used yet);
* **NT security descriptors were "not implemented" when this bullet was written**, and the
  next section is where that changed: `f2fs-core::ntsec` now encodes and decodes a
  `SECURITY_DESCRIPTOR_RELATIVE`, an `ACL`, an `ACCESS_ALLOWED_ACE` and a `SID`, and maps
  POSIX ACLs to and from them, with every access-mask constant asserted against
  `mingw-w64`'s `winnt.h`.  What this particular test does *not* exercise is that mapping --
  which is why it is called the ACL *blob* rather than the cross-platform pair, and why the
  pair has its own section and its own round trip.

## Windows security descriptors, and the ACL mapping

`f2fs-core::ntsec` encodes and decodes a `SECURITY_DESCRIPTOR_RELATIVE`, an `ACL`, an
`ACCESS_ALLOWED_ACE` and a `SID`, and maps POSIX ACLs to and from them.  The layouts and
constants are from `mingw-w64`'s `winnt.h`, and every access-mask constant is **asserted
against that header** when the module is written rather than remembered: `FILE_READ_DATA`,
`FILE_WRITE_DATA`, `FILE_APPEND_DATA`, `FILE_READ_EA`, `FILE_WRITE_EA`, `FILE_EXECUTE`,
`FILE_READ_ATTRIBUTES`, `FILE_WRITE_ATTRIBUTES`, `SYNCHRONIZE`,
`ACCESS_ALLOWED_ACE_TYPE`, `SECURITY_DESCRIPTOR_REVISION`, `SE_DACL_PRESENT` and
`SE_SELF_RELATIVE`.

Verified by unit test, and nothing here has been near a Windows kernel:

* a SID's bytes: revision, subauthority count, a **big-endian** `IdentifierAuthority`, then
  little-endian subauthorities.  `S-1-5-32-544` and `S-1-22-1-1000` are pinned exactly;
* a descriptor's offsets are **relative to its own start** and four-byte aligned, so a member
  moves when an earlier one grows -- which a fixed layout would get wrong;
* the mapping property the design asks for: `acl -> SD -> acl` returns the same ACL when the
  mask is exactly the union of the grants, and preserves **effective rights** when it is
  wider.  The asymmetry is real and deliberate: an SD records grants, so a mask's spare bits
  are not recoverable, and the returned mask is the union of what was granted;
* two things are **refused rather than approximated**: a `DENY` ACE (no POSIX ACL can express
  it, and folding it into a grant changes who is denied -- a privilege escalation), and a
  named user or group whose id *is* the owner or group (one SID cannot carry both meanings,
  so the inverse could not tell them apart).

One bug is worth recording because of how it was found.  `struct _ACL` is
`BYTE AclRevision; BYTE Sbz1; WORD AclSize; WORD AceCount; WORD Sbz2` -- **eight** bytes, with
the two leading *bytes* sharing a word.  Writing the revision and `Sbz1` as two separate `u16`s
pushed every later field two bytes along, so the reader took `AclSize` for `AceCount` and the
descriptor failed to parse.  The header was found by printing the encoded bytes through a
deliberate assertion failure and parsing them by hand; nothing in the type system or the tests
said which side was wrong.

**Not verified**: the driver side.  A real `IRP_MJ_SET_SECURITY`/`IRP_MJ_QUERY_SECURITY` needs a
Windows host, and `f2fs-nt` does not implement them; the `ntsec` codec is therefore the
platform-neutral half only.  This is also the piece the objective's "ACLs round trip both ways"
still wants that the ACL *blob* verification cannot give.

## The NT layer: what is verified, and what is only compiled

The driver's device logic is deliberately split so that the part that must be right is
testable on any host.  A filesystem driver is handed a **region** of a device, and
`f2fs-nt::volume::VolumeWindow` translates a block number inside the volume to the block the
device understands, refusing one that falls outside *before* calling the device.  That is
ordinary Rust, it compiles on Linux, and `cargo test -p f2fs-nt` runs it: the window reports
its own length rather than the device's, block 0 of a window at block 10 *is* block 10 of the
device, a write lands at the same translated block, block 12 is untouched by a write to the
window, and a block past the end is refused with `STATUS_INVALID_PARAMETER` without the device
ever being asked.  A window over a read-only device refuses writes itself, because it
overrides the trait's default.

The other testable half is the **status mapping**.  `ntstatus_for` turns a core error into an
`NTSTATUS`, and two rules there are places a driver silently gets it wrong: a failure that
came from the *device* already carries its own status, so it is passed through (recognised by
the severity bits, `11`, which no other convention this field might hold shares) rather than
flattened to `IO_DEVICE_ERROR`; and an unsupported *feature* means the volume is not ours to
mount (`STATUS_UNRECOGNIZED_VOLUME`) while an unsupported *operation* on a mounted volume is
`STATUS_NOT_IMPLEMENTED`.

The status values themselves are now pinned by test against `mingw-w64`'s `ntstatus.h`, and
**one was wrong**: `STATUS_NAME_TOO_LONG` was `0xC0000108`, and is `0xC0000106`.  That is a
value a driver would have returned to the I/O manager for a name that is too long, and it
would have been read as a different error entirely.

To make that halves testable the constants had to move: they were in `ffi`, which is
`#[cfg(windows)]`, so the platform-neutral code could not see them and the constants were
only compiled -- and therefore only checked -- on one host.  They now live in
`f2fs-nt::status`, which `ffi` re-exports so the kernel-facing code still reads
`ffi::STATUS_*`.

**What the IRP layer is, now that it exists.**  This paragraph used to say the plumbing did
not exist -- "nothing here issues an `IRP_MJ_READ`, waits on a `KEVENT`, or handles
`IRP_MN_VERIFY_VOLUME`" -- and that, when it did, it would be compile-verified only.  All
three parts of that are now wrong:

* **The handlers exist and are tested on this host.**  `majors.rs` holds the dispatch table
  and each entry's state, and `dispatch.rs` holds the handlers; `cargo test -p f2fs-nt`
  exercises them at the ops layer, which is why the suite is 95 tests rather than a compile
  check.
* **A real NT-family kernel has run it.**  `vm-evidence.md` records the driver loading and
  registering, a volume being offered and mounted (`IRP_MN_MOUNT_VOLUME` returning
  `STATUS_SUCCESS` after nineteen block reads at the on-disk offsets), `dir D:\` listing the
  root, and a file opened *and read* through the driver until the console printed its
  contents.
* **Both images link.**  x86-64 through the gate; i386 through `scripts/build-driver.sh` --
  765021 bytes, `machine=0x14c`, `PE32+=False`, `subsystem=1`, 17 `ntoskrnl` imports, and
  `DRIVER IMAGE OK` from `scripts/check-driver-image.py`.  The i386 image is not a gate step
  because it needs nightly and `-Z build-std` (the prebuilt `core` carries `panic=unwind` and
  the unwinder lives in a user-mode DLL), so it is built and checked by that script.

What is still unverified is narrower and can be named: **a write recorded through the driver
surviving a remount** -- `vm-evidence.md` covers reads and a mount, not durability -- and
everything above was measured on **ReactOS**, not on Windows, which remains a host this
environment does not have.  "It works on an NT-family kernel" is the honest claim; "it works
on Windows" is not.

## A weak oracle proves consistency, not correctness

The inline xattr write was refused for two rounds because it produced a volume `fsck.f2fs`
rejected, reporting

```
[FSCK] SIT valid block bitmap checking                [Fail]
[FSCK] valid_block_count matching with CP             [Fail] [0x3]
```

which reads like a summary-accounting bug and is not one.  `rewrite_inode` frees the inode's
*previous* node block, and it asked the **device** for that address -- while a create earlier in
the same session had only *buffered* the new one.  The lookup therefore answered with the old
state, found nothing to free, and left the block the create had just written live with nothing
pointing at it: one block, exactly the `[0x3]`.

What makes this worth recording is how it was missed.  A unit test was written comparing the
SIT's block total against the checkpoint's, and it **passed**:

```rust
assert_eq!(sit.valid_blocks(), ck.raw.valid_block_count);
```

Both numbers were wrong together -- the SIT bit was set and the checkpoint counted it -- so the
comparison the corrupt volume satisfied easily.  **Comparing a system with itself proves
consistency, never correctness**, and this project has the reference tools precisely so that it
never has to rest on that.  The reference tool disagreed, and bisecting the oracle test at the
*create* (fsck clean) versus the *write* (fsck not clean) located it in one step.

The fix is `Writer::session_nat_entry`, which prefers a buffered NAT entry to the device's, for
the same reason `read_inode` has consulted `pending_nat` since an earlier round.  Three other
direct lookups in the write path are routed through it too, because "create a file, then modify
it" is an ordinary sequence and each had the same shape.

## The indirect levels, and how far a file can now reach

F2FS's address space is a fixed five-level mapping, and `f2fs-core::data::node_path` is the
planner for it -- the same function the *reader* navigates with.  The reference image carries a
fixture at each boundary, which is what makes the layout checkable rather than inferred:

| file | blocks | where it lands |
| --- | --- | --- |
| `lvl0_max.bin` | 923 | the inode's own addresses |
| `lvl1_first.bin` | 924 | the first `i_nid` entry, `NODE_DIR1_BLOCK` |
| `lvl1_second.bin` | 1942 | the second, `NODE_DIR2_BLOCK` |
| `lvl2_first.bin` | 2960 | one past both -- the first `NODE_IND1_BLOCK` block |

Writing the indirect levels was done against that table:
`fsck_f2fs_and_dump_f2fs_accept_a_double_indirect_file` writes a 2960-block file onto a real
image and requires `fsck.f2fs` repair-free, with `dump.f2fs` decoding the same shape the
reference uses --

```
i_nid[0]  [0x       6 : 6]   the first single-indirect node
i_nid[1]  [0x       7 : 7]   the second
i_nid[2]  [0x       4 : 4]   the double-indirect node
i_nid[3]  [0x       0 : 0]
i_nid[4]  [0x       0 : 0]
[FSCK] Unreachable nat entries   [Ok..] [0x0]
```

-- and the whole file read back out of the image byte for byte.  `fsck` recomputes `i_blocks`
from the tree and walks every node, so a wrong double-indirect layout cannot pass it, and a
reserved node id that was never written would appear as an unreachable NAT entry.

The reachable size is now `923 + 2x1018 + 1018x1018` blocks, or about **3.96 GiB**, up from
about 7.9 MiB.  A third level -- `NODE_DIND_BLOCK` and beyond, which F2FS supports -- is still
**refused** with a clear error rather than approximated, and that refusal is the next boundary:
a file of 4 GiB or more.


## The IRP layer, and why the Windows check runs in release

`f2fs-nt::io::IrpBlockDevice` issues `IRP_MJ_READ`, `IRP_MJ_WRITE` and `IRP_MJ_FLUSH_BUFFERS`
to the disk device the volume lives on, and **nothing in this environment can run it**: it is
compile-verified against `x86_64-pc-windows-msvc` and no further.  Three things in it are the
kind that are invisible in a type signature and are therefore written down in the module:

* a blocking wait is only legal at `PASSIVE_LEVEL`; waiting above it faults rather than fails,
  so `KeGetCurrentIrql` is checked first and the request is refused with a status instead;
* who frees the IRP depends on the return value -- `STATUS_PENDING` means the completing driver
  owns it, anything else means this code does -- and freeing it twice, or not at all, is the
  classic driver defect;
* a short transfer is a failure, so the device's byte count is compared with the requested
  length rather than trusted.

The block-to-byte conversion it depends on *is* tested on Linux
(`volume::byte_offset`), including the overflow case: a volume claiming more than 8 EiB would
otherwise wrap into a **negative** offset, which the device layer reads as a request before the
start of the disk, and that is a wrong read or a corrupted volume rather than an error.

**The Windows check is `cargo check --release --target x86_64-pc-windows-msvc`; the same
command without `--release` fails, and has always failed**, with *unwinding panics are not
supported without std*.  That is not a workaround: `Cargo.toml` sets
`[profile.release] panic = "abort"`, and abort-on-panic is what kernel-mode code **requires** --
a driver cannot unwind through kernel frames.  The debug profile cannot express that, so the
release profile is the only one in which a driver-shaped crate is even meaningful.  Worth
knowing before someone "fixes" the debug build.


## The information classes, and two ways their sizes lie

`f2fs-nt::info` carries the `FILE_*_INFORMATION` classes a driver is asked for -- the buffers
behind `IRP_MJ_QUERY_INFORMATION`, `IRP_MJ_SET_INFORMATION`, `IRP_MJ_QUERY_VOLUME_INFORMATION`
and `IRP_MJ_DIRECTORY_CONTROL`.  The layouts are `winternl.h`'s, and the code is
**platform-neutral and tested on Linux**, because these are bytes rather than system calls.

Two things about them bite, and both are places a hand-written driver is wrong:

* **the sizes are not the sum of the fields.**  `StandardInformation` is 8 + 8 + 4 + 1 + 1 = 22
  bytes of fields and **24** on the wire; `BasicInformation` is 36 and **40**.  A driver that
  reports `Information` as 22 hands the caller a buffer whose tail it never wrote, and one that
  writes 24 into a 22-byte buffer overruns it.  Nothing about either is visible in the field
  list;
* **a variable member does not always begin at the end of the previous field.**
  `FS_VOLUME_INFORMATION`'s `VolumeLabel` begins at **18** rather than 17, because a `WCHAR`
  is two-byte aligned; `BOTH_DIR_INFORMATION`'s `FileName` begins at **94**, after a fixed
  twelve-`WCHAR` short name and a pad; and `NAME_INFORMATION`'s begins at **4** with *no* pad,
  because the `ULONG` before it is already aligned.

Each class therefore exists twice: as a `#[repr(C)]` struct, so the compiler computes the size
and the alignment from the fields, and as an explicit encoder, so the bytes are produced
without `unsafe` and can be checked on any host.
`every_fixed_class_encodes_to_the_size_the_compiler_computes` asserts the two agree for all
twelve fixed-size classes -- reorder a field and one of the two disagrees -- and
`a_directory_record_puts_its_name_at_ninety_four` pins every offset of the intricate one.

Two mistakes of my own are the reason to write this down.  A `macro_rules!` shortcut encoded
one field of a two-field structure, so `FS_DEVICE_INFORMATION` would have emitted four bytes
for an eight-byte class; the struct/encoder cross-check is what caught it.  And the *test* then
placed `BOTH_DIR_INFORMATION`'s `EndOfFile` a quadword too far -- the encoder was right and my
arithmetic was not -- which is the same failure as an earlier round's mis-counted blob offset.

What is **not** done: nothing yet fills these from a real inode.  The classes are the buffers;
the dispatch that populates them is still `Scaffold`, as `majors.rs` reports.

## Running the suite

Two environment facts cost real time and are written down here because they are not guessable
from a failure message:

* **`CARGO_INCREMENTAL=0` is required.**  Without it, `cargo test -p f2fs-core` intermittently
  aborts in rustc -- *the compiler unexpectedly panicked. This is a bug*, with
  `-C incremental=` in the flags -- and the abort is reported as a compile failure, not as the
  flaky ICE it is.  It cost three tool calls to notice that the only difference from a passing
  run was the variable;
* **`-j 2`**, because the linker has segfaulted on this box under memory pressure with the
  default job count;
* **a build directory written while the filesystem was full can hold corrupt artifacts, and the
  failure looks like a code error.**  `cargo build --target i686-pc-windows-gnu` failed to link with
  undefined references to symbols whose names were visibly damaged -- `dyiNg_next`, and a v0-mangled
  `_RNvMs_NtCs(nDpwxwt2XF_...` with a `(` where a crate disambiguator belongs.  Neither is a name rustc
  can emit.  A rebuild in a **fresh** `CARGO_TARGET_DIR` linked and produced the expected DLL.  The tell
  is a mangled symbol containing a character outside `[A-Za-z0-9_]`; the remedy is a clean target
  directory, not a code change.
* **a full disk makes the differential harness look like a driver bug.**  When `/` filled on
  2026-10-28 the gate failed with `truncate - CORRUPT-FAILED` and `clean CHANGED  repairing a clean
  volume broke or unsettled it`, because `cp` of the base image had failed with `No space left on
  device` and the harness then corrupted and checked a partial file.  Nothing was wrong with the
  code: freeing 36 GB and re-running gave `8 case(s): 0 disagreement(s)`.  The tell is `cp:` in the
  harness's own output -- read it before believing a red gate.
* **one observed flake, recorded rather than buried.**  On 2026-10-28 the gate failed once on
  `f2fs-install`'s `a_payload_larger_than_the_direct_nodes_survives_the_install`, at the final
  `assert_eq!(got, big, "the payload must survive the round trip byte for byte")` -- the *count* that
  `populate` reported was right and the *content* was not.  It happened while two QEMU guests were
  running on the same machine with 34 GB of page cache in use, and it has not recurred in five
  consecutive runs of that crate on an otherwise idle box, nor when the gate was re-run.  **No cause is
  established**, and the two things that would matter are already ruled out: each test in that crate
  uses a scratch directory with its own prefix (`f2fs-install-<test>-<pid>`), so they do not collide,
  and there is no `Vec::set_len` anywhere in `f2fs-install` or `f2fs-core`, so it is not the
  uninitialised-memory pattern it first looked like.  If it recurs, the payload is `i % 251` and the
  reader is the same one the oracle tests use, so a failing `got` against `big` is worth diffing at the
  first differing offset.

The Windows check is `cargo check --release --target x86_64-pc-windows-msvc`; without
`--release` it fails on a crate that cannot unwind, which is correct (see its own section).



## The directory-record chain

`f2fs-nt::dirquery` builds the `FILE_BOTH_DIR_INFORMATION` chain that `IRP_MN_QUERY_DIRECTORY`
returns -- the most bug-prone part of a filesystem driver, and the least forgiving, because a
caller hands over a buffer of a size it chose and walks the result until a record says there
are no more.  A wrong chain does not produce an error; it produces a loop, or a name that runs
past the end of the buffer.  Four rules, all from the structure's own layout:

* each record carries its length in `NextEntryOffset`, **in bytes**, and the last one a caller
  sees carries **zero** -- that zero is the only terminator;
* each record begins **eight-byte aligned**, because it contains `LARGE_INTEGER`s, so its length
  is padded up to that boundary;
* the padding is **written**, not inherited: the caller may hand back a buffer it has used
  before, and the padding is inside the record;
* `FileNameLength` is in **bytes**, the same trap `VolumeLabelLength` sets.

The convention for a buffer that fills is this driver's, and it is stated as such: write as many
whole records as fit, make the last written one terminate the chain, and return success; return
`STATUS_BUFFER_OVERFLOW` only when not even one record fitted, having written nothing at all.

`the_directory_records_match_the_reference_directory` runs it over the fixture's `many`
directory: 603 dentries become 603 records, the chain is walked exactly as a caller walks it,
every record is reached, and every name survives the UTF-16 conversion and the layout.

**A status being grounded found a real bug.**  `STATUS_BUFFER_OVERFLOW` is `0x80000005`, whose
severity bits are `10` -- a *warning* -- while the pass-through in `volume` tested for `11`, the
error severity, and so would have rewritten every warning status from a device as
`IO_DEVICE_ERROR`.  The values are in the header; my test of them was not.

Three times while writing the test my *expectation* of the fixture was wrong and the code was
right: the last filename, the number of numbered files, and the total count.  The assertions now
count against the source that produced the records rather than against a remembered number.
**A fixture is the oracle; a recollection about it is not.**


## The query buffer protocol

`f2fs-nt::serve` turns the structures of [`crate::info`] into the two things a completed
`IRP_MJ_QUERY_INFORMATION` carries: an `NTSTATUS` and an `IO_STATUS_BLOCK::Information`.  The
facts arrive as a value rather than being fetched from `f2fs-core`, which is the same division
as the device layer's -- what can be tested on this host is separated from what cannot.

**The protocol is not uniform, and that is the module's whole point.**  For every fixed-size
class a short buffer is *all or nothing*: nothing is written, the completion is
`STATUS_BUFFER_OVERFLOW`, and `Information` carries the size the caller needs so it can retry
with one exactly big enough.  `FILE_NAME_INFORMATION` is the exception -- it is variable-length,
so a short buffer gets as much of the name as fits, **truncated on a character boundary**, with
the same warning status and `Information` counting only what was written.  Applying either rule
to the other case is unrecoverable for a caller: it either refuses a listing it could have partly
served, or hands back a name whose length word describes more bytes than were written.

The boundary is a character, not a byte: a 31-byte buffer holds thirteen characters and leaves
its last byte alone, because a UTF-16 unit needs two.

**What is verified, and what is asserted.**  The structure layouts and the status *values* are
pinned to `winternl.h` and `ntstatus.h` and tested.  The *conventions* above -- which class
truncates, what `Information` means in each case -- are this driver's reading of NT's protocol
and are documented rather than measured; there is no reference implementation of it in this
environment to check against.  The unit tests cover every branch of the implementation, which is
not the same as covering every branch of NT.

Five times while writing those tests my expectation was wrong and the implementation was right:
a five-byte buffer "holding one character" when a character needs two, a byte indexed one past a
buffer sized exactly to its answer, a ten-character expectation kept after the buffer was
enlarged to hold thirteen, and two more of the same in the fixture cross-check beside it.  Every
one was arithmetic I had done in my head rather than in the test.  The tests now compute what
they assert.


## The volume-information classes, and a refusal

`f2fs-nt::serve::serve_volume` fills `FILE_FS_SIZE_INFORMATION`, `FILE_FS_VOLUME_INFORMATION`,
`FILE_FS_ATTRIBUTE_INFORMATION` and `FILE_FS_DEVICE_INFORMATION` from a `VolumeFacts`, which the
driver assembles.  Every volume class is treated as all or nothing, the variable label and name
included: a caller that receives half a volume label cannot tell how much of it it has.

`the_volume_facts_come_from_the_reference_superblock` builds those facts from the fixture image
and insists on two things that are exact rather than plausible:

* the **label** is `f2fsnt`, read out of the superblock's `volume_name` as UTF-16 -- the fixture
  was formatted with `-l f2fsnt`, so a wrong offset or byte order shows;
* `total_allocation_units * 4096` **is the image's size**, because the volume's unit is a
  4096-byte block and `BytesPerSector * SectorsPerAllocationUnit` says so.  This is an identity,
  not an estimate.

`AvailableAllocationUnits` is only a bound -- free segments are whole, and a partly used one is
neither free nor full -- so the test asserts the bound, the whole-segment alignment and the
positivity rather than a number.

**The attribute word is reasoned, not copied.**  `FILE_CASE_SENSITIVE_SEARCH` and
`FILE_CASE_PRESERVED_NAMES` are F2FS's, and `FILE_SUPPORTS_EXTENDED_ATTRIBUTES` is claimed
because this project writes and verifies xattrs.  `FILE_NAMED_STREAMS` and `FILE_PERSISTENT_ACLS`
are **deliberately absent**, for two different reasons that are worth keeping apart:

* alternate data streams are not mapped on disk at all -- there is nothing to advertise;
* `FILE_PERSISTENT_ACLS` is absent even though the security-descriptor handlers **do** exist
  now.  They call `SeAccessCheck` for the mask a request names, but `IRP_MJ_CREATE`, `READ`,
  `WRITE` and the query majors consult no descriptor, so the flag's promise -- that a file
  system *enforces* security on files -- would be false for every open that is not a
  security request.  The paragraph here used to justify the absence with "the
  security-descriptor handlers do not exist", which was true once and is now the weaker
  reason of the two.

An attribute word is how an application discovers what a volume can do, so claiming a
capability that is not there is worse than claiming none -- and `majors.rs` asserts the ACL
flag is clear *and* pins the whole word to `0x0080_0003`, so neither absence can be undone
by editing a comment.

## What is refused, and why

**This section used to say the handlers were "not written",** because reading
`FileInformationClass` and the caller's buffer needed the `IRP` and `IO_STACK_LOCATION`
layouts and "mingw's DDK headers -- `ddk/wdm.h`, `ddk/ntddk.h`, `ddk/ntifs.h` -- are not
reachable from this environment (all three answer 404)".  That was true, and then the
headers were found: mingw-w64 installs its WDK-compatible copies at
`/usr/i686-w64-mingw32/include/ddk/ntddk.h` (and the x86_64 equivalent), symlinks into
`/usr/share/mingw-w64/include/ddk/`, which is not the `ddk/` under a ReactOS checkout that
the 404s came from.

With them, `irp.rs` holds `IRP` and `IO_STACK_LOCATION` as byte arrays whose sizes,
alignments and field offsets were **printed by mingw-w64's compiler** rather than
remembered, and a test asserts every number -- the headers align individual members, so
`QueryFile.FileInformationClass` sits at 16 and not 12, and Rust aligns a whole structure
rather than a member.  The handlers on top of them are written, exercised at the ops layer
by `cargo test -p f2fs-nt`, and have run on ReactOS (`docs/vm-evidence.md`).

The refusal that *does* still stand is narrower: a constant the headers do not ground does
not go into the code.  `FILE_DEVICE_DISK` was the example here, and it is now grounded --
`status::FILE_DEVICE_DISK` is 7 and `FILE_DEVICE_DISK_FILE_SYSTEM` is 8, both asserted
against the header, and the control device must be created with the *file-system* type
because that is the list `IoRegisterFileSystem` inserts into.  A driver that creates its
control device with the wrong type is never offered a volume, and nothing about the
compile would say so.

### The security layout, re-confirmed by the compiler rather than by reasoning

`IRP_MJ_QUERY_SECURITY` / `SET_SECURITY` hand the kernel an address, so three numbers decide
whether that is a security check or memory corruption: `sizeof(SECURITY_SUBJECT_CONTEXT)`
(32 on x86-64, 16 on i386), `offsetof(IRP, RequestorMode)` (64 / 32), and the offsets of
`Parameters.QuerySecurity.Length` and `Parameters.SetSecurity.SecurityDescriptor` (336 / 16
and 338 / 8).

The sizes can be checked without a Windows host, because the structure is in mingw's copy of
the header (`/usr/share/mingw-w64/include/ddk/wdm.h:2161`).  The expected value has to be per
target -- a single file asserting both 16 and 32 cannot compile on either, which is the kind of
"obvious" snippet that fails the first time it is actually run:

```sh
for t in i686 x86_64; do
  esc=$([ "$t" = i686 ] && echo 16 || echo 32)      # sizeof(SECURITY_SUBJECT_CONTEXT)
  rmo=$([ "$t" = i686 ] && echo 32 || echo 64)      # offsetof(IRP, RequestorMode)
  cat > /var/tmp/sec-layout.c <<EOF
#include <ntddk.h>
char subject_context_size[sizeof(SECURITY_SUBJECT_CONTEXT) == $esc ? 1 : -1];
char requestor_mode_offset[offsetof(IRP, RequestorMode) == $rmo ? 1 : -1];
EOF
  ${t}-w64-mingw32-gcc -I/usr/${t}-w64-mingw32/include/ddk -c /var/tmp/sec-layout.c -o /dev/null \
    && echo "$t: both hold"
done
```

Run on 2026-10-27, both targets compile: the constants are confirmed by the compiler rather
than by reading the layout.  This is a *re-confirmation* rather than a discovery -- `irp.rs`
already derived the offsets by printing them -- but it is the difference between "measured
once, in a transcript" and "asserted by a compiler anyone can re-run", and the second is what a
constant guarding a kernel call should have.

The two `Parameters` offsets are **not** re-confirmed by this trick: they are inside anonymous
unions that do not carry a portable `offsetof` path, which is exactly why `irp.rs` stores the
stack location as bytes and indexes it.  So those stay measured-once, and that is said here
rather than left to look uniform with the others.


## Closing audit

The objective, clause by clause, with the evidence for each.  "Verified" means a test in this
file's register runs it against `mkfs.f2fs`, `sload.f2fs`, `dump.f2fs` or `fsck.f2fs`; a boundary
means exactly what it says.

| the objective says | evidence | status |
| --- | --- | --- |
| a platform-independent core: superblock, checkpoint, NAT, SIT, SSA, node, inode, dentry, data | 24 modules in `f2fs-core`, `no_std` + `alloc`, zero dependencies, `forbid(unsafe_code)` | **done** |
| ... its read path | every superblock and checkpoint field, and every path, type, size, symlink target and byte of the fixture tree, agree with `dump.f2fs` | **done** |
| ... its write path | format, create, mkdir, unlink, rmdir, rename across directories, truncate, xattrs, ACLs -- each one leaves a volume `fsck.f2fs` accepts without repair, and `dump.f2fs` decodes the result | **done** |
| ... file data | the single- and double-indirect trees, to about 3.96 GiB, checked by `dump.f2fs` reading the same `i_nid` shape the reference uses | **done** |
| NT integration: a WinFsp user-mode or NT kernel driver | a kernel driver that on ReactOS loads, registers, mounts a real image, enumerates (`dir`, `FindFirstFile`, patterns), reads and writes files whose bytes the host confirms, deletes, seeks and reports free space (`docs/vm-evidence.md`), with 13 of 17 documented majors `Implemented` and 15 handlers installed | **done as a driver on ReactOS, with two gaps named in `STATUS.md`: no exception frame around two caller-supplied pointers, and Windows itself has never run it** |
| verified against real `mkfs.f2fs`/`sload.f2fs` images with `dump.f2fs` + `fsck.f2fs` as ground truth | `oracle/build-image.sh` runs all four; the oracle suite compares against them (37 tests today -- `cargo test --test oracle` prints the live count, and this line said 29 for long enough that it was measuring nothing); they SKIP rather than pass when the images are absent | **done** |

What is not done, in one place:

* **the handlers are not all of them.**  This list used to say *every* `IRP_MJ_*` handler was
  missing, that `majors.rs` reported zero `Implemented`, and that `IRP_MN_VERIFY_VOLUME` was
  unreachable because the DDK headers could not be found.  All three were wrong by the time they
  were read: the headers are in mingw-w64 (`/usr/share/mingw-w64/include/ddk/`), `irp.rs` holds the
  layouts as measured byte arrays with a test per field, and `majors.rs` documents 17 majors with
  13 `Implemented`, 2 `Delegating` and 2 `Scaffold`.  What is genuinely missing is smaller and is
  named where it belongs: enforcement of a security descriptor on the data path (which is why
  `FILE_PERSISTENT_ACLS` is not advertised), and the two guest-side defects recorded in `STATUS.md`
  -- a read that returns the wrong bytes and a directory buffer ReactOS asserts on;
* **roll-forward recovery**: an in-place dentry whose node id the surviving checkpoint no longer
  maps is not reconciled;
* **a third level of indirect nodes**, refused with a clear error rather than approximated, which
  puts the ceiling at 4 GiB.  It is not verified here for a reason worth stating: reaching it
  requires a file larger than the whole test image, so the test would not be able to exercise it
  either;
* **nothing has run on Windows.**  It has run on ReactOS, which is an NT-family kernel and not
  Windows, and the x86-64 image is also compile-verified and linked in release for the Microsoft
  ABI -- the only meaningful profile for a driver, since it is abort-on-panic as kernel code must
  be.  A kernel nobody here can boot is not a passing test, whatever the linker says.


## Adding a claim

State the test, name the tool that adjudicates it, and — if that tool cannot run
here — say which host could run it. A capability with no test belongs in the boundary
list above, not in a commit message.

## A volume's identity

`FormatOptions::default()` leaves `uuid` as sixteen zero bytes, and `format` writes exactly what it
is given.  The CLI does not have this problem: `f2format` generates a version-4 UUID from
`/dev/urandom` (or a time-derived one if that fails), and says so in its own documentation.

A **library** caller that formats without setting the field gets a volume with no identity, which
matters because `IRP_MN_VERIFY_VOLUME` compares precisely that: a media change puts a different
volume behind the same device object, and the UUID is how a filesystem notices.  This was found
while testing the comparison -- two in-memory volumes formatted with `FormatOptions::default()`
compared *equal*, and the assertion that they should differ is what failed.

The lesson is the project's usual one in a new place: the two-volumes-differ assertion was the only
thing checking it, and it was written to test `verify` rather than the formatter.  The comparison
itself is tested with explicit distinct UUIDs, since that is what `verify` is responsible for.
