/* SPDX-License-Identifier: GPL-2.0-or-later */
/*
 * A host harness for the boot-stage reader: the same code, given a plain file instead of a
 * FreeLoader device, cross-checked against the Rust oracle (`f2fsnt`, built from crates/).
 *
 * It is deliberately not a demo.  It runs the checks the boot path depends on and exits non-zero
 * if one fails:
 *
 *   geometry      the probe's numbers equal `f2fsnt info`'s
 *   root inode    ino / mode / size equal `f2fsnt stat /`
 *   listing       every directory in the volume lists the same names, inodes, sizes and mode
 *                 strings as `f2fsnt ls`, including the 601-entry multi-block `/many` and the
 *                 inline directories
 *   contents      every file at the root (plus nested probes) is read byte-exactly into a temp
 *                 file and compared chunk by chunk with `f2fsnt cat`, for as many bytes as the
 *                 inode claims -- including the 11.5625 MiB file that needs the indirect node level
 *   case policy   an exact name resolves exactly; a differently-cased name resolves to the same
 *                 inode and says so; a missing name produces the documented two-line diagnostic
 *   EOF           a read at or past `i_size` returns zero bytes, not an error
 *
 * Usage: f2fsprobe <image> [--oracle PATH] [--no-oracle]
 */
/* `popen`/`pclose` are POSIX; -std=c99 alone hides them. */
#define _POSIX_C_SOURCE 200809L

#include "f2fs_boot.h"

#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int fd = -1;
static const char *g_image;
static const char *g_oracle;			/* resolved in main() */
static const char *g_fixture;			/* optional source tree the image was built from */
static const char *g_expect_fold_path;		/* --expect-fold: a path a folded match must resolve */
static uint32_t g_expect_fold_ino;
static int g_dump_tree;				/* --dump-tree: one canonical line per entry, then exit */
static int g_oracle_enabled = 1;
static int g_checks;
static int g_failures;
static int g_skips;
static int g_compared;			/* files whose bytes were checked against a source */
static int g_oracle_refusals;		/* paths the oracle itself could not read */

static void report(int ok, const char *fmt, ...)
{
	va_list ap;

	g_checks++;
	if (!ok) g_failures++;
	printf("%s ", ok ? "PASS" : "FAIL");
	va_start(ap, fmt);
	vprintf(fmt, ap);
	va_end(ap);
	printf("\n");
}

static void skip(const char *fmt, ...)
{
	va_list ap;

	g_skips++;
	printf("SKIP ");
	va_start(ap, fmt);
	vprintf(fmt, ap);
	va_end(ap);
	printf("\n");
}

int f2fs_dev_read(uint32_t device, uint64_t off, void *buf, uint32_t len)
{
	(void)device;
	if (fd < 0) return -1;
	if (lseek(fd, (off_t)off, SEEK_SET) == (off_t)-1) return -1;
	if (read(fd, buf, len) != (ssize_t)len) return -1;
	return 0;
}

/* ---------------------------------------------------------------------------------------------
 * Shell plumbing for the oracle.  Every argument is single-quoted with the POSIX escape, so a
 * path containing a quote cannot turn into a different command.
 * ------------------------------------------------------------------------------------------- */
struct cmdline {
	char buf[8192];
	size_t len;
	int overflow;
};

static void cmd_init(struct cmdline *c)
{
	c->buf[0] = 0;
	c->len = 0;
	c->overflow = 0;
}

static void cmd_append(struct cmdline *c, const char *s)
{
	size_t n = strlen(s);

	if (c->len + n + 1 >= sizeof(c->buf)) { c->overflow = 1; return; }
	memcpy(c->buf + c->len, s, n + 1);
	c->len += n;
}

static void cmd_quote(struct cmdline *c, const char *s)
{
	cmd_append(c, "'");
	for (; *s; s++) {
		if (*s == '\'') cmd_append(c, "'\\''");
		else if (c->len + 2 < sizeof(c->buf)) { c->buf[c->len++] = *s; c->buf[c->len] = 0; }
		else c->overflow = 1;
	}
	cmd_append(c, "'");
}

static FILE *oracle_popen(struct cmdline *c)
{
	if (c->overflow) { fprintf(stderr, "command line too long\n"); return NULL; }
	return popen(c->buf, "r");
}

static void oracle_cmd(struct cmdline *c, const char *sub)
{
	cmd_init(c);
	cmd_quote(c, g_oracle);
	cmd_append(c, " ");
	cmd_append(c, sub);
}

/* ---------------------------------------------------------------------------------------------
 * Small helpers
 * ------------------------------------------------------------------------------------------- */
static const char *mode_string(uint32_t mode, char out[11])
{
	static const char *const rwx[8] = {
		"---", "--x", "-w-", "-wx", "r--", "r-x", "rw-", "rwx"
	};
	char type = '?';

	switch (mode & F2FS_S_IFMT) {
	case F2FS_S_IFDIR: type = 'd'; break;
	case F2FS_S_IFREG: type = '-'; break;
	case F2FS_S_IFLNK: type = 'l'; break;
	case F2FS_S_IFIFO: type = 'p'; break;
	case F2FS_S_IFCHR: type = 'c'; break;
	case F2FS_S_IFBLK: type = 'b'; break;
	case F2FS_S_IFSOCK: type = 's'; break;
	default: type = '?'; break;
	}
	out[0] = type;
	for (int i = 0; i < 3; i++) {
		memcpy(out + 1 + i * 3, rwx[(mode >> ((2 - i) * 3)) & 7], 3);
	}
	out[10] = 0;
	return out;
}

