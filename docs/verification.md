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
* **ACLs are not implemented.** The representation is specified in
  `nt-integration.md` §6.3 (POSIX ACL blob ↔ NT security descriptor), but no code
  decodes or synthesises one.
* **xattr *writing* is unverified.** `setfattr`/`getfattr` are not installed, so only
  the read path agrees with `dump.f2fs`.
* **Sparse files cannot be created**; holes are only read tolerantly.
* **The initial free-nid scan is not reproduced** (`nat.rs`), which bounds how
  quickly the writer finds a free node id after a volume is heavily used.
* **`f2format --features`** can write `extra_attr` and nothing else; every other
  feature is refused by name, because claiming a feature the writer does not honour
  produces a volume that is wrong from birth.

## Extended attributes: what is measured, and what is not

**Writing them is not implemented.**  A second attempt got further than the first and
explained its failure, and the explanation is worth recording because it is the *opposite*
of the obvious design:

* **which place a stream lives in is decided by `INLINE_XATTR`, and the files this writer
  creates set it.**  `create_inline_file` mirrors `sload.f2fs` and sets
  `i_inline = INLINE_DATA | INLINE_DOTS | INLINE_XATTR`, so every reader -- this one and
  `dump.f2fs` alike -- looks in the inode body's inline area and *never* at an xattr node.
  A node-based attempt therefore looked correct, allocated a node, and was unfindable;
  `dump.f2fs -i` printed `i_xattr_nid` and no attribute at all;
* the inline area is `i_addr[DEF_ADDRS_PER_INODE - inline_xattr_addrs..]` in the node body,
  i.e. byte 3852 with the default 50 addresses -- which is why `addrs_per_inode` excludes
  it;
* `F2fsInode::inline_xattr_addrs()` is the **raw on-disk field and is zero** unless the
  volume has `FLEXIBLE_INLINE_XATTR`; the resolved value is on `InodeLayout`, whose own doc
  comment says so.  Reading it raw gave a zero-byte area and a refusal to write anything.
  The *reader* already used the resolved offset, which is why only the writer was wrong.

What remained, and is the next step: with the inline path in place a first `set_xattr`
works and reads back, but a **second session's** `set_xattr` does not see what the first
wrote -- it produced a stream containing only the new attribute, while the same reader
outside the writer saw the old one.  So the bug is inside `set_xattr`'s own "read the
existing stream" step, not in the write path, and that is a narrow place to look.



Reading them is oracle-verified (`xattrs_agree_with_dump_f2fs`).  **Writing** them is not
implemented, and an attempt to add it was reverted rather than shipped unverified.  What
that attempt did establish, by reading a real xattr node out of
`oracle/img/f2fs-xattr.img`, is worth recording because three of these contradict what the
code around them suggests:

* the footer's `flag` carries the marker in its **high bits**:
  `flag >> OFFSET_BIT_SHIFT == XATTR_NODE_OFFSET`, whose value is **524287**, not the 8191
  the low-bit reading gives.  A real node has `flag = 0xFFFFFFF8`;
* the xattr node's **NAT entry names the owning inode** (`nat.ino = 3` for the fixture's
  root), exactly as a direct node's does -- `fsck_chk_xattr_blk` passing `F2FS_FT_XATTR` to
  `sanity_check_nid` does *not* mean the entry holds that type;
* the header is **24** bytes (`h_magic`, `h_refcount`, and `h_reserved[4]`), the entry
  header is 4, and the stride is `align4(4 + name + value)` with a zero entry terminating;
* the node **counts in `i_blocks`**, because `fsck_chk_xattr_blk` increments the count it
  later compares against the tree.

And one methodology trap, hit three times in this project's later rounds: `fsck.f2fs`
**repairs in place**, and a failure at `fsck_chk_xattr_blk` zeroes `i_xattr_nid`.  Two
comparisons of "my node" against the fixture's were therefore readings of the *repaired*
image, showing nothing.  Preserve a copy before running fsck, or measure a different one.

## Adding a claim

State the test, name the tool that adjudicates it, and — if that tool cannot run
here — say which host could run it. A capability with no test belongs in the boundary
list above, not in a commit message.
