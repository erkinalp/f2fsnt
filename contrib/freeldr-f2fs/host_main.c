/* SPDX-License-Identifier: GPL-2.0-only */
/* A host harness for the boot-stage reader: the same code, given a plain file. */
#include "f2fs_boot.h"
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <fcntl.h>

static int fd = -1;

int f2fs_dev_read(uint32_t device, uint64_t off, void *buf, uint32_t len)
{
	(void)device;
	if (fd < 0) return -1;
	if (lseek(fd, (off_t)off, SEEK_SET) == (off_t)-1) return -1;
	if (read(fd, buf, len) != (ssize_t)len) return -1;
	return 0;
}

int main(int argc, char **argv)
{
	struct f2fs_volume vol;
	struct f2fs_inode root;
	int rc;

	if (argc < 2) { fprintf(stderr, "usage: %s <image>\n", argv[0]); return 2; }
	fd = open(argv[1], O_RDONLY);
	if (fd < 0) { perror("open"); return 2; }

	rc = f2fs_probe(0, &vol);
	if (rc) { printf("probe failed: %d\n", rc); return 1; }
	printf("blocks=%llu bps=%u cp=%u nat=%u main=%u root_ino=%u ckpt_ver=%llu natj=%u\n",
	       (unsigned long long)vol.block_count, vol.blocks_per_seg, vol.cp_blkaddr,
	       vol.nat_blkaddr, vol.main_blkaddr, vol.root_ino,
	       (unsigned long long)vol.checkpoint_ver, vol.nat_journal_count);

	rc = f2fs_lookup(&vol, "/", &root);
	if (rc) { printf("root lookup: unimplemented (%d)\n", rc); return 0; }
	printf("root inode: mode=0%o size=%llu inline_data=%u inline_dentry=%u\n",
	       root.mode, (unsigned long long)root.size, root.inline_data, root.inline_dentry);
	return 0;
}