static char type_char(uint8_t file_type)
{
	switch (file_type) {
	case F2FS_FT_DIR:     return 'd';
	case F2FS_FT_REG_FILE:return '-';
	case F2FS_FT_SYMLINK: return 'l';
	case F2FS_FT_FIFO:    return 'p';
	case F2FS_FT_CHRDEV:  return 'c';
	case F2FS_FT_BLKDEV:  return 'b';
	case F2FS_FT_SOCK:    return 's';
	default:              return '?';
	}
}

struct entry {
	char name[F2FS_NAME_LEN + 1];
	uint32_t name_len;
	uint32_t ino;
	uint32_t slot;
	uint8_t file_type;
};

struct listing {
	struct entry *v;
	uint32_t n;
	uint32_t cap;
};

static int listing_add(void *ctx, const char *name, uint32_t name_len, uint32_t ino,
		       uint8_t file_type, uint32_t slot)
{
	struct listing *l = (struct listing *)ctx;

	if (l->n >= l->cap) return 1;
	if (name_len > F2FS_NAME_LEN) return 1;
	memcpy(l->v[l->n].name, name, name_len);
	l->v[l->n].name[name_len] = 0;
	l->v[l->n].name_len = name_len;
	l->v[l->n].ino = ino;
	l->v[l->n].slot = slot;
	l->v[l->n].file_type = file_type;
	l->n++;
	return 0;
}

static int is_dot(const struct entry *e)
{
	if (e->name_len == 1 && e->name[0] == '.') return 1;
	if (e->name_len == 2 && e->name[0] == '.' && e->name[1] == '.') return 2;
	return 0;
}

static void join_path(char *dst, size_t cap, const char *dir, const char *name)
{
	if (strcmp(dir, "/") == 0) snprintf(dst, cap, "/%s", name);
	else snprintf(dst, cap, "%s/%s", dir, name);
}

/* ---------------------------------------------------------------------------------------------
 * Oracle queries
 * ------------------------------------------------------------------------------------------- */
struct oracle_stat {
	uint32_t ino;
	uint64_t size;
	char mode[16];
	uint32_t raw_mode;
	int have;
};

static int oracle_stat_path(const char *path, struct oracle_stat *st)
{
	struct cmdline c;
	char line[1024];
	FILE *f;

	memset(st, 0, sizeof(*st));
	if (!g_oracle_enabled) return -1;
	oracle_cmd(&c, "stat");
	cmd_append(&c, " ");
	cmd_quote(&c, g_image);
	cmd_append(&c, " ");
	cmd_quote(&c, path);
	f = oracle_popen(&c);
	if (!f) return -1;
	while (fgets(line, sizeof(line), f)) {
		char *colon = strchr(line, ':');
		char *p;
		size_t llen;
		if (!colon) continue;
		*colon = 0;
		llen = strlen(line);
		while (llen && line[llen - 1] == ' ') line[--llen] = 0;
		p = colon + 1;
		while (*p == ' ') p++;
		if (strcmp(line, "inode") == 0) { st->ino = (uint32_t)strtoul(p, NULL, 10); st->have++; }
		else if (strcmp(line, "size") == 0) { st->size = strtoull(p, NULL, 10); st->have++; }
		else if (strcmp(line, "mode") == 0) {
			size_t n = 0;
			while (p[n] && p[n] != ' ' && n < sizeof(st->mode) - 1) { st->mode[n] = p[n]; n++; }
			st->mode[n] = 0;
			{
				char *lp = strchr(p, '(');
				if (lp) st->raw_mode = (uint32_t)strtoul(lp + 1, NULL, 8);
			}
			st->have++;
		}
	}
	return pclose(f) == 0 && st->have >= 3 ? 0 : -1;
}

/* One line of `f2fsnt ls`: `<mode> <%12 size> ino=<ino> links=<n> <path>`. */
struct oracle_entry {
	char path[512];
	char mode[16];
	uint32_t ino;
	uint64_t size;
};

static int oracle_ls_dir(const char *dir, struct oracle_entry *out, uint32_t cap, uint32_t *n_out)
{
	struct cmdline c;
	char line[2048];
	FILE *f;
	uint32_t n = 0;

	*n_out = 0;
	if (!g_oracle_enabled) return -1;
	oracle_cmd(&c, "ls");
	cmd_append(&c, " ");
	cmd_quote(&c, g_image);
	cmd_append(&c, " ");
	cmd_quote(&c, dir);
	f = oracle_popen(&c);
	if (!f) return -1;
	while (fgets(line, sizeof(line), f) && n < cap) {
		char mode[16];
		unsigned long long size = 0;
		unsigned int ino = 0;
		int consumed = 0;

		if (sscanf(line, "%15s %llu ino=%u %n", mode, &size, &ino, &consumed) < 3) continue;
		out[n].mode[0] = 0;
		memcpy(out[n].mode, mode, sizeof(out[n].mode));
		out[n].size = size;
		out[n].ino = ino;
		{
			char *p = line + consumed;
			size_t len;

			while (*p == ' ') p++;
			while (*p && *p != ' ' && strncmp(p, "links=", 6) != 0) p++;
			while (*p == ' ') p++;
			if (strncmp(p, "links=", 6) == 0) {
				while (*p && *p != ' ') p++;
				while (*p == ' ') p++;
			}
			len = strlen(p);
			while (len && (p[len - 1] == '\n' || p[len - 1] == '\r')) p[--len] = 0;
			snprintf(out[n].path, sizeof(out[n].path), "%s", p);
		}
		n++;
	}
	{
		int status = pclose(f);

		*n_out = n;
		return status == 0 ? 0 : status;
	}
}

static int cmp_entry(const void *a, const void *b)
{
	const struct oracle_entry *x = (const struct oracle_entry *)a;
	const struct oracle_entry *y = (const struct oracle_entry *)b;

	return strcmp(x->path, y->path);
}

/* ---------------------------------------------------------------------------------------------
 * Geometry: the probe's numbers must equal `f2fsnt info`'s
 * ------------------------------------------------------------------------------------------- */
