/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * A read-only F2FS reader for boot-stage code (FreeLoader).
 *
 * Portable C99 with no libc beyond <stdint.h>/<string.h>: the bootloader provides
 * `f2fs_dev_read(device, byte_offset, buffer, length)` and the reader does everything else.  All
 * offsets below are the on-disk ones and are checked against the Rust core's `layout.rs`, which is
 * oracle-tested against `mkfs.f2fs`/`sload.f2fs` images -- this file must not invent a layout.
 */
#ifndef F2FS_BOOT_H
#define F2FS_BOOT_H

#include <stdint.h>
#include <stddef.h>

#define F2FS_BLK			4096u
#define F2FS_SUPER_OFFSET		1024u
#define F2FS_MAGIC			0xF2F52010u
#define F2FS_MAX_ACTIVE_LOGS		16
#define F2FS_NAT_ENTRY_SIZE		9u
#define F2FS_NAT_ENTRY_PER_BLOCK	(F2FS_BLK / F2FS_NAT_ENTRY_SIZE)
#define F2FS_SUM_JOURNAL_OFF		3549u   /* SUM_ENTRIES_SIZE */
#define F2FS_SUM_JOURNAL_SIZE		542u
#define F2FS_DEF_ADDRS_PER_INODE	923u
#define F2FS_ADDRS_PER_BLOCK		1018u
#define F2FS_NAME_LEN			255u
#define F2FS_MAX_PATH			260u
#define F2FS_MAX_NODE_CACHE		8

/* Checksum range: the checkpoint's own `checksum_offset` is read from the structure. */
struct f2fs_volume {
	uint32_t device;
	uint32_t log_blocks_per_seg;
	uint32_t blocks_per_seg;
	uint32_t cp_blkaddr;
	uint32_t nat_blkaddr;
	uint32_t main_blkaddr;
	uint32_t root_ino;
	uint32_t segment_count_nat;
	uint32_t sit_bitmap_bytesize;
	uint32_t nat_bitmap_bytesize;
	uint64_t block_count;
	uint64_t checkpoint_ver;

	/* The NAT bitmap lives inside the checkpoint pack, and the pack moves, so copy what we need. */
	uint8_t nat_bitmap[64];

	/* Replayed NAT journal entries, exactly as the checkpoint carried them. */
	struct {
		uint32_t nid;
		uint8_t version;
		uint32_t ino;
		uint32_t block_addr;
	} nat_journal[8];
	uint32_t nat_journal_count;
};

struct f2fs_inode {
	uint32_t ino;
	uint64_t size;
	uint32_t mode;
	uint8_t inline_data;		/* content lives in the inode block */
	uint8_t inline_dentry;		/* directory entries live in the inode block */
	uint8_t node[F2FS_BLK];		/* the inode's own block, kept for inline content */
	uint32_t addr[F2FS_DEF_ADDRS_PER_INODE];
	uint32_t nid[5];
};

/* Provided by the caller.  Returns 0 on success. */
int f2fs_dev_read(uint32_t device, uint64_t byte_offset, void *buffer, uint32_t length);

int f2fs_probe(uint32_t device, struct f2fs_volume *vol);
int f2fs_lookup(struct f2fs_volume *vol, const char *path, struct f2fs_inode *out);
int f2fs_read(struct f2fs_volume *vol, struct f2fs_inode *inode, uint64_t offset,
	      void *buffer, uint64_t length, uint64_t *read_out);

#endif
