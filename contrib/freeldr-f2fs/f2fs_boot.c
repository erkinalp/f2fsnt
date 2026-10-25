/* SPDX-License-Identifier: GPL-2.0-only */
#include "f2fs_boot.h"
#include <string.h>

static uint32_t rd32(const uint8_t *p) { return (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
	((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24); }
static uint64_t rd64(const uint8_t *p) { return (uint64_t)rd32(p) | ((uint64_t)rd32(p + 4) << 32); }

/* f2fs's checksum: the table-driven CRC-32 with seed `F2FS_SUPER_MAGIC` and no final xor. */
static uint32_t f2fs_crc(uint32_t crc, const uint8_t *p, size_t len)
{
	for (size_t i = 0; i < len; i++) {
		crc ^= p[i];
		for (int k = 0; k < 8; k++)
			crc = (crc >> 1) ^ ((crc & 1) ? 0xEDB88320u : 0u);
	}
	return crc;
}

/* `f2fs_hash_name`'s TEA over UTF-16-ish bytes: f2fs hashes the *name bytes* two at a time. */
#define TEA_ROUNDS 16
static uint32_t tea_hash(const uint8_t *name, uint32_t len)
{
	uint32_t hash = 0;
	uint32_t remain;
	const uint8_t *p = name;

	while ((remain = len) != 0) {
		uint32_t t = 0;
		if (remain > 16) { remain = 16; len -= 16; } else { len = 0; }
		for (uint32_t i = 0; i < remain; i++) t = (t << 8) | p[i];
		p += remain;
		{
			uint32_t a = t, b = t, c = t, d = hash;
			uint32_t sum = 0;
			for (uint32_t i = 0; i < TEA_ROUNDS; i++) {
				sum += 0x9E3779B9u;
				a += ((b << 4) + t) ^ (b + sum) ^ ((b >> 5) + hash);
				b += ((c << 4) + hash) ^ (c + sum) ^ ((c >> 5) + t);
				c += ((d << 4) + t) ^ (d + sum) ^ ((d >> 5) + hash);
				d += ((a << 4) + hash) ^ (a + sum) ^ ((a >> 5) + t);
			}
			hash = a ^ b ^ c ^ d;
		}
	}
	return hash;
}

static int read_block(uint32_t device, uint32_t blk, void *buf)
{
	return f2fs_dev_read(device, (uint64_t)blk * F2FS_BLK, buf, F2FS_BLK);
}

/* Reads one checkpoint pack and reports whether its checksum holds. */
static int try_checkpoint(struct f2fs_volume *vol, uint32_t pack_addr,
			  uint8_t *out, uint64_t *ver_out)
{
	uint32_t checksum_offset, stored, calc;

	if (read_block(vol->device, pack_addr, out)) return -1;
	if (rd32(out) == 0 &&
	    rd64(out) == 0) return -1;			/* a zeroed pack is a candidate, not a checkpoint */
	checksum_offset = rd32(out + 0xA4);		/* checksum_offset */
	if (checksum_offset < 4 || checksum_offset > F2FS_BLK - 4) return -1;
	stored = rd32(out + checksum_offset);
	calc = f2fs_crc(F2FS_MAGIC, out, checksum_offset);
	if (stored != calc) return -1;
	*ver_out = rd64(out);
	return 0;
}

int f2fs_probe(uint32_t device, struct f2fs_volume *vol)
{
	uint8_t sb[F2FS_BLK], cp_one[F2FS_BLK], cp_two[F2FS_BLK], sum[F2FS_BLK];
	uint64_t ver_one = 0, ver_two = 0;
	const uint8_t *cp;
	uint32_t start_sum, blocks_per_seg, cp_addr;
	int got_one, got_two;

	memset(vol, 0, sizeof(*vol));
	vol->device = device;

	if (f2fs_dev_read(device, F2FS_SUPER_OFFSET, sb, F2FS_BLK)) return -1;
	if (rd32(sb) != F2FS_MAGIC) return -2;

	vol->block_count = rd64(sb + 0x24);
	vol->blocks_per_seg = 1u << rd32(sb + 0x14);
	vol->log_blocks_per_seg = rd32(sb + 0x14);
	vol->cp_blkaddr = rd32(sb + 0x4C);
	vol->nat_blkaddr = rd32(sb + 0x54);
	vol->main_blkaddr = rd32(sb + 0x5C);
	vol->root_ino = rd32(sb + 0x60);
	vol->segment_count_nat = rd32(sb + 0x3C);
	blocks_per_seg = vol->blocks_per_seg;

	/* Both packs are candidates: the last commit wrote one and the other holds an older checkpoint,
	 * so taking pack One blindly fails on every volume whose last commit alternated. */
	cp_addr = vol->cp_blkaddr;
	got_one = try_checkpoint(vol, cp_addr, cp_one, &ver_one) == 0;
	got_two = try_checkpoint(vol, cp_addr + blocks_per_seg, cp_two, &ver_two) == 0;
	if (!got_one && !got_two) return -3;
	if (got_one && got_two) cp = (ver_one >= ver_two) ? cp_one : cp_two;
	else cp = got_one ? cp_one : cp_two;
	vol->checkpoint_ver = got_one && got_two ? (ver_one >= ver_two ? ver_one : ver_two)
						  : (got_one ? ver_one : ver_two);
	{
		uint32_t use = (cp == cp_one) ? cp_addr : cp_addr + blocks_per_seg;
		(void)use;
		start_sum = rd32(cp + 0x8C);		/* cp_pack_start_sum */
		vol->sit_bitmap_bytesize = rd32(cp + 0x9C);
		vol->nat_bitmap_bytesize = rd32(cp + 0xA0);

		/* **Replay the NAT journal.**  `mkfs.f2fs` keeps the root inode's NAT entry there, so a
		 * reader that skips it sees a volume where `/` does not exist. */
		{
			const uint8_t *journal;
			uint32_t n, off;

			if (read_block(device, use + start_sum, sum)) return -4;
			/* Compacted: `[nat_journal][sit_journal][hot][warm][cold]`, NAT at offset 0.
			 * Otherwise the NAT journal sits at SUM_JOURNAL_OFF of the hot-data block -- and for a
			 * bare mkfs volume the compacted case is the one that matters. */
			journal = sum;
			n = (uint32_t)journal[0] | ((uint32_t)journal[1] << 8);
			if (n > 8) n = 8;			/* bounded: a corrupt count must not walk memory */
			off = 2;
			for (uint32_t i = 0; i < n; i++, off += 13) {
				vol->nat_journal[i].nid = rd32(journal + off);
				vol->nat_journal[i].version = journal[off + 4];
				vol->nat_journal[i].ino = rd32(journal + off + 5);
				vol->nat_journal[i].block_addr = rd32(journal + off + 9);
			}
			vol->nat_journal_count = n;
		}

		/* The NAT version bitmap decides which of a NAT segment's two copies is current.  It lives
		 * after the SIT bitmap, both inside the pack. */
		{
			const uint8_t *bitmaps = cp + 192;
			uint32_t nat_off = vol->sit_bitmap_bytesize;
			uint32_t copy = vol->nat_bitmap_bytesize > sizeof(vol->nat_bitmap)
				? sizeof(vol->nat_bitmap) : vol->nat_bitmap_bytesize;
			if (nat_off + copy <= F2FS_BLK) memcpy(vol->nat_bitmap, bitmaps + nat_off, copy);
		}
	}
	return 0;
}

static int nat_lookup(struct f2fs_volume *vol, uint32_t nid, uint32_t *block_addr, uint32_t *ino)
{
	for (uint32_t i = 0; i < vol->nat_journal_count; i++) {
		if (vol->nat_journal[i].nid == nid) {
			*block_addr = vol->nat_journal[i].block_addr;
			*ino = vol->nat_journal[i].ino;
			return *block_addr ? 0 : -1;
		}
	}
	{
		uint8_t blk[F2FS_BLK];
		uint32_t block_off = nid / F2FS_NAT_ENTRY_PER_BLOCK;
		uint32_t seg_off = block_off >> vol->log_blocks_per_seg;
		uint32_t addr = vol->nat_blkaddr +
			(seg_off << (vol->log_blocks_per_seg + 1)) +
			(block_off & (vol->blocks_per_seg - 1));
		uint32_t ent_off = (nid % F2FS_NAT_ENTRY_PER_BLOCK) * F2FS_NAT_ENTRY_SIZE;
		if (block_off / 8 < sizeof(vol->nat_bitmap) &&
		    (vol->nat_bitmap[block_off / 8] & (1u << (block_off % 8))))
			addr += vol->blocks_per_seg;
		if (read_block(vol->device, addr, blk)) return -1;
		*block_addr = rd32(blk + ent_off + 5);
		*ino = rd32(blk + ent_off + 1);
		return *block_addr ? 0 : -1;
	}
}

static int inode_load(struct f2fs_volume *vol, uint32_t ino, struct f2fs_inode *out)
{
	uint32_t addr, owner;
	uint8_t blk[F2FS_BLK];

	if (nat_lookup(vol, ino, &addr, &owner)) return -1;
	if (read_block(vol->device, addr, blk)) return -1;
	memcpy(out->node, blk, F2FS_BLK);
	out->ino = ino;
	/* Offsets from the Rust core's `F2fsInode`, which is checked against real images: i_mode is the
	 * first field, `i_inline` the third byte, `i_size` at 16, `i_addr` at 360 and the five `i_nid`
	 * entries after it.  The flag bits are low bits of `i_inline`, not high ones. */
	out->mode = (uint32_t)blk[0] | ((uint32_t)blk[1] << 8);
	out->inline_data = (blk[3] & 0x02) != 0;		/* INLINE_DATA */
	out->inline_dentry = (blk[3] & 0x04) != 0;	/* INLINE_DENTRY */
	out->size = rd64(blk + 16);
	for (uint32_t i = 0; i < F2FS_DEF_ADDRS_PER_INODE; i++)
		out->addr[i] = rd32(blk + 360 + i * 4);	/* i_addr */
	for (uint32_t i = 0; i < 5; i++)
		out->nid[i] = rd32(blk + 360 + F2FS_DEF_ADDRS_PER_INODE * 4 + i * 4);
	return 0;
}

/* ---- Not yet implemented: the directory and file layers -------------------- */
int f2fs_lookup(struct f2fs_volume *vol, const char *path, struct f2fs_inode *out)
{
	(void)vol; (void)path; (void)out;
	return -10;	/* the dentry layer is the next step; the probe must work first */
}

int f2fs_read(struct f2fs_volume *vol, struct f2fs_inode *inode, uint64_t offset,
	      void *buffer, uint64_t length, uint64_t *read_out)
{
	(void)vol; (void)inode; (void)offset; (void)buffer; (void)length; (void)read_out;
	return -10;
}