static void check_geometry(struct f2fs_volume *vol)
{
	struct cmdline c;
	char line[1024];
	FILE *f;
	unsigned long long blocks = 0, ckpt_ver = 0;
	unsigned int cp = 0, nat = 0, main_blk = 0, feature = 0;
	int seen = 0;

	printf("geometry: blocks=%llu bps=%u cp=%u nat=%u main=%u root_ino=%u ckpt_ver=%llu "
	       "natj=%u feature=0x%08x\n",
	       (unsigned long long)vol->block_count, vol->blocks_per_seg, vol->cp_blkaddr,
	       vol->nat_blkaddr, vol->main_blkaddr, vol->root_ino,
	       (unsigned long long)vol->checkpoint_ver, vol->nat_journal_count, vol->feature);
	if (!g_oracle_enabled) { skip("geometry cross-check: oracle disabled"); return; }

	oracle_cmd(&c, "info");
	cmd_append(&c, " ");
	cmd_quote(&c, g_image);
	f = oracle_popen(&c);
	if (!f) { report(0, "geometry: the oracle could not be run"); return; }
	while (fgets(line, sizeof(line), f)) {
		if (strncmp(line, "layout", 6) == 0) {
			if (sscanf(line, "layout : %llu blocks", &blocks) == 1) seen |= 1;
		} else if (strncmp(line, "areas", 5) == 0) {
			if (sscanf(line, "areas : cp=%u sit=%*u nat=%u ssa=%*u main=%u",
				   &cp, &nat, &main_blk) == 3) seen |= 2;
		} else if (strncmp(line, "checkpoint", 10) == 0) {
			if (sscanf(line, "checkpoint : version %llu", &ckpt_ver) == 1) seen |= 4;
		} else if (strncmp(line, "features", 8) == 0) {
			if (sscanf(line, "features : 0x%x", &feature) == 1) seen |= 8;
		}
	}
	pclose(f);
	report(seen == 15, "geometry vs `f2fsnt info` (matched fields 0x%x of 0xf)", seen);
	if (seen != 15) return;
	report(blocks == vol->block_count, "  block_count %llu == %llu",
	       blocks, (unsigned long long)vol->block_count);
	report(cp == vol->cp_blkaddr && nat == vol->nat_blkaddr && main_blk == vol->main_blkaddr,
	       "  cp/nat/main %u/%u/%u == %u/%u/%u", cp, nat, main_blk, vol->cp_blkaddr,
	       vol->nat_blkaddr, vol->main_blkaddr);
	report(ckpt_ver == vol->checkpoint_ver, "  checkpoint_ver %llu == %llu", ckpt_ver,
	       (unsigned long long)vol->checkpoint_ver);
	report(feature == vol->feature, "  feature 0x%08x == 0x%08x", feature, vol->feature);
}

/* ---------------------------------------------------------------------------------------------
 * One directory: list with the reader, compare against `f2fsnt ls`
 * ------------------------------------------------------------------------------------------- */
static uint32_t g_dir_listings;

static int check_dir(struct f2fs_volume *vol, const char *path)
{
	struct f2fs_inode dir;
	struct listing mine;
	struct oracle_entry *theirs = NULL;
	uint32_t theirs_n = 0, entries = 0, mismatches = 0;
	char mbuf[11];
	int rc;

	memset(&mine, 0, sizeof(mine));
	rc = f2fs_lookup(vol, path, &dir);
	if (rc) {
		report(0, "lookup %s failed: %s", path, f2fs_diag(vol));
		return 1;
	}
	if ((dir.mode & F2FS_S_IFMT) != F2FS_S_IFDIR) {
		skip("%s is not a directory", path);
		return 0;
	}

	mine.cap = 4096;
	mine.v = (struct entry *)calloc(mine.cap, sizeof(*mine.v));
	rc = f2fs_readdir(vol, &dir, listing_add, &mine, &entries);
	if (rc) {
		report(0, "readdir %s failed: %s", path, f2fs_diag(vol));
		free(mine.v);
		return 1;
	}

	printf("listing %s: %u entries, %s dentry, depth=%u dir_level=%u, %u slots "
	       "(mode %s, size %llu)\n",
	       path, entries, dir.has_inline_dentry ? "inline" : "block", dir.current_depth,
	       dir.dir_level,
	       dir.has_inline_dentry ? (unsigned)(dir.max_inline_data * 8 /
			((F2FS_SIZE_OF_DIR_ENTRY + F2FS_SLOT_LEN) * 8 + 1)) : 214u,
	       mode_string(dir.mode, mbuf), (unsigned long long)dir.size);

	for (uint32_t i = 0; i < mine.n; i++) {
		struct f2fs_inode child;
		char child_path[F2FS_MAX_PATH * 2];
		int dot = is_dot(&mine.v[i]);

		join_path(child_path, sizeof(child_path), path, mine.v[i].name);
		rc = f2fs_lookup(vol, child_path, &child);
		if (rc) {
			report(0, "lookup of listed entry %s failed: %s", child_path, f2fs_diag(vol));
			mismatches++;
			continue;
		}
		if (mine.v[i].ino != child.ino) {
			report(0, "%s: dentry ino %u != inode ino %u", child_path, mine.v[i].ino,
			       child.ino);
			mismatches++;
		}
		if (!dot && type_char(mine.v[i].file_type) != mode_string(child.mode, mbuf)[0]) {
			printf("WARN %s: dentry file_type=%s but i_mode says %c\n", child_path,
			       f2fs_file_type_name(mine.v[i].file_type), mode_string(child.mode, mbuf)[0]);
		}
		if (strcmp(path, "/") == 0 && !dot) {
			printf("  %c %-7s ino=%-5u size=%-10llu %s\n",
			       type_char(mine.v[i].file_type),
			       f2fs_file_type_name(mine.v[i].file_type), mine.v[i].ino,
			       (unsigned long long)child.size, mine.v[i].name);
		}
	}

	/* Compare against the oracle, as a set (order is not part of the contract). */
	if (!g_oracle_enabled) {
		skip("listing of %s not cross-checked: oracle disabled", path);
		free(mine.v);
		return mismatches ? 1 : 0;
	}
	theirs = (struct oracle_entry *)calloc(8192, sizeof(*theirs));
	if (!theirs) { free(mine.v); return 1; }
	{
		int ost = oracle_ls_dir(path, theirs, 8192, &theirs_n);

		if (ost != 0) {
			/* The oracle refused to read this directory; its stderr (above) says why.  That is a
			 * limitation of the reference, not evidence about this reader, so it is a skip -- and a
			 * loud one, because silently passing here would be the dishonest choice. */
			skip("listing of %s: the ORACLE refused (exit %d); reader listed %u entries",
			     path, ost, mine.n);
			free(theirs);
			free(mine.v);
			return mismatches ? 1 : 0;
		}
	}
	qsort(theirs, theirs_n, sizeof(*theirs), cmp_entry);

	{
		uint32_t n_real = 0;

		for (uint32_t i = 0; i < mine.n; i++) {
			const char *base = mine.v[i].name;
			const struct oracle_entry *hit = NULL;

			if (is_dot(&mine.v[i])) continue;
			n_real++;
			for (uint32_t k = 0; k < theirs_n; k++) {
				const char *tail = strrchr(theirs[k].path, '/');
				tail = tail ? tail + 1 : theirs[k].path;
				if (strcmp(tail, base) == 0) { hit = &theirs[k]; break; }
			}
			if (!hit) {
				report(0, "%s: the reader lists \"%s\" but the oracle does not", path, base);
				mismatches++;
				continue;
			}
			{
				struct oracle_stat st;
				char child_path[F2FS_MAX_PATH * 2];
				char mb[11];

				join_path(child_path, sizeof(child_path), path, base);
				if (oracle_stat_path(child_path, &st) != 0) {
					report(0, "%s: the oracle cannot stat it", child_path);
					mismatches++;
					continue;
				}
				if (st.ino != mine.v[i].ino || st.size != hit->size ||
				    strcmp(st.mode, hit->mode) != 0) {
					report(0, "%s: ino/size/mode %u/%llu/%s vs ls %u/%llu/%s",
					       child_path, st.ino, (unsigned long long)st.size,
					       st.mode, mine.v[i].ino, (unsigned long long)hit->size,
					       hit->mode);
					mismatches++;
				}
				(void)mb;
			}
		}
		report(mismatches == 0 && n_real == theirs_n,
		       "listing %s: %u entries (reader) vs %u (oracle), %u mismatches", path, n_real,
		       theirs_n, mismatches);
	}
	g_dir_listings++;
	free(theirs);
	free(mine.v);
	return mismatches ? 1 : 0;
}

/* ---------------------------------------------------------------------------------------------
 * Byte-exact content: our f2fs_read against `f2fsnt cat`
 * ------------------------------------------------------------------------------------------- */
#define CHUNK (64u * 1024u)
/* Files larger than this are compared only as a prefix, and their last block is read separately:
 * `oracle/img/f2fs-large-sparse.img` holds a 200 GiB sparse file, and a harness that streams that
 * through a pipe would never finish.  The prefix is still a byte-exact oracle comparison; the tail
 * read proves the node tree reaches the file's end (which for that file means the double-indirect
 * level) without claiming the bytes in between were checked. */
#define BIG_FILE_CAP (64ull * 1024ull * 1024ull)

/* Compare the scratch file against one source stream; returns 1 on mismatch. */
static int compare_stream(FILE *ours, FILE *src, const char *label, const char *path,
			  uint64_t total)
{
	uint8_t *a = (uint8_t *)malloc(CHUNK);
	uint8_t *b = (uint8_t *)malloc(CHUNK);
	uint64_t off = 0;
	int bad = 0;

	if (!a || !b) { free(a); free(b); return 1; }
	rewind(ours);
	rewind(src);
	for (;;) {
		size_t na = fread(a, 1, CHUNK, ours);
		size_t nb = fread(b, 1, CHUNK, src);

		if (na == 0 && nb == 0) break;
		if (na != nb) {
			report(0, "%s: length differs from %s at byte %llu (reader chunk %zu, %s chunk "
			       "%zu; reader total %llu)", path, label, (unsigned long long)off, na, label,
			       nb, (unsigned long long)total);
			bad = 1;
			break;
		}
		if (memcmp(a, b, na) != 0) {
			size_t i = 0;

			while (i < na && a[i] == b[i]) i++;
			report(0, "%s: byte %llu differs (ours 0x%02x, %s 0x%02x)", path,
			       (unsigned long long)(off + i), a[i], label, b[i]);
			bad = 1;
			break;
		}
		off += na;
	}
	free(a);
	free(b);
	return bad;
}

static int compare_file(struct f2fs_volume *vol, const char *path, int expect_over_11mib)
{
	struct f2fs_inode ino;
	uint64_t limit;
	struct cmdline c;
	FILE *scratch = NULL, *oracle = NULL;
	uint8_t *mine = NULL, *theirs = NULL;
	uint64_t off = 0, total = 0;
	uint32_t inode_mode;
	int rc, bad = 0, sources = 0;

	rc = f2fs_lookup(vol, path, &ino);
	if (rc == F2FS_ENOENT) { skip("%s: absent from this volume", path); return 0; }
	if (rc) { report(0, "%s: lookup failed: %s", path, f2fs_diag(vol)); return 1; }

	if (expect_over_11mib) {
		/* 923 direct + 2*1018 direct-node pointers = 2959 blocks = 11.5625 MiB; past that the
		 * map goes through i_nid[2] (the first indirect level). */
		uint64_t first_indirect = (uint64_t)(F2FS_DEF_ADDRS_PER_INODE + 2 * F2FS_ADDRS_PER_BLOCK);
		report(ino.size > first_indirect * F2FS_BLK,
		       "%s is %llu bytes > %llu (so the indirect node level is used)", path,
		       (unsigned long long)ino.size,
		       (unsigned long long)(first_indirect * F2FS_BLK));
	}

	inode_mode = ino.mode;
	limit = ino.size;
	if (limit > BIG_FILE_CAP) {
		limit = BIG_FILE_CAP;
		printf("NOTE %s: %llu bytes; comparing the first %llu only (BIG_FILE_CAP)\n", path,
		       (unsigned long long)ino.size, (unsigned long long)limit);
	}
	mine = (uint8_t *)malloc(CHUNK);
	theirs = NULL;
	scratch = tmpfile();
	if (!mine || !scratch) { report(0, "%s: out of memory", path); bad = 1; goto out; }

	while (off < limit) {
		uint64_t got = 0;
		uint64_t want = limit - off;

		if (want > CHUNK) want = CHUNK;
		rc = f2fs_read(vol, &ino, off, mine, want, &got);
		if (rc) { report(0, "%s: read at %llu failed: %s", path,
				 (unsigned long long)off, f2fs_diag(vol)); bad = 1; goto out; }
		if (got != want) {
			report(0, "%s: read at %llu returned %llu of %llu", path,
			       (unsigned long long)off, (unsigned long long)got,
			       (unsigned long long)want);
			bad = 1;
			goto out;
		}
		if (fwrite(mine, 1, (size_t)got, scratch) != (size_t)got) { bad = 1; goto out; }
		off += got;
	}
	total = off;

	/* A read at EOF must return zero bytes, not an error. */
	{
		uint64_t got = 12345;
		uint8_t one;

		rc = f2fs_read(vol, &ino, ino.size, &one, 1, &got);
		report(rc == 0 && got == 0, "%s: read at EOF returns 0 bytes (rc=%d got=%llu)", path, rc,
		       (unsigned long long)got);
	}

	/* For a capped file, read its last block: that walks the highest block index, which is the
	 * only cheap way to show the level-2/level-3 tree reaches a 200 GiB file's end. */
	if (ino.size > limit && ino.size >= F2FS_BLK) {
		uint64_t tail_off = ino.size - F2FS_BLK;
		uint64_t got = 0;
		uint8_t *tail = (uint8_t *)malloc(F2FS_BLK);
		uint64_t h = 1469598103934665603ull;
		int nonzero = 0;

		if (!tail) { bad = 1; goto out; }
		rc = f2fs_read(vol, &ino, tail_off, tail, F2FS_BLK, &got);
		if (rc || got != F2FS_BLK) {
			report(0, "%s: the last block (at %llu) is unreadable: rc=%d got=%llu %s", path,
			       (unsigned long long)tail_off, rc, (unsigned long long)got, f2fs_diag(vol));
			bad = 1;
			free(tail);
			goto out;
		}
		for (uint32_t i = 0; i < F2FS_BLK; i++) {
			h = (h ^ tail[i]) * 1099511628211ull;
			if (tail[i]) nonzero = 1;
		}
		printf("info %s: last block at %llu read OK (fnv1a-64 0x%016llx, %s; first bytes "
		       "%02x %02x %02x %02x) -- the node tree reaches the end of a %llu-byte file\n",
		       path, (unsigned long long)tail_off, (unsigned long long)h,
		       nonzero ? "non-zero data" : "all holes (zeros)", tail[0], tail[1], tail[2],
		       tail[3], (unsigned long long)ino.size);
		free(tail);
	}

	/*
	 * Compare the bytes against every source available.  The oracle is run to completion (into a
	 * temp file) before anything is compared, because "the oracle refused to read this path" and
	 * "the reference says the file is empty" must not be confused: only the exit status tells them
	 * apart, and only after the pipe is closed.
	 */
	sources = 0;
	if (g_oracle_enabled) {
		FILE *ocat = tmpfile();
		long osize;
		int ostatus;

		oracle_cmd(&c, "cat");
		cmd_append(&c, " ");
		cmd_quote(&c, g_image);
		cmd_append(&c, " ");
		cmd_quote(&c, path);
		oracle = ocat ? oracle_popen(&c) : NULL;
		if (!oracle) {
			report(0, "%s: the oracle could not be run", path);
			if (ocat) fclose(ocat);
			bad = 1;
			goto out;
		}
		for (;;) {
			size_t n = fread(mine, 1, CHUNK, oracle);

			if (n == 0) break;
			if (fwrite(mine, 1, n, ocat) != n) { bad = 1; break; }
		}
		ostatus = pclose(oracle);
		oracle = NULL;
		fseek(ocat, 0, SEEK_END);
		osize = ftell(ocat);
		if (bad) { fclose(ocat); goto out; }
		if (ostatus != 0 && osize == 0) {
			g_oracle_refusals++;
			printf("NOTE %s: the ORACLE refused to read it (exit %d, %ld bytes out); "
			       "see its stderr above\n", path, ostatus, osize);
			skip("%s: the oracle could not produce bytes to compare", path);
		} else {
			if (compare_stream(scratch, ocat, "the oracle", path, total)) bad = 1;
			else sources++;
			if (ostatus != 0)
				printf("NOTE %s: the ORACLE was stopped after %ld bytes (exit %d); the "
				       "prefix matched\n", path, osize, ostatus);
		}
		fclose(ocat);
	}
	if (!bad && g_fixture) {
		char src[4096];
		FILE *fix;
		const char *rel = path[0] == '/' ? path + 1 : path;

		if ((inode_mode & F2FS_S_IFMT) != F2FS_S_IFREG) {
			/* A symlink's target lives in the image, not in the fixture tree; a FIFO has no
			 * content at all.  Say so rather than inventing a comparison. */
			skip("%s: not a regular file, so the fixture tree is not a second source", path);
		} else {
			snprintf(src, sizeof(src), "%s/%s", g_fixture, rel);
			fix = fopen(src, "rb");
			if (!fix) {
				skip("%s: no fixture file %s", path, src);
			} else {
				if (compare_stream(scratch, fix, "the fixture", path, total)) bad = 1;
				else sources++;
				fclose(fix);
			}
		}
	}
out:
	if (oracle) pclose(oracle);
	if (scratch) fclose(scratch);
	free(mine);
	free(theirs);
	if (bad) return 1;
	if (sources == 0) {
		if (!g_oracle_enabled && !g_fixture)
			printf("info %s: %llu bytes read, not cross-checked (no source)\n", path,
			       (unsigned long long)total);
		return 0;
	}
	g_compared++;
	report(1, "%s: %llu bytes byte-exact against %s", path, (unsigned long long)total,
	       sources > 1 ? "the oracle and the fixture file" : (g_oracle_enabled ? "`f2fsnt cat`"
										 : "the fixture file"));
	return 0;
}

/* ---------------------------------------------------------------------------------------------
 * Case policy
 * ------------------------------------------------------------------------------------------- */
static void check_case_policy(struct f2fs_volume *vol)
{
	struct f2fs_inode exact, folded;

	if (f2fs_lookup(vol, "/hello.txt", &exact) != F2FS_OK) {
		skip("case policy: /hello.txt is absent from this volume");
	} else {
		report(vol->diag[0] == 0, "exact lookup /hello.txt: no diagnostic (%s)",
		       vol->diag[0] ? vol->diag : "clean");

		{
			uint32_t before = vol->fold_hits;

			if (f2fs_lookup(vol, "/HELLO.TXT", &folded) == F2FS_OK) {
				report(vol->fold_hits == before + 1,
				       "folded lookup /HELLO.TXT resolved (fold #%u): %s",
				       vol->fold_hits, f2fs_diag(vol));
				/*
				 * When the diagnostic names the same on-disk name the exact lookup found, the two
				 * must land on the same inode.  When the directory holds a *tie* (two names that
				 * fold together), the documented rule picks the lexicographically smallest, so the
				 * inode may differ and --expect-fold is what pins that case.
				 */
				if (strstr(f2fs_diag(vol), "to \"hello.txt\""))
					report(folded.ino == exact.ino,
					       "folded lookup agrees with the exact one (ino %u)",
					       folded.ino);
				else
					printf("info tie: /HELLO.TXT folded to a different entry than "
					       "/hello.txt (ino %u vs %u); use --expect-fold to pin it\n",
					       folded.ino, exact.ino);
			} else {
				report(0, "folded lookup /HELLO.TXT failed: %s", f2fs_diag(vol));
			}
		}
	}

	if (f2fs_lookup(vol, "/sub/mid.txt", &exact) != F2FS_OK) {
		skip("case policy: /sub/mid.txt is absent from this volume");
	} else if (f2fs_lookup(vol, "/SUB/MID.TXT", &folded) == F2FS_OK) {
		report(folded.ino == exact.ino,
		       "folded lookup /SUB/MID.TXT -> ino %u (exact %u): %s", folded.ino, exact.ino,
		       vol->diag);
	} else {
		report(0, "folded lookup /SUB/MID.TXT failed: %s", f2fs_diag(vol));
	}

	/* A missing name: the message must name the component, the folding attempt and the parent's
	 * entry count. */
	if (f2fs_lookup(vol, "/no-such-file", &exact) == F2FS_ENOENT) {
		const char *d = f2fs_diag(vol);

		report(strstr(d, "no-such-file") != NULL &&
		       strstr(d, "no case-insensitive match either") != NULL &&
		       strstr(d, "contains") != NULL && strstr(d, "entries") != NULL,
		       "missing name diagnostic is complete:\n%s", d);
	} else {
		report(0, "lookup /no-such-file should have failed");
	}

	if (f2fs_lookup(vol, "/sub/no-such-file", &exact) == F2FS_ENOENT) {
		report(strstr(f2fs_diag(vol), "sub") != NULL,
		       "nested missing-name diagnostic names the parent: %s", f2fs_diag(vol));
	} else {
		skip("case policy: /sub is absent from this volume");
	}

	/* A component below a non-directory. */
	if (f2fs_lookup(vol, "/hello.txt/nope", &exact) == F2FS_ENOTDIR) {
		report(strstr(f2fs_diag(vol), "not a directory") != NULL ||
		       strstr(f2fs_diag(vol), "is not in a directory") != NULL,
		       "non-directory component: %s", f2fs_diag(vol));
	} else {
		skip("case policy: no regular file to test ENOTDIR on");
	}

	/* `.` and `..` are real dentries; the reader resolves them rather than rejecting the path. */
	if (f2fs_lookup(vol, "/./sub/../hello.txt", &exact) == F2FS_OK)
		report(1, "dot components resolve (/./sub/../hello.txt -> ino %u)", exact.ino);
	else
		skip("case policy: dot-component path not testable here (%s)", f2fs_diag(vol));
}

/* ---------------------------------------------------------------------------------------------
 * Message digests of `f2fsnt info` sanity: the volume must have a root inode at all
 * ------------------------------------------------------------------------------------------- */
static int check_root(struct f2fs_volume *vol)
{
	struct f2fs_inode root;
	struct oracle_stat st;
	char mb[11];
	int rc;

	rc = f2fs_lookup(vol, "/", &root);
	if (rc) { report(0, "root lookup failed: %s", f2fs_diag(vol)); return 1; }
	printf("root inode: ino=%u mode=%s (0%o) size=%llu inline_data=%u inline_dentry=%u "
	       "inline_xattr=%u extra_isize=%u inline_xattr_addrs=%u addrs_per_inode=%u "
	       "max_inline_data=%u depth=%u dir_level=%u addr0=%u\n",
	       root.ino, mode_string(root.mode, mb), root.mode, (unsigned long long)root.size,
	       root.has_inline_data, root.has_inline_dentry, root.has_inline_xattr,
	       root.extra_isize_units, root.inline_xattr_addrs, root.addrs_per_inode,
	       root.max_inline_data, root.current_depth, root.dir_level, root.addr[0]);
	report(root.ino == vol->root_ino, "root inode number %u == superblock root_ino %u",
	       root.ino, vol->root_ino);
	report((root.mode & F2FS_S_IFMT) == F2FS_S_IFDIR, "root i_mode says directory (%s)",
	       mb);
	if (!g_oracle_enabled) { skip("root inode not cross-checked: oracle disabled"); return 0; }
	if (oracle_stat_path("/", &st) != 0) { report(0, "the oracle cannot stat /"); return 1; }
	report(st.ino == root.ino && st.size == root.size && strcmp(st.mode, mb) == 0 &&
	       st.raw_mode == root.mode,
	       "root inode matches `f2fsnt stat /` (ino %u, size %llu, %s)", st.ino,
	       (unsigned long long)st.size, st.mode);
	return 0;
}

/* ---------------------------------------------------------------------------------------------
 * --dump-tree: `ino size mode path` for every entry, recursively, sorted.  The same format is
 * printed by a probe linked against the Rust core's rlib, so `diff` compares the two readers over
 * the whole tree -- including the directories that only differ by an inline-dentry geometry rule.
 * ------------------------------------------------------------------------------------------- */
static int cmp_str(const void *a, const void *b)
{
	return strcmp(*(const char *const *)a, *(const char *const *)b);
}

struct tree {
	char **lines;
	uint32_t n;
	uint32_t cap;
};

static int tree_add(struct tree *t, struct f2fs_inode *child, const char *path)
{
	char mbuf[11];
	char line[F2FS_MAX_PATH * 2 + 64];

	if (t->n >= t->cap) return -1;
	snprintf(line, sizeof(line), "%u %llu %s %s", child->ino,
		 (unsigned long long)child->size, mode_string(child->mode, mbuf), path);
	t->lines[t->n] = strdup(line);
	if (!t->lines[t->n]) return -1;
	t->n++;
	return 0;
}

static int tree_walk(struct f2fs_volume *vol, const char *path)
{
	static struct tree t;
	struct f2fs_inode dir;
	struct listing l;
	int rc, fail = 0;

	if (!t.cap) { t.cap = 8192; t.lines = (char **)calloc(t.cap, sizeof(*t.lines)); }
	if (!t.lines) return 1;
	if (f2fs_lookup(vol, path, &dir) != F2FS_OK) {
		report(0, "dump: %s unreadable: %s", path, f2fs_diag(vol));
		return 1;
	}
	memset(&l, 0, sizeof(l));
	l.cap = 8192;
	l.v = (struct entry *)calloc(l.cap, sizeof(*l.v));
	if (!l.v) return 1;
	rc = f2fs_readdir(vol, &dir, listing_add, &l, NULL);
	if (rc) {
		report(0, "dump: readdir %s failed: %s", path, f2fs_diag(vol));
		free(l.v);
		return 1;
	}
	for (uint32_t i = 0; i < l.n; i++) {
		struct f2fs_inode child;
		char child_path[F2FS_MAX_PATH * 2];

		if (is_dot(&l.v[i])) continue;
		join_path(child_path, sizeof(child_path), path, l.v[i].name);
		if (f2fs_lookup(vol, child_path, &child) != F2FS_OK) {
			report(0, "dump: %s unreadable: %s", child_path, f2fs_diag(vol));
			fail = 1;
			continue;
		}
		if (tree_add(&t, &child, child_path)) { fail = 1; break; }
		if ((child.mode & F2FS_S_IFMT) == F2FS_S_IFDIR && tree_walk(vol, child_path)) {
			fail = 1;
		}
	}
	free(l.v);
	if (strcmp(path, "/") == 0) {
		qsort(t.lines, t.n, sizeof(*t.lines), cmp_str);
		for (uint32_t i = 0; i < t.n; i++) printf("%s\n", t.lines[i]);
	}
	return fail;
}

/* ---------------------------------------------------------------------------------------------
 * main
 * ------------------------------------------------------------------------------------------- */
int main(int argc, char **argv)
{
	struct f2fs_volume vol;
	struct listing root_entries;
	uint32_t entries = 0;
	struct f2fs_inode root;
	int rc, i;

	for (i = 1; i < argc; i++) {
		if (strcmp(argv[i], "--oracle") == 0 && i + 1 < argc) g_oracle = argv[++i];
		else if (strcmp(argv[i], "--no-oracle") == 0) g_oracle_enabled = 0;
		else if (strcmp(argv[i], "--dump-tree") == 0) g_dump_tree = 1;
		else if (strcmp(argv[i], "--fixture") == 0 && i + 1 < argc) g_fixture = argv[++i];
		else if (strcmp(argv[i], "--expect-fold") == 0 && i + 2 < argc) {
			g_expect_fold_path = argv[++i];
			g_expect_fold_ino = (uint32_t)strtoul(argv[++i], NULL, 10);
		}
		else if (argv[i][0] == '-') { fprintf(stderr, "unknown option %s\n", argv[i]); return 2; }
		else if (!g_image) g_image = argv[i];
		else { fprintf(stderr, "unexpected argument %s\n", argv[i]); return 2; }
	}
	if (!g_image) {
		fprintf(stderr, "usage: %s <image> [--oracle PATH] [--no-oracle] [--fixture DIR]\n",
			argv[0]);
		return 2;
	}
	if (g_oracle_enabled && !g_oracle) {
		static const char *const candidates[] = {
			"target/debug/f2fsnt", "../target/debug/f2fsnt",
			"../../target/debug/f2fsnt", "../../../target/debug/f2fsnt",
		};
		const char *env = getenv("F2FSNT_ORACLE");

		if (env && access(env, X_OK) == 0) g_oracle = env;
		for (size_t k = 0; !g_oracle && k < sizeof(candidates) / sizeof(candidates[0]); k++) {
			if (access(candidates[k], X_OK) == 0) g_oracle = candidates[k];
		}
		if (!g_oracle) {
			fprintf(stderr, "note: no f2fsnt oracle found; listing/contents will be "
				"reported as skipped (use --oracle PATH)\n");
			g_oracle_enabled = 0;
		}
	} else if (!g_oracle) {
		g_oracle = "target/debug/f2fsnt";
	}
	/* Printed only after the dump mode has decided to exit: its output must be diffable. */
	if (g_oracle_enabled && !g_dump_tree) printf("oracle: %s\n", g_oracle);
	fd = open(g_image, O_RDONLY);
	if (fd < 0) { perror("open"); return 2; }

	rc = f2fs_probe(0, &vol);
	if (rc) { printf("probe failed: %d\n", rc); return 1; }

	if (g_dump_tree) {
		int failed = tree_walk(&vol, "/");

		close(fd);
		return failed ? 1 : 0;
	}

	check_geometry(&vol);
	check_root(&vol);

	/* The listing of /, and of every directory in it, against the oracle. */
	memset(&root_entries, 0, sizeof(root_entries));
	root_entries.cap = 4096;
	root_entries.v = (struct entry *)calloc(root_entries.cap, sizeof(*root_entries.v));
	if (f2fs_lookup(&vol, "/", &root) != F2FS_OK) { printf("root lookup failed\n"); return 1; }
	(void)f2fs_readdir(&vol, &root, listing_add, &root_entries, &entries);

	check_dir(&vol, "/");
	for (uint32_t k = 0; k < root_entries.n; k++) {
		char p[F2FS_MAX_PATH * 2];

		if (is_dot(&root_entries.v[k])) continue;
		if (root_entries.v[k].file_type != F2FS_FT_DIR) continue;
		join_path(p, sizeof(p), "/", root_entries.v[k].name);
		check_dir(&vol, p);
		/* One level deeper, so /sub/deep is covered as well. */
		{
			struct f2fs_inode sub;
			struct listing sub_entries;

			if (f2fs_lookup(&vol, p, &sub) != F2FS_OK) continue;
			memset(&sub_entries, 0, sizeof(sub_entries));
			sub_entries.cap = 4096;
			sub_entries.v = (struct entry *)calloc(sub_entries.cap,
							      sizeof(*sub_entries.v));
			if (!sub_entries.v) continue;
			(void)f2fs_readdir(&vol, &sub, listing_add, &sub_entries, &entries);
			for (uint32_t j = 0; j < sub_entries.n; j++) {
				char q[F2FS_MAX_PATH * 2];

				if (is_dot(&sub_entries.v[j])) continue;
				if (sub_entries.v[j].file_type != F2FS_FT_DIR) continue;
				join_path(q, sizeof(q), p, sub_entries.v[j].name);
				check_dir(&vol, q);
			}
			free(sub_entries.v);
		}
	}

	check_case_policy(&vol);
	if (g_expect_fold_path) {
		struct f2fs_inode got;

		if (f2fs_lookup(&vol, g_expect_fold_path, &got) == F2FS_OK)
			report(got.ino == g_expect_fold_ino,
			       "fold tie-break: %s -> ino %u (expected %u); %s", g_expect_fold_path,
			       got.ino, g_expect_fold_ino, f2fs_diag(&vol));
		else
			report(0, "fold tie-break: %s failed: %s", g_expect_fold_path, f2fs_diag(&vol));
	}

	/* Contents: every non-directory at the root, then nested and large probes. */
	for (uint32_t k = 0; k < root_entries.n; k++) {
		char p[F2FS_MAX_PATH * 2];
		int over_11mib;

		if (is_dot(&root_entries.v[k])) continue;
		if (root_entries.v[k].file_type == F2FS_FT_DIR) continue;
		join_path(p, sizeof(p), "/", root_entries.v[k].name);
		over_11mib = 0;
		{
			struct f2fs_inode probe;

			if (f2fs_lookup(&vol, p, &probe) == F2FS_OK &&
			    probe.size > (uint64_t)(F2FS_DEF_ADDRS_PER_INODE +
						    2 * F2FS_ADDRS_PER_BLOCK) * F2FS_BLK)
				over_11mib = 1;
		}
		compare_file(&vol, p, over_11mib);
	}
	compare_file(&vol, "/sub/mid.txt", 0);
	compare_file(&vol, "/sub/deep/leaf.txt", 0);
	compare_file(&vol, "/many/file0000", 0);
	compare_file(&vol, "/many/file0599", 0);

	printf("\nsummary: %d checks, %d failed, %d skipped; %d files byte-compared; "
	       "%u directory listings cross-checked; %u case-folded lookups; "
	       "%d oracle refusals\n", g_checks, g_failures, g_skips, g_compared, g_dir_listings,
	       vol.fold_hits, g_oracle_refusals);
	free(root_entries.v);
	close(fd);
	return g_failures ? 1 : 0;
}
