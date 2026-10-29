/*
 * torture.c -- the guest half of the f2fsnt torture round.
 * SPDX-License-Identifier: GPL-2.0-only
 *
 * Two phases, one program:
 *
 *   torture in  <src> <dst>   copy the read-only source media onto a volume
 *   torture out <src> <dst>   copy that volume onto the second volume
 *   torture probe             say what the guest can see (drives, index, COM1) and stop
 *
 * <src>/<dst> are drive roots ("D:") or the word "auto".  Auto resolution is measured, not
 * assumed: the source of `in` is the CD-ROM that carries `index.txt`, the destination is a fixed
 * drive other than the system drive whose root is empty; `out`'s source is the fixed drive that
 * carries the copied tree and its destination is the other fixed drive.  Every choice is logged.
 *
 * Why an index instead of walking the source by its own names: ISO9660 cannot carry this
 * dataset's names.  A directory record is at most 255 bytes in total, so a 255-byte name cannot
 * be stored at all; Joliet truncates at 64 (103 with -joliet-long); the primary tree is a single
 * case.  The index -- written from the manifest on the host, carried on the read-only CD -- is the
 * name authority for the copy-in direction.  The whole source tree *is* walked (FindFirstFile/
 * FindNextFile), and each file the walk finds is translated through the index; the copy-out
 * direction needs no translation because by then the names are real on the volume, and it walks
 * the volume and creates the same tree on the destination.
 *
 * Buffer sizes are arguments so both boundary sizes are exercised: the round runs `in` with
 * 64 KiB read/write and `out` with 4 KiB read/write.  Reads and writes are decoupled -- a 4 KiB
 * read request still produces a 64 KiB write when wbuf is 64 KiB -- which is why the exact
 * request sizes the driver sees are logged in the summary rather than assumed.
 *
 * A file that cannot be copied is reported with its Win32 error and the walk continues.  Nothing
 * here aborts the round on one bad name; that is the point of a torture harness.
 *
 * Build: i686-w64-mingw32-gcc -O2 -static -o TORTURE.EXE torture.c
 */

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#define MAX_ENTRIES 4096
#define PATH_CAP 4096
#define LINE_CAP 8192
#define MAX_DEPTH 24

/* ------------------------------------------------------------------ logging */

static HANDLE g_log = INVALID_HANDLE_VALUE; /* C:\torture-<phase>.log */
static HANDLE g_com = INVALID_HANDLE_VALUE; /* COM1, best effort */
static int g_com_disabled = 0;
static unsigned long long g_log_bytes = 0;
/* A per-run token from the command line.  The host greps the raw disk image for
 * "TORTURE-DONE token=<token>": the marker itself cannot be the literal the binary contains (a
 * grep for "TORTURE-DONE phase=in" matched the injected TORTURE.EXE on the system volume at t=0,
 * measured), and the token cannot be enough on its own either, because the startup .cmd on that
 * same volume carries it too.  Only the combination is unique to a line the guest wrote. */
static char g_token[64] = "none";

static void com_write(const char *text, DWORD len)
{
    DWORD wrote = 0;
    if (g_com == INVALID_HANDLE_VALUE || g_com_disabled) {
        return;
    }
    /* A timeout on the port turns "the debugger owns the UART" into a failed write instead of a
     * hung guest; the serial port is evidence, never a dependency. */
    if (!WriteFile(g_com, text, len, &wrote, NULL)) {
        g_com_disabled = 1;
    }
}

static void note(const char *fmt, ...)
{
    char line[LINE_CAP];
    va_list ap;
    int n;
    DWORD wrote = 0;

    va_start(ap, fmt);
    n = vsnprintf(line, sizeof line, fmt, ap);
    va_end(ap);
    if (n < 0) {
        return;
    }
    if ((size_t)n > sizeof line - 3) {
        n = (int)(sizeof line - 3);
    }
    line[n++] = '\r';
    line[n++] = '\n';
    line[n] = 0;

    if (g_log != INVALID_HANDLE_VALUE) {
        if (WriteFile(g_log, line, (DWORD)n, &wrote, NULL)) {
            g_log_bytes += wrote;
        }
        /* Flushed per line on purpose: if the guest dies later, the last line written is the
         * last thing that happened, and the host's completion marker is durable when it appears. */
        FlushFileBuffers(g_log);
    }
    fputs(line, stdout);
    fflush(stdout);
    com_write(line, (DWORD)n);
}

static int log_open(const wchar_t *path)
{
    g_log = CreateFileW(path, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL, NULL);
    if (g_log == INVALID_HANDLE_VALUE) {
        printf("cannot open log %ls: win32=%lu\n", path, (unsigned long)GetLastError());
        return 0;
    }
    return 1;
}

static void log_close(void)
{
    if (g_log != INVALID_HANDLE_VALUE) {
        FlushFileBuffers(g_log);
        CloseHandle(g_log);
        g_log = INVALID_HANDLE_VALUE;
    }
    if (g_com != INVALID_HANDLE_VALUE) {
        CloseHandle(g_com);
        g_com = INVALID_HANDLE_VALUE;
    }
}

/* ------------------------------------------------------------------ strings and paths */

static int utf8_to_wide(const char *in, wchar_t *out, size_t cap)
{
    int n = MultiByteToWideChar(CP_UTF8, 0, in, -1, out, (int)cap);
    return n > 0;
}

static int wide_to_utf8(const wchar_t *in, char *out, size_t cap)
{
    int n = WideCharToMultiByte(CP_UTF8, 0, in, -1, out, (int)cap, NULL, NULL);
    return n > 0;
}

/* Build a full path: root is a drive root ("D:"), rel uses '/'.  mode 2 is "plain unless it has
 * to be long": the "\\?\" prefix lifts MAX_PATH and is what D:\names\<255-byte name> needs (264
 * characters before one byte of data), but it is also a path form with rules of its own, so the
 * ordinary names keep the ordinary form and only an over-long path gets the prefix. */
static void join_path(wchar_t *out, size_t cap, const wchar_t *root, const char *rel, int mode)
{
    wchar_t wrel[PATH_CAP];
    wchar_t body[PATH_CAP];

    body[0] = 0;
    _snwprintf(body, PATH_CAP, L"%ls", root);
    if (rel != NULL && rel[0] != 0) {
        if (utf8_to_wide(rel, wrel, PATH_CAP)) {
            wchar_t *p;
            for (p = wrel; *p; ++p) {
                if (*p == L'/') {
                    *p = L'\\';
                }
            }
            _snwprintf(body + wcslen(body), PATH_CAP - wcslen(body), L"\\%ls", wrel);
        }
    }
    if (mode == 1 || (mode == 2 && wcslen(body) + 1 >= MAX_PATH)) {
        _snwprintf(out, cap, L"\\\\?\\%ls", body);
    } else {
        _snwprintf(out, cap, L"%ls", body);
    }
}

/* Create one directory (long-path form); existing is not an error. */
static int make_dir(const wchar_t *root, const char *rel)
{
    wchar_t path[PATH_CAP];
    join_path(path, PATH_CAP, root, rel, 2);
    if (CreateDirectoryW(path, NULL)) {
        return 0;
    }
    if (GetLastError() == ERROR_ALREADY_EXISTS) {
        return 0;
    }
    return (int)GetLastError();
}

/* Create every *parent* of rel, left to right.  The final component is the caller's file and
 * must not be created here: the first version of this loop also fired at the terminating NUL and
 * made a **directory** with the file's own name before creating the file.  Measured consequence:
 * every CreateFileW then failed (241 x ERROR_PATH_NOT_FOUND, 82 x FILE_CORRUPT once the volume
 * broke) while the driver was busy creating 251 directory inodes -- the copy could never have
 * worked, and the fault would have been blamed on the driver. */
static int ensure_dirs(const wchar_t *root, const char *rel)
{
    char partial[PATH_CAP];
    size_t i;
    size_t len = strlen(rel);

    if (len == 0 || len >= sizeof partial) {
        return 0;
    }
    memcpy(partial, rel, len + 1);
    for (i = 0; i + 1 < len; ++i) {
        if (partial[i] == '/') {
            char saved = partial[i];
            partial[i] = 0;
            if (partial[0] != 0) {
                int err = make_dir(root, partial);
                if (err != 0) {
                    partial[i] = saved;
                    return err;
                }
            }
            partial[i] = saved;
        }
    }
    return 0;
}

/* ------------------------------------------------------------------ the index */

typedef struct {
    int is_dir;
    char *iso;   /* where the file lives on the source media; NULL for a directory entry */
    char *rel;   /* the name it must have on the volume */
    unsigned long long size;
} entry_t;

static entry_t g_entries[MAX_ENTRIES];
static int g_entry_count;

/* Parse the index in place: the buffer is modified (tabs and newlines become NULs). */
static int parse_index(char *buf, unsigned long long len)
{
    char *p = buf;
    char *end = buf + len;

    while (p < end) {
        char *line = p;
        char *nl;
        char *f0, *f1, *f2, *f3;

        while (p < end && *p != '\n') {
            ++p;
        }
        nl = p;
        if (p < end) {
            ++p;
        }
        if (nl > line && nl[-1] == '\r') {
            --nl;
        }
        *nl = 0;
        if (line[0] == 0 || line[0] == '#') {
            continue;
        }
        if (g_entry_count >= MAX_ENTRIES) {
            return -1;
        }
        f0 = line;
        f1 = strchr(f0, '\t');
        if (f1 == NULL) {
            continue;
        }
        *f1++ = 0;
        if (strcmp(f0, "D") == 0) {
            g_entries[g_entry_count].is_dir = 1;
            g_entries[g_entry_count].iso = NULL;
            g_entries[g_entry_count].rel = f1;
            g_entries[g_entry_count].size = 0;
            ++g_entry_count;
            continue;
        }
        if (strcmp(f0, "F") != 0) {
            continue;
        }
        f2 = strchr(f1, '\t');
        if (f2 == NULL) {
            continue;
        }
        *f2++ = 0;
        f3 = strchr(f2, '\t');
        g_entries[g_entry_count].is_dir = 0;
        g_entries[g_entry_count].iso = f1;
        g_entries[g_entry_count].rel = f2;
        g_entries[g_entry_count].size = 0;
        if (f3 != NULL) {
            *f3++ = 0;
            g_entries[g_entry_count].size = _strtoui64(f3, NULL, 10);
        }
        ++g_entry_count;
    }
    return 0;
}

static int ascii_case_eq(const char *a, const char *b)
{
    for (;;) {
        unsigned char ca = (unsigned char)*a++;
        unsigned char cb = (unsigned char)*b++;
        if (ca >= 'A' && ca <= 'Z') {
            ca = (unsigned char)(ca - 'A' + 'a');
        }
        if (cb >= 'A' && cb <= 'Z') {
            cb = (unsigned char)(cb - 'A' + 'a');
        }
        if (ca != cb) {
            return 0;
        }
        if (ca == 0) {
            return 1;
        }
    }
}

static entry_t *find_iso_entry(const char *iso_rel)
{
    int i;
    for (i = 0; i < g_entry_count; ++i) {
        if (!g_entries[i].is_dir && ascii_case_eq(g_entries[i].iso, iso_rel)) {
            return &g_entries[i];
        }
    }
    return NULL;
}

/* ------------------------------------------------------------------ reading the index file */

static char *read_whole_file(const wchar_t *path, unsigned long long *out_len, DWORD *out_err)
{
    HANDLE h;
    LARGE_INTEGER size;
    char *buf;
    unsigned long long total = 0;

    *out_err = 0;
    h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        *out_err = GetLastError();
        return NULL;
    }
    if (!GetFileSizeEx(h, &size) || size.QuadPart <= 0 || size.QuadPart > (64 << 20)) {
        *out_err = GetLastError();
        CloseHandle(h);
        return NULL;
    }
    buf = (char *)malloc((size_t)size.QuadPart + 1);
    if (buf == NULL) {
        *out_err = ERROR_NOT_ENOUGH_MEMORY;
        CloseHandle(h);
        return NULL;
    }
    while (total < (unsigned long long)size.QuadPart) {
        DWORD want = (DWORD)((unsigned long long)size.QuadPart - total);
        DWORD got = 0;
        if (!ReadFile(h, buf + total, want, &got, NULL) || got == 0) {
            *out_err = GetLastError();
            free(buf);
            CloseHandle(h);
            return NULL;
        }
        total += got;
    }
    buf[total] = 0;
    CloseHandle(h);
    *out_len = total;
    return buf;
}

/* ------------------------------------------------------------------ drive discovery */

static wchar_t g_system_drive[8] = L"C:";

static const char *drive_type_name(UINT t)
{
    switch (t) {
    case DRIVE_UNKNOWN: return "unknown";
    case DRIVE_NO_ROOT_DIR: return "no-root";
    case DRIVE_REMOVABLE: return "removable";
    case DRIVE_FIXED: return "fixed";
    case DRIVE_REMOTE: return "remote";
    case DRIVE_CDROM: return "cdrom";
    case DRIVE_RAMDISK: return "ramdisk";
    default: return "?";
    }
}

/* One census line per drive, and whether its root can be listed at all.  This is the measurement
 * that says which letters the two F2FS partitions got, rather than a guess from the device order. */
static void census(void)
{
    DWORD mask = GetLogicalDrives();
    int i;
    for (i = 0; i < 26; ++i) {
        wchar_t root[4];
        UINT type;
        wchar_t label[64];
        wchar_t fs[32];
        DWORD serial = 0, maxlen = 0, flags = 0;
        BOOL volinfo;
        wchar_t search[8];
        WIN32_FIND_DATAW found;
        HANDLE h;
        int listable;

        if (!(mask & (1u << i))) {
            continue;
        }
        root[0] = (wchar_t)(L'A' + i);
        root[1] = L':';
        root[2] = L'\\';
        root[3] = 0;
        type = GetDriveTypeW(root);
        label[0] = 0;
        fs[0] = 0;
        volinfo = GetVolumeInformationW(root, label, 64, &serial, &maxlen, &flags, fs, 32);
        search[0] = root[0];
        search[1] = L':';
        search[2] = L'\\';
        search[3] = L'*';
        search[4] = 0;
        h = FindFirstFileW(search, &found);
        listable = (h != INVALID_HANDLE_VALUE);
        if (listable) {
            FindClose(h);
        }
        note("DRIVE %lc: type=%s volinfo=%d label=\"%ls\" fs=\"%ls\" listable=%d%s",
             root[0], drive_type_name(type), (int)volinfo, label, volinfo ? fs : L"",
             listable, (root[0] == g_system_drive[0]) ? " system=yes" : "");
    }
}

/* The probes below take ASCII relative paths, which is all they need. */
static int has_entry_ascii(const wchar_t *root, const char *rel)
{
    wchar_t path[PATH_CAP];
    DWORD attr;
    join_path(path, PATH_CAP, root, rel, 2);
    attr = GetFileAttributesW(path);
    return attr != INVALID_FILE_ATTRIBUTES;
}

static BOOL is_cd_with_index(const wchar_t *root)
{
    return GetDriveTypeW(root) == DRIVE_CDROM && has_entry_ascii(root, "index.txt");
}

static BOOL is_candidate_fixed(const wchar_t *root)
{
    return GetDriveTypeW(root) == DRIVE_FIXED && root[0] != g_system_drive[0];
}

/* Count fixed drives that are not the system drive; report each one's emptiness. */
static int choose_drive(int want_source_of_out, const wchar_t *exclude, wchar_t *out, size_t cap)
{
    int picked = 0;
    wchar_t chosen[4] = L"";
    int i;

    for (i = 0; i < 26; ++i) {
        wchar_t root[4];
        BOOL has_tree, empty;

        root[0] = (wchar_t)(L'A' + i);
        root[1] = L':';
        root[2] = L'\\';
        root[3] = 0;
        if (!is_candidate_fixed(root)) {
            continue;
        }
        if (exclude != NULL && exclude[0] == root[0]) {
            continue;
        }
        has_tree = has_entry_ascii(root, "many/small-0000.txt") && has_entry_ascii(root, "case/report.txt");
        empty = !has_entry_ascii(root, "many") && !has_entry_ascii(root, "case");
        note("CANDIDATE %lc: has_dataset_tree=%d looks_empty=%d", root[0], (int)has_tree, (int)empty);
        if (want_source_of_out) {
            if (has_tree && chosen[0] == 0) {
                chosen[0] = root[0];
                chosen[1] = L':';
                chosen[2] = 0;
                picked = 1;
            }
        } else {
            if (empty && chosen[0] == 0) {
                chosen[0] = root[0];
                chosen[1] = L':';
                chosen[2] = 0;
                picked = 1;
            }
        }
    }
    if (picked) {
        _snwprintf(out, cap, L"%ls", chosen);
    }
    return picked;
}

static int choose_cd(wchar_t *out, size_t cap)
{
    int i;
    for (i = 0; i < 26; ++i) {
        wchar_t root[4];
        root[0] = (wchar_t)(L'A' + i);
        root[1] = L':';
        root[2] = L'\\';
        root[3] = 0;
        if (is_cd_with_index(root)) {
            _snwprintf(out, cap, L"%ls", root);
            return 1;
        }
    }
    return 0;
}

/* ------------------------------------------------------------------ copying one file */

static unsigned long long g_bytes;
static unsigned long long g_files_ok;
static unsigned long long g_files_failed;
static unsigned long long g_dirs_ok;
static unsigned long long g_dirs_failed;
static unsigned long long g_checksum_mismatch;
static unsigned long long g_seteof_refused;

/* Open a file on the source media.  ISO9660 may hand the name back upper-cased and with a ";1"
 * version suffix, so both forms are tried; which one worked is reported, not hidden. */
static HANDLE open_source(const wchar_t *root, const char *iso_rel, const char **form, DWORD *err)
{
    wchar_t path[PATH_CAP];
    HANDLE h;
    char upper[PATH_CAP];
    size_t i, len;

    join_path(path, PATH_CAP, root, iso_rel, 2);
    h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
    if (h != INVALID_HANDLE_VALUE) {
        *form = "exact";
        return h;
    }
    *err = GetLastError();

    len = strlen(iso_rel);
    if (len + 1 < sizeof upper) {
        memcpy(upper, iso_rel, len + 1);
        for (i = 0; i < len; ++i) {
            if (upper[i] >= 'a' && upper[i] <= 'z') {
                upper[i] = (char)(upper[i] - 'a' + 'A');
            }
        }
        join_path(path, PATH_CAP, root, upper, 2);
        h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
        if (h != INVALID_HANDLE_VALUE) {
            *form = "upper";
            return h;
        }
        *err = GetLastError();
    }

    if (len + 3 < sizeof upper) {
        memcpy(upper, iso_rel, len);
        memcpy(upper + len, ";1", 3);
        join_path(path, PATH_CAP, root, upper, 2);
        h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN, NULL);
        if (h != INVALID_HANDLE_VALUE) {
            *form = "versioned";
            return h;
        }
        *err = GetLastError();
    }
    return INVALID_HANDLE_VALUE;
}

/* A content checksum, because a byte count cannot tell a correct copy from a copy of zeros.
 *
 * This is the hole the write-back round fell into: the driver published correct sizes with empty payloads, and
 * the probe reported 26 files ok because it only compared lengths.  CRC-32 is enough here -- the question is
 * "are these the same bytes", not "are these adversarial bytes". */
static unsigned crc32_update(unsigned crc, const unsigned char *p, size_t n)
{
    size_t i;
    int k;
    for (i = 0; i < n; ++i) {
        crc ^= p[i];
        for (k = 0; k < 8; ++k) {
            crc = (crc >> 1) ^ (0xEDB88320u & (unsigned)-(int)(crc & 1u));
        }
    }
    return crc;
}

/* The checksum of a whole file, read from the beginning.  Fails if the file cannot be rewound or read. */
static int crc32_of_handle(HANDLE h, char *buf, DWORD size, unsigned *out)
{
    LARGE_INTEGER zero;
    DWORD got = 0;
    unsigned crc = 0xFFFFFFFFu;
    zero.QuadPart = 0;
    if (!SetFilePointerEx(h, zero, NULL, FILE_BEGIN)) {
        return 0;
    }
    for (;;) {
        if (!ReadFile(h, buf, size, &got, NULL)) {
            /* **End of file is not an error on CDFS.**  Measured: reading past the end of a file on the
             * CD-ROM returns FALSE with ERROR_HANDLE_EOF (38), not a successful zero-byte read, so a
             * checksum that treats any failure as failure reports every source file as unhashable. */
            if (GetLastError() == ERROR_HANDLE_EOF) {
                break;
            }
            return 0;
        }
        if (got == 0) {
            break;
        }
        crc = crc32_update(crc, (const unsigned char *)buf, got);
    }
    *out = ~crc;
    return 1;
}

/* Read with rbuf-byte requests, write with wbuf-byte requests, then set the end of file exactly.
 * The staging buffer is the larger of the two, so a small read still produces a large write. */
static int copy_one(const wchar_t *src_root, const wchar_t *dst_root, const char *iso_rel,
                    const char *rel, unsigned long long expected, DWORD rbuf, DWORD wbuf,
                    char *buffer)
{
    HANDLE src, dst;
    const char *form = "?";
    DWORD err = 0;
    DWORD started = GetTickCount();
    unsigned long long written_total = 0;
    /* The source's checksum, taken **as the bytes are read** rather than by rewinding afterwards.  A second read
     * of the CD needs `SetFilePointerEx` to work on a CDFS handle, and when it does not the checksum silently
     * returns 0 -- which is how the previous version reported every file as unhashable with `win32=0`.  Taking it
     * in the copy costs nothing and cannot fail for a reason of its own. */
    unsigned src_crc = 0xFFFFFFFFu;
    size_t staged = 0;
    int failed = 0;
    const char *stage = "ok";

    src = open_source(src_root, iso_rel, &form, &err);
    if (src == INVALID_HANDLE_VALUE) {
        note("FILE FAIL rel=%s stage=open-src win32=%lu srcform=%s", rel,
             (unsigned long)err, form);
        ++g_files_failed;
        return 0;
    }

    {
        wchar_t path[PATH_CAP];
        join_path(path, PATH_CAP, dst_root, rel, 2);
        dst = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
        if (dst == INVALID_HANDLE_VALUE) {
            err = GetLastError();
            note("FILE FAIL rel=%s stage=create-dst win32=%lu", rel, (unsigned long)err);
            CloseHandle(src);
            ++g_files_failed;
            return 0;
        }
    }

    {
        LARGE_INTEGER src_size;
        src_size.QuadPart = 0;
        if (GetFileSizeEx(src, &src_size) && src_size.QuadPart > 0) {
            expected = (unsigned long long)src_size.QuadPart;
        }
    }
    for (;;) {
        DWORD got = 0;
        DWORD want;
        if (staged >= wbuf) {
            DWORD wrote = 0, off = 0;
            while (off < staged) {
                if (!WriteFile(dst, buffer + off, (DWORD)staged - off, &wrote, NULL) || wrote == 0) {
                    err = GetLastError();
                    failed = 1;
                    stage = "write";
                    break;
                }
                off += wrote;
            }
            if (failed) {
                break;
            }
            written_total += staged;
            staged = 0;
        }
        /* Never ask for more than the source has left: a 65536-byte request against a 65535-byte
         * file on the ReactOS CDFS source was measured failing with ERROR_NOACCESS (998). */
        if (expected != 0 && written_total + staged >= expected) {
            break;
        }
        want = rbuf;
        if (expected != 0 && expected - written_total - staged < (unsigned long long)want) {
            want = (DWORD)(expected - written_total - staged);
        }
        if (!ReadFile(src, buffer + staged, want, &got, NULL)) {
            err = GetLastError();
            failed = 1;
            stage = "read";
            break;
        }
        if (got == 0) {
            break;
        }
        src_crc = crc32_update(src_crc, (const unsigned char *)buffer + staged, got);
        staged += got;
    }

    if (!failed && staged > 0) {
        DWORD wrote = 0, off = 0;
        while (off < staged) {
            if (!WriteFile(dst, buffer + off, (DWORD)staged - off, &wrote, NULL) || wrote == 0) {
                err = GetLastError();
                failed = 1;
                stage = "write-tail";
                break;
            }
            off += wrote;
        }
        if (!failed) {
            written_total += staged;
        }
    }

    if (!failed) {
        /* SetEndOfFile sets the end of file to the *current position*.  The write path advances
         * that position, so by here it is exactly the number of bytes written: on a file whose
         * write extended the inode this is a no-op, and on one whose size did not grow it is the
         * extension SetEndOfFile exists for.  (Seeking first was measured to fail: the driver
         * refuses FILE_POSITION_INFORMATION with STATUS_INVALID_PARAMETER, win32=87, on every
         * file -- and seeking to zero before SetEndOfFile, the first version, truncated all 52
         * files of a subset run to 0 bytes.) */
        if (!SetEndOfFile(dst)) {
            DWORD eof_err = GetLastError();
            LARGE_INTEGER final_size;
            BOOL queried;
            final_size.QuadPart = -1;
            queried = GetFileSizeEx(dst, &final_size);
            /* **Where the refusal comes from, because win32=87 alone cannot say.**  `SetEndOfFile` is
             * built on the file position (`NtSetInformationFile` with the current position, or an
             * explicit `SetFilePointer` first), so a refusal can be the I/O manager's pre-check
             * rather than the driver's EndOfFile handler.  Asking for the position separates the
             * two: a failed seek with 87 means the failure is upstream of the driver's handler, and
             * a working seek with a failing retry means the handler itself refused.  Both are
             * recorded, with the position and whether a second attempt behaves differently. */
            LARGE_INTEGER zero_pos, at;
            DWORD seek_err = 0, retry_err = 0;
            BOOL seek_ok, retry_ok;
            zero_pos.QuadPart = 0;
            at.QuadPart = -1;
            seek_ok = SetFilePointerEx(dst, zero_pos, &at, FILE_CURRENT);
            if (!seek_ok) {
                seek_err = GetLastError();
            }
            retry_ok = SetEndOfFile(dst);
            if (!retry_ok) {
                retry_err = GetLastError();
            }
            note("FILE WARN rel=%s stage=set-eof win32=%lu size_query=%s answered=%lld written=%llu "
                 "seek=%s seek_err=%lu pos=%lld retry=%s retry_err=%lu",
                 rel, (unsigned long)eof_err, queried ? "ok" : "failed",
                 (long long)final_size.QuadPart, written_total, seek_ok ? "ok" : "failed",
                 (unsigned long)seek_err, (long long)at.QuadPart, retry_ok ? "ok" : "failed",
                 (unsigned long)retry_err);
            ++g_seteof_refused;
        }
    }

    CloseHandle(src);
    if (!CloseHandle(dst) && !failed) {
        err = GetLastError();
        failed = 1;
        stage = "close-dst";
    }

    /* **Compare the bytes, not just the length.**  The destination is reopened read-only after its write handle
     * is closed (the create asked for share mode 0, so the handles cannot coexist).  A mismatch here is the
     * failure this probe could not see before: same size, different content. */
    if (!failed) {
        wchar_t rpath[PATH_CAP];
        HANDLE back = INVALID_HANDLE_VALUE;
        /* **No `src_crc` here.**  Declaring one shadowed the checksum accumulated during the copy, so the
         * comparison ran `~0` against the destination's real CRC and every file failed -- including the
         * zero-byte one, where both sides are zero and cannot differ.  A shadowing declaration inside the block
         * that uses it is the kind of mistake no compiler warns about and no review catches, which is why the
         * empty file is the check's own canary: it must always pass. */
        unsigned dst_crc = 0;
        join_path(rpath, PATH_CAP, dst_root, rel, 2);
        back = CreateFileW(rpath, GENERIC_READ, 0, NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
        if (back == INVALID_HANDLE_VALUE) {
            err = GetLastError();
            failed = 1;
            stage = "reopen-read";
        } else if (!crc32_of_handle(back, buffer, wbuf, &dst_crc)) {
            failed = 1;
            stage = "hash-dst";
        } else if (~src_crc != dst_crc) {
            failed = 1;
            stage = "content";
            note("FILE CONTENT rel=%s src_crc=%08x dst_crc=%08x bytes=%llu", rel, ~src_crc, dst_crc,
                 written_total);
        }
        if (back != INVALID_HANDLE_VALUE) {
            CloseHandle(back);
        }
    }

    {
        DWORD elapsed = GetTickCount() - started;
        if (failed) {
            note("FILE FAIL rel=%s stage=%s win32=%lu written=%llu", rel, stage,
                 (unsigned long)err, written_total);
            ++g_files_failed;
        } else if (expected != 0 && written_total != expected) {
            note("FILE FAIL rel=%s stage=size written=%llu expected=%llu win32=0", rel,
                 written_total, expected);
            ++g_files_failed;
        } else {
            note("FILE ok rel=%s src=%s bytes=%llu ms=%lu", rel, form, written_total,
                 (unsigned long)elapsed);
            g_bytes += written_total;
            ++g_files_ok;
        }
    }
    return failed;
}

/* The search string for one directory: <root>\<rel>\*, long form only when it must be. */
static void copy_rel(wchar_t *out, size_t cap, const wchar_t *root, const char *rel)
{
    char pattern[PATH_CAP];
    _snprintf(pattern, sizeof pattern, "%s%s*", rel[0] ? rel : "", rel[0] ? "/" : "");
    join_path(out, cap, root, pattern, 2);
}

/* ------------------------------------------------------------------ walking a tree */

typedef struct {
    const wchar_t *src_root;   /* in: the CD   out: the source volume */
    const wchar_t *dst_root;   /* always the destination volume */
    DWORD rbuf, wbuf;
    char *buffer;
    int from_iso;              /* 1: translate names through the index (CD -> volume) */
    int create_dirs;           /* 1: create every directory the walk sees */
} walk_t;

/* Returns 0 on success.  `rel` uses '/' and is the path as the source names it. */
static void walk(walk_t *w, const char *rel, int depth);

static void walk_entry(walk_t *w, const char *rel_dir, const wchar_t *name, DWORD attributes,
                       int depth)
{
    char rel_child[PATH_CAP];
    char name_utf8[PATH_CAP];
    size_t n;

    if (!wide_to_utf8(name, name_utf8, sizeof name_utf8)) {
        note("FILE FAIL rel=%s stage=name win32=%lu", rel_dir, (unsigned long)GetLastError());
        ++g_files_failed;
        return;
    }
    n = (size_t)_snprintf(rel_child, sizeof rel_child, "%s%s%s", rel_dir,
                          rel_dir[0] == 0 ? "" : "/", name_utf8);
    if (n == 0 || n >= sizeof rel_child - 1) {
        note("FILE FAIL rel=%s name=%s stage=path-too-long", rel_dir, name_utf8);
        ++g_files_failed;
        return;
    }
    if (attributes & FILE_ATTRIBUTE_DIRECTORY) {
        if (w->create_dirs) {
            int err = make_dir(w->dst_root, rel_child);
            if (err != 0) {
                note("DIR FAIL rel=%s win32=%d", rel_child, err);
                ++g_dirs_failed;
            } else {
                ++g_dirs_ok;
            }
        }
        if (depth < MAX_DEPTH) {
            walk(w, rel_child, depth + 1);
        }
        return;
    }

    if (w->from_iso) {
        entry_t *e = find_iso_entry(rel_child);
        if (e == NULL) {
            /* index.txt and manifest.sha256 live on the media and are not part of the dataset. */
            note("SKIP rel=%s reason=not-in-index", rel_child);
            return;
        }
        {
            int err = ensure_dirs(w->dst_root, e->rel);
            if (err != 0) {
                note("FILE FAIL rel=%s stage=mkdir-parent win32=%d", e->rel, err);
                ++g_files_failed;
                return;
            }
            copy_one(w->src_root, w->dst_root, rel_child, e->rel, e->size, w->rbuf, w->wbuf,
                     w->buffer);
        }
    } else {
        /* The names are real on this volume: keep them and create the same tree. */
        copy_one(w->src_root, w->dst_root, rel_child, rel_child, 0, w->rbuf, w->wbuf, w->buffer);
    }
}

static void walk(walk_t *w, const char *rel, int depth)
{
    wchar_t search[PATH_CAP];
    WIN32_FIND_DATAW found;
    HANDLE h;

    copy_rel(search, PATH_CAP, w->src_root, rel);

    h = FindFirstFileW(search, &found);
    if (h == INVALID_HANDLE_VALUE) {
        note("DIR FAIL rel=%s stage=find-first win32=%lu", rel, (unsigned long)GetLastError());
        if (depth > 0) {
            ++g_dirs_failed;
        }
        return;
    }
    do {
        if (found.cFileName[0] == L'.' &&
            (found.cFileName[1] == 0 || (found.cFileName[1] == L'.' && found.cFileName[2] == 0))) {
            continue;
        }
        walk_entry(w, rel, found.cFileName, found.dwFileAttributes, depth);
    } while (FindNextFileW(h, &found));
    {
        DWORD err = GetLastError();
        if (err != ERROR_NO_MORE_FILES) {
            note("DIR FAIL rel=%s stage=find-next win32=%lu", rel, (unsigned long)err);
            if (depth > 0) {
                ++g_dirs_failed;
            }
        }
    }
    FindClose(h);
}

/* ------------------------------------------------------------------ phases */

static void system_drive(void)
{
    wchar_t value[16];
    DWORD n;
    g_system_drive[0] = L'C';
    g_system_drive[1] = L':';
    g_system_drive[2] = 0;
    n = GetEnvironmentVariableW(L"SystemDrive", value, 16);
    if (n >= 2 && value[1] == L':') {
        g_system_drive[0] = value[0];
        g_system_drive[1] = L':';
        g_system_drive[2] = 0;
    }
}

static int resolve(const char *arg, int want_cd, int want_out_source, const wchar_t *exclude,
                   wchar_t *out, size_t cap, const char *what)
{
    if (arg != NULL && arg[0] != 0 && _stricmp(arg, "auto") != 0) {
        wchar_t wide[16];
        if (!utf8_to_wide(arg, wide, 16) || wide[0] == 0) {
            note("RESOLVE %s: cannot use \"%s\"", what, arg);
            return 0;
        }
        if (wide[1] != L':' || (wide[2] != 0 && wide[2] != L'\\')) {
            note("RESOLVE %s: \"%s\" is not a drive root", what, arg);
            return 0;
        }
        wide[2] = 0;
        _snwprintf(out, cap, L"%ls", wide);
        note("RESOLVE %s=%ls (explicit)", what, out);
        return 1;
    }
    if (want_cd) {
        if (!choose_cd(out, cap)) {
            note("RESOLVE %s: no CD-ROM carries index.txt", what);
            return 0;
        }
    } else if (!choose_drive(want_out_source, exclude, out, cap)) {
        note("RESOLVE %s: no fixed drive matched", what);
        return 0;
    }
    note("RESOLVE %s=%ls (auto)", what, out);
    return 1;
}

static int run_probe(void)
{
    note("PROBE start");
    system_drive();
    note("SYSDRIVE %ls", g_system_drive);
    census();
    {
        wchar_t cd[4];
        char *index;
        unsigned long long len = 0;
        DWORD err = 0;
        wchar_t path[PATH_CAP];
        if (choose_cd(cd, 4)) {
            note("PROBE cd-with-index=%ls", cd);
            _snwprintf(path, PATH_CAP, L"%ls\\index.txt", cd);
            index = read_whole_file(path, &len, &err);
            if (index != NULL) {
                int parsed = parse_index(index, len);
                note("PROBE index bytes=%llu parse=%d entries=%d", len, parsed, g_entry_count);
                free(index);
            } else {
                note("PROBE index unreadable win32=%lu", (unsigned long)err);
            }
        } else {
            note("PROBE no CD carries index.txt");
        }
    }
    /* COM1 is tested last and reported: if the kernel debugger owns the UART this is where it
     * shows, after the log that says so is already on disk. */
    g_com = CreateFileW(L"COM1", GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
    if (g_com == INVALID_HANDLE_VALUE) {
        note("PROBE com1=unavailable win32=%lu", (unsigned long)GetLastError());
    } else {
        COMMTIMEOUTS timeouts;
        memset(&timeouts, 0, sizeof timeouts);
        timeouts.WriteTotalTimeoutConstant = 20;
        SetCommTimeouts(g_com, &timeouts);
        note("PROBE com1=open");
        com_write("PROBE COM1 OK\r\n", 14);
        note("PROBE com1=written");
    }
    note("SUMMARY phase=probe files=0 ok=0 failed=0 dirs=0 bytes=0 seconds=0");
    note("TORTURE-DONE phase=probe token=%s result=ok", g_token);
    log_close();
    return 0;
}

/* ------------------------------------------------------------------ read-write, as a program does it */
/*
 * **The copy above only ever CREATE_ALWAYS's a new file, and that is a blind spot that cost real defects.**
 * An ordinary program opens an *existing* file, seeks, overwrites part of it, appends, truncates it and
 * deletes it. None of that was measured, so two defects lived through nineteen "26 of 26" rounds: a
 * `SetEndOfFile` that zero-filled the file it had just written, and a size query that answered the length
 * from create time. Both make a filesystem useless for writing, and neither can be seen by copying new
 * files in and reading them back.
 *
 * This runs on the volume under test, in a directory it removes again, so the copy's own verification is
 * unaffected. Every step is compared against the bytes it should hold -- a length alone would have passed
 * the zeroing.
 */
static unsigned g_rw_ok;
static unsigned g_rw_failed;

static void rw_note(int ok, const char *stage, const char *rel, const char *detail, DWORD win32)
{
    if (ok) {
        ++g_rw_ok;
        note("RW ok stage=%s rel=%s %s", stage, rel, detail);
    } else {
        ++g_rw_failed;
        note("RW FAIL stage=%s rel=%s %s win32=%lu", stage, rel, detail, (unsigned long)win32);
    }
}

/* A seed-dependent byte sequence: a stale or zeroed block cannot match it by luck, and two steps cannot
 * match each other. */
static void rw_fill(unsigned char *p, size_t n, unsigned seed)
{
    size_t i;
    unsigned x = seed * 2654435761u + 1u;
    for (i = 0; i < n; ++i) {
        x = x * 1103515245u + 12345u;
        p[i] = (unsigned char)((x >> 16) & 0xff);
    }
}

/* Opens a file for writing, emptying nothing: the shape an ordinary program uses to modify a file. */
static HANDLE rw_open_write(const wchar_t *path, DWORD disposition)
{
    return CreateFileW(path, GENERIC_READ | GENERIC_WRITE, 0, NULL, disposition,
                       FILE_ATTRIBUTE_NORMAL, NULL);
}

static int rw_write_at(HANDLE h, LONGLONG at, const unsigned char *p, DWORD n)
{
    LARGE_INTEGER pos;
    DWORD wrote = 0;
    pos.QuadPart = at;
    if (!SetFilePointerEx(h, pos, NULL, FILE_BEGIN)) {
        return 0;
    }
    return WriteFile(h, p, n, &wrote, NULL) && wrote == n;
}

/* Reads the whole file into buf and reports how many bytes arrived.  The handle must be closed first:
 * the probe opens with share mode 0, so a read handle cannot coexist with the write handle. */
static int rw_read_all(const wchar_t *path, unsigned char *buf, DWORD cap, DWORD *got)
{
    HANDLE h = CreateFileW(path, GENERIC_READ, 0, NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    DWORD total = 0;
    int ok = 1;
    if (h == INVALID_HANDLE_VALUE) {
        return 0;
    }
    while (total < cap) {
        DWORD n = 0;
        if (!ReadFile(h, buf + total, cap - total, &n, NULL)) {
            ok = 0;
            break;
        }
        if (n == 0) {
            break;
        }
        total += n;
    }
    CloseHandle(h);
    *got = total;
    return ok;
}

static LONGLONG rw_size(const wchar_t *path)
{
    HANDLE h = CreateFileW(path, GENERIC_READ, 0, NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    LARGE_INTEGER size;
    if (h == INVALID_HANDLE_VALUE) {
        return -1;
    }
    size.QuadPart = -1;
    if (!GetFileSizeEx(h, &size)) {
        size.QuadPart = -1;
    }
    CloseHandle(h);
    return size.QuadPart;
}

/* **Byte-range locks are per process, so a second handle in the same process is not refused by NT.**
 * The lock package records `IoGetRequestorProcess(Irp)` and allows the owner's own I/O with the owner's
 * key (`ntoskrnl/fsrtl/filelock.c:700-743`, `775-777`, `816-819`), which is what makes a lock a promise
 * between processes rather than between handles.  So the conflict half of the lock exercise has to run
 * in *another process*: the probe re-launches itself in this mode, and the exit code is the verdict.
 *
 *   torture lockprobe read  <path> <at> <len>   exit 0 = read succeeded, 33 = ERROR_LOCK_VIOLATION
 *   torture lockprobe write <path> <at> <len>   exit 0 = write succeeded, 33 = refused
 *   torture lockprobe lock  <path> <at> <len>   exit 0 = exclusive lock granted, 33 = refused
 *
 * Any other code is a setup failure, and the parent reports it rather than reading it as a verdict. */
static int lock_probe_main(const char *mode, const wchar_t *path, LONGLONG at, DWORD len)
{
    HANDLE h;
    OVERLAPPED ov;
    LARGE_INTEGER pos;
    unsigned char buf[16];
    DWORD got = 0;
    DWORD err = 0;

    if (len == 0 || len > sizeof buf) {
        return 1;
    }
    memset(&ov, 0, sizeof ov);
    ov.Offset = (DWORD)(at & 0xffffffffu);
    ov.OffsetHigh = (DWORD)((unsigned long long)at >> 32);
    h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                    OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        return 2;
    }
    pos.QuadPart = at;
    if (_stricmp(mode, "lock") == 0) {
        if (LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, len, 0, &ov)) {
            UnlockFileEx(h, 0, len, 0, &ov);
            CloseHandle(h);
            return 0;
        }
        err = GetLastError();
    } else if (_stricmp(mode, "read") == 0) {
        SetFilePointerEx(h, pos, NULL, FILE_BEGIN);
        if (ReadFile(h, buf, len, &got, NULL)) {
            CloseHandle(h);
            return 0;
        }
        err = GetLastError();
    } else if (_stricmp(mode, "write") == 0) {
        memset(buf, 0x55, sizeof buf);
        SetFilePointerEx(h, pos, NULL, FILE_BEGIN);
        if (WriteFile(h, buf, len, &got, NULL)) {
            CloseHandle(h);
            return 0;
        }
        err = GetLastError();
    } else {
        CloseHandle(h);
        return 1;
    }
    CloseHandle(h);
    return (int)err;
}

/* Runs one probe child and returns its exit code, or (DWORD)-1 when it could not be started. */
static DWORD run_lock_child(const wchar_t *exe, const char *mode, const wchar_t *path, LONGLONG at, DWORD len)
{
    wchar_t cmd[PATH_CAP * 2];
    wchar_t wmode[16];
    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    DWORD code = (DWORD)-1;

    _snwprintf(wmode, 16, L"%hs", mode);
    _snwprintf(cmd, PATH_CAP * 2, L"\"%ls\" lockprobe %ls \"%ls\" %lld %lu", exe, wmode, path,
               (long long)at, (unsigned long)len);
    memset(&si, 0, sizeof si);
    si.cb = sizeof si;
    if (!CreateProcessW(exe, cmd, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) {
        return (DWORD)-1;
    }
    WaitForSingleObject(pi.hProcess, 60000);
    GetExitCodeProcess(pi.hProcess, &code);
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return code;
}

/* One cross-process row: 0 = the child succeeded, ERROR_LOCK_VIOLATION = it was refused, anything else
 * is a setup failure and is reported as such rather than folded into a pass. */
static void lock_row(const wchar_t *exe, const char *mode, const wchar_t *path, LONGLONG at, DWORD len,
                     int want_allowed, const char *stage, const char *rel)
{
    DWORD code = run_lock_child(exe, mode, path, at, len);
    int allowed = (code == 0);
    int refused = (code == (DWORD)ERROR_LOCK_VIOLATION);
    int ok = (want_allowed ? allowed : refused);
    char detail[160];

    if (code == (DWORD)-1) {
        rw_note(0, stage, rel, "the probe child could not be started", 0);
        return;
    }
    if (!ok) {
        _snprintf(detail, sizeof detail, "child %s win32=%lu (wanted %s)", mode, (unsigned long)code,
                  want_allowed ? "allowed" : "ERROR_LOCK_VIOLATION");
    } else {
        _snprintf(detail, sizeof detail, "in another process: %s %s", mode,
                  want_allowed ? "allowed" : "refused with ERROR_LOCK_VIOLATION");
    }
    rw_note(ok, stage, rel, detail, ok ? 0 : code);
}

/* Compares the file against want[0..want_len) and, in the same call, against the size a query reports. */
static void rw_check(const wchar_t *path, const char *rel, const char *stage,
                     const unsigned char *want, DWORD want_len)
{
    unsigned char *got = (unsigned char *)malloc(65536 + 4096);
    DWORD n = 0;
    LONGLONG reported;
    int ok;

    if (got == NULL) {
        rw_note(0, stage, rel, "no memory", 0);
        return;
    }
    if (!rw_read_all(path, got, 65536 + 4096, &n)) {
        rw_note(0, stage, rel, "reopen-read failed", (DWORD)GetLastError());
        free(got);
        return;
    }
    reported = rw_size(path);
    ok = (n == want_len) && (memcmp(got, want, want_len) == 0) && (reported == (LONGLONG)want_len);
    if (ok) {
        char detail[160];
        _snprintf(detail, sizeof detail, "bytes=%lu size_query=%lld", (unsigned long)n,
                  (long long)reported);
        rw_note(1, stage, rel, detail, 0);
    } else if (memcmp(got, want, want_len) != 0) {
        /* Say *where* they differ: a length-only report is exactly what let the zeroing through. */
        size_t k = 0;
        while (k < want_len && k < n && got[k] == want[k]) {
            ++k;
        }
        {
            char detail[200];
            _snprintf(detail, sizeof detail,
                      "content differs at byte %lu (read %lu of %lu, size_query=%lld, "
                      "got=%02x%02x%02x%02x want=%02x%02x%02x%02x)",
                      (unsigned long)k, (unsigned long)n, (unsigned long)want_len,
                      (long long)reported,
                      got[0], got[1], got[2], got[3], want[0], want[1], want[2], want[3]);
            rw_note(0, stage, rel, detail, 0);
        }
    } else {
        char detail[200];
        _snprintf(detail, sizeof detail, "size mismatch read=%lu want=%lu size_query=%lld",
                  (unsigned long)n, (unsigned long)want_len, (long long)reported);
        rw_note(0, stage, rel, detail, 0);
    }
    free(got);
}

/*
 * The sequence, in the order a program would do it.  `want` carries what the file must hold at each step,
 * so each step is checked against the *previous* steps' effects as well as its own.
 */
static void rw_exercise(const wchar_t *dst)
{
    unsigned char *w1 = (unsigned char *)malloc(8192);
    unsigned char *w2 = (unsigned char *)malloc(4096);
    unsigned char *w3 = (unsigned char *)malloc(4096);
    unsigned char *w4 = (unsigned char *)malloc(100);
    unsigned char *want = (unsigned char *)malloc(12288 + 4096);
    wchar_t a[PATH_CAP];
    wchar_t b[PATH_CAP];
    HANDLE h;
    DWORD win32 = 0;
    int ok;

    if (w1 == NULL || w2 == NULL || w3 == NULL || w4 == NULL || want == NULL) {
        note("RW FAIL stage=setup detail=no-memory");
        ++g_rw_failed;
        goto done;
    }
    rw_fill(w1, 8192, 0x11);
    rw_fill(w2, 4096, 0x22);
    rw_fill(w3, 4096, 0x33);
    rw_fill(w4, 100, 0x44);

    if (make_dir(dst, "rw") != 0) {
        rw_note(0, "mkdir", "rw", "cannot create the directory", (DWORD)GetLastError());
        goto done;
    }
    join_path(a, PATH_CAP, dst, "rw/a.bin", 2);
    join_path(b, PATH_CAP, dst, "rw/b.bin", 2);

    /* 1. create and write 8192 bytes. */
    h = rw_open_write(a, CREATE_ALWAYS);
    if (h == INVALID_HANDLE_VALUE) {
        rw_note(0, "create", "rw/a.bin", "create failed", (DWORD)GetLastError());
        goto cleanup;
    }
    ok = rw_write_at(h, 0, w1, 8192);
    win32 = ok ? 0 : GetLastError();
    CloseHandle(h);
    rw_note(ok, "write", "rw/a.bin", ok ? "8192 bytes at 0" : "write failed", win32);
    memcpy(want, w1, 8192);
    rw_check(a, "rw/a.bin", "read-after-write", want, 8192);

    /* 2. **overwrite** the second half of the existing file. */
    h = rw_open_write(a, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) {
        rw_note(0, "reopen-write", "rw/a.bin", "cannot reopen an existing file for writing",
                (DWORD)GetLastError());
        goto cleanup;
    }
    ok = rw_write_at(h, 4096, w2, 4096);
    win32 = ok ? 0 : GetLastError();
    CloseHandle(h);
    rw_note(ok, "overwrite", "rw/a.bin", ok ? "4096 bytes at 4096" : "write failed", win32);
    memcpy(want + 4096, w2, 4096);
    rw_check(a, "rw/a.bin", "read-after-overwrite", want, 8192);

    /* 3. **append** past the end, the way a log file grows. */
    h = rw_open_write(a, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) {
        rw_note(0, "reopen-append", "rw/a.bin", "cannot reopen", (DWORD)GetLastError());
        goto cleanup;
    }
    {
        LARGE_INTEGER zero, at;
        zero.QuadPart = 0;
        at.QuadPart = 0;
        ok = SetFilePointerEx(h, zero, &at, FILE_END) && rw_write_at(h, at.QuadPart, w3, 4096);
    }
    win32 = ok ? 0 : GetLastError();
    CloseHandle(h);
    rw_note(ok, "append", "rw/a.bin", ok ? "4096 bytes at end" : "append failed", win32);
    memcpy(want + 8192, w3, 4096);
    rw_check(a, "rw/a.bin", "read-after-append", want, 12288);

    /* 4. **truncate** to a length in the middle of a block boundary. */
    h = rw_open_write(a, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) {
        rw_note(0, "reopen-truncate", "rw/a.bin", "cannot reopen", (DWORD)GetLastError());
        goto cleanup;
    }
    {
        LARGE_INTEGER pos;
        pos.QuadPart = 5000;
        ok = SetFilePointerEx(h, pos, NULL, FILE_BEGIN) && SetEndOfFile(h);
    }
    win32 = ok ? 0 : GetLastError();
    CloseHandle(h);
    rw_note(ok, "truncate", "rw/a.bin", ok ? "end of file set to 5000" : "truncate failed", win32);
    rw_check(a, "rw/a.bin", "read-after-truncate", want, 5000);

    /* 5. **truncate to zero, then write again** -- the shape that destroyed files when SetEndOfFile
     *    decided the current length from a stale mount. */
    h = rw_open_write(a, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) {
        rw_note(0, "reopen-zero", "rw/a.bin", "cannot reopen", (DWORD)GetLastError());
        goto cleanup;
    }
    {
        LARGE_INTEGER zero;
        zero.QuadPart = 0;
        ok = SetFilePointerEx(h, zero, NULL, FILE_BEGIN) && SetEndOfFile(h);
    }
    win32 = ok ? 0 : GetLastError();
    if (ok) {
        ok = rw_write_at(h, 0, w4, 100);
        win32 = ok ? 0 : GetLastError();
    }
    CloseHandle(h);
    rw_note(ok, "truncate-to-zero-and-write", "rw/a.bin", ok ? "0 then 100 bytes" : "failed", win32);
    rw_check(a, "rw/a.bin", "read-after-zero-rewrite", w4, 100);

    /* 6. **rename** an existing file, and keep reading it. */
    if (MoveFileExW(a, b, MOVEFILE_REPLACE_EXISTING)) {
        rw_note(1, "rename", "rw/a.bin -> rw/b.bin", "renamed", 0);
        rw_check(b, "rw/b.bin", "read-after-rename", w4, 100);
    } else {
        rw_note(0, "rename", "rw/a.bin -> rw/b.bin", "rename failed", (DWORD)GetLastError());
    }

    /* 7. **delete** it, and require that it is gone. */
    if (DeleteFileW(b)) {
        HANDLE gone = CreateFileW(b, GENERIC_READ, 0, NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
        if (gone == INVALID_HANDLE_VALUE) {
            rw_note(1, "delete", "rw/b.bin", "deleted, and reopening it fails", 0);
        } else {
            CloseHandle(gone);
            rw_note(0, "delete", "rw/b.bin", "deleted but still opens", 0);
        }
    } else {
        rw_note(0, "delete", "rw/b.bin", "delete failed", (DWORD)GetLastError());
    }

    /* 8. **append mode**, which is a different open (`FILE_APPEND_DATA`) and a different write path:
     *    the operating system, not the caller, decides the offset. */
    {
        wchar_t c2[PATH_CAP];
        unsigned char *w5 = (unsigned char *)malloc(200);
        join_path(c2, PATH_CAP, dst, "rw/c.bin", 2);
        if (w5 == NULL) {
            rw_note(0, "append-mode-setup", "rw/c.bin", "no memory", 0);
        } else {
            HANDLE a2 = CreateFileW(c2, FILE_APPEND_DATA, 0, NULL, CREATE_ALWAYS,
                                    FILE_ATTRIBUTE_NORMAL, NULL);
            int wrote_all = 0;
            rw_fill(w5, 200, 0x55);
            if (a2 == INVALID_HANDLE_VALUE) {
                rw_note(0, "append-mode-open", "rw/c.bin", "cannot open with FILE_APPEND_DATA",
                        (DWORD)GetLastError());
            } else {
                DWORD n1 = 0, n2 = 0;
                /* **No seek here**: that is the point of append mode. */
                wrote_all = WriteFile(a2, w5, 200, &n1, NULL) && n1 == 200 &&
                            WriteFile(a2, w5, 200, &n2, NULL) && n2 == 200;
                win32 = wrote_all ? 0 : GetLastError();
                CloseHandle(a2);
                rw_note(wrote_all, "append-mode-write", "rw/c.bin",
                        wrote_all ? "two 200-byte writes with no seek" : "write failed", win32);
                memcpy(want, w5, 200);
                memcpy(want + 200, w5, 200);
                rw_check(c2, "rw/c.bin", "read-after-append-mode", want, 400);
            }
            free(w5);
        }
    }

    /* 9. **CREATE_ALWAYS on a file that already exists**: the truncating open every "save" uses. */
    {
        wchar_t c2[PATH_CAP];
        unsigned char *w6 = (unsigned char *)malloc(50);
        join_path(c2, PATH_CAP, dst, "rw/c.bin", 2);
        if (w6 == NULL) {
            rw_note(0, "truncate-open-setup", "rw/c.bin", "no memory", 0);
        } else {
            rw_fill(w6, 50, 0x66);
            h = rw_open_write(c2, CREATE_ALWAYS);
            if (h == INVALID_HANDLE_VALUE) {
                rw_note(0, "truncate-open", "rw/c.bin", "CREATE_ALWAYS on an existing file failed",
                        (DWORD)GetLastError());
            } else {
                ok = rw_write_at(h, 0, w6, 50);
                win32 = ok ? 0 : GetLastError();
                CloseHandle(h);
                rw_note(ok, "truncate-open", "rw/c.bin",
                        ok ? "CREATE_ALWAYS emptied it, then 50 bytes" : "write failed", win32);
                rw_check(c2, "rw/c.bin", "read-after-truncate-open", w6, 50);
            }
            free(w6);
        }
    }

    /* 10. **rename over an existing target** -- the atomic-save idiom: write a temporary file, then move
     *     it onto the real name with MOVEFILE_REPLACE_EXISTING. */
    {
        wchar_t c2[PATH_CAP];
        wchar_t d2[PATH_CAP];
        unsigned char *w7 = (unsigned char *)malloc(10);
        join_path(c2, PATH_CAP, dst, "rw/c.bin", 2);
        join_path(d2, PATH_CAP, dst, "rw/d.bin", 2);
        if (w7 == NULL) {
            rw_note(0, "rename-replace-setup", "rw/d.bin", "no memory", 0);
        } else {
            rw_fill(w7, 10, 0x77);
            h = rw_open_write(d2, CREATE_ALWAYS);
            if (h == INVALID_HANDLE_VALUE) {
                rw_note(0, "create-target", "rw/d.bin", "create failed", (DWORD)GetLastError());
            } else {
                rw_write_at(h, 0, w7, 10);
                CloseHandle(h);
                if (MoveFileExW(c2, d2, MOVEFILE_REPLACE_EXISTING)) {
                    unsigned char *w8 = (unsigned char *)malloc(50);
                    rw_note(1, "rename-replace", "rw/c.bin -> rw/d.bin", "replaced the existing target", 0);
                    if (w8 != NULL) {
                        /* The source name must be gone, and the target must hold the *source's* bytes:
                         * that is what makes this a replace rather than a delete of the destination. */
                        HANDLE src = CreateFileW(c2, GENERIC_READ, 0, NULL, OPEN_EXISTING,
                                                 FILE_ATTRIBUTE_NORMAL, NULL);
                        if (src != INVALID_HANDLE_VALUE) {
                            CloseHandle(src);
                            rw_note(0, "rename-replace", "rw/c.bin",
                                    "the source name still exists after the replace", 0);
                        }
                        rw_fill(w8, 50, 0x66);
                        rw_check(d2, "rw/d.bin", "read-after-rename-replace", w8, 50);
                        free(w8);
                    }
                } else {
                    rw_note(0, "rename-replace", "rw/c.bin -> rw/d.bin",
                            "MOVEFILE_REPLACE_EXISTING failed", (DWORD)GetLastError());
                }
            }
            free(w7);
        }
    }

    /* 11. **move across directories**, then a directory that must refuse to be removed while non-empty
     *     and accept once it is -- the temp-directory lifecycle an installer uses. */
    {
        wchar_t sub[PATH_CAP];
        wchar_t d2[PATH_CAP];
        wchar_t e2[PATH_CAP];
        if (make_dir(dst, "rw2") != 0) {
            rw_note(0, "mkdir2", "rw2", "cannot create the second directory", (DWORD)GetLastError());
        } else {
            join_path(sub, PATH_CAP, dst, "rw2/e.bin", 2);
            join_path(d2, PATH_CAP, dst, "rw/d.bin", 2);
            join_path(e2, PATH_CAP, dst, "rw2", 2);
            if (MoveFileW(d2, sub)) {
                rw_note(1, "move-across-directories", "rw/d.bin -> rw2/e.bin", "moved", 0);
                {
                    unsigned char *w10 = (unsigned char *)malloc(50);
                    if (w10 != NULL) {
                        rw_fill(w10, 50, 0x66);
                        rw_check(sub, "rw2/e.bin", "read-after-move", w10, 50);
                        free(w10);
                    }
                }
                if (RemoveDirectoryW(e2)) {
                    rw_note(0, "rmdir-nonempty", "rw2",
                            "removed a directory that still holds a file", 0);
                } else {
                    rw_note(1, "rmdir-nonempty", "rw2",
                            "refused a non-empty directory, as it must", (DWORD)GetLastError());
                }
                if (DeleteFileW(sub)) {
                    rw_note(1, "delete-moved", "rw2/e.bin", "deleted", 0);
                    if (RemoveDirectoryW(e2)) {
                        rw_note(1, "rmdir-empty", "rw2", "removed the empty directory", 0);
                    } else {
                        rw_note(0, "rmdir-empty", "rw2", "removing an empty directory failed",
                                (DWORD)GetLastError());
                    }
                } else {
                    rw_note(0, "delete-moved", "rw2/e.bin", "delete failed", (DWORD)GetLastError());
                }
            } else {
                rw_note(0, "move-across-directories", "rw/d.bin -> rw2/e.bin", "move failed",
                        (DWORD)GetLastError());
            }
        }
    }

    /* 12. **CopyFileW**, which is how installers and shells duplicate a file, and which walks several
     *     of the operations above in one call. */
    {
        wchar_t src2[PATH_CAP], dst2[PATH_CAP];
        unsigned char *w11 = (unsigned char *)malloc(3000);
        join_path(src2, PATH_CAP, dst, "rw/copysrc.bin", 2);
        join_path(dst2, PATH_CAP, dst, "rw/copydst.bin", 2);
        if (w11 == NULL) {
            rw_note(0, "copyfile-setup", "rw/copysrc.bin", "no memory", 0);
        } else {
            rw_fill(w11, 3000, 0x88);
            h = rw_open_write(src2, CREATE_ALWAYS);
            if (h == INVALID_HANDLE_VALUE) {
                rw_note(0, "copyfile-setup", "rw/copysrc.bin", "cannot create the source",
                        (DWORD)GetLastError());
            } else {
                ok = rw_write_at(h, 0, w11, 3000);
                CloseHandle(h);
                if (!ok) {
                    rw_note(0, "copyfile-setup", "rw/copysrc.bin", "cannot write the source", 0);
                } else if (CopyFileW(src2, dst2, FALSE)) {
                    rw_note(1, "copyfile", "rw/copysrc.bin -> rw/copydst.bin", "copied", 0);
                    rw_check(dst2, "rw/copydst.bin", "read-after-copyfile", w11, 3000);
                } else {
                    rw_note(0, "copyfile", "rw/copysrc.bin -> rw/copydst.bin", "CopyFileW failed",
                            (DWORD)GetLastError());
                }
            }
            free(w11);
        }
    }

    /* 13. **`FILE_DELETE_ON_CLOSE`**: a temporary file that the system is supposed to remove when the
     *     last handle goes.  Ignoring the option leaves it behind, which is a silent leak of exactly the
     *     idiom temporary files are made with. */
    {
        wchar_t tmp[PATH_CAP];
        unsigned char *w12 = (unsigned char *)malloc(64);
        join_path(tmp, PATH_CAP, dst, "rw/temp-delete-on-close.bin", 2);
        if (w12 == NULL) {
            rw_note(0, "delete-on-close-setup", "rw/temp-delete-on-close.bin", "no memory", 0);
        } else {
            rw_fill(w12, 64, 0x99);
            h = CreateFileW(tmp, GENERIC_WRITE | DELETE, 0, NULL, CREATE_ALWAYS,
                            FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE, NULL);
            if (h == INVALID_HANDLE_VALUE) {
                rw_note(0, "delete-on-close-open", "rw/temp-delete-on-close.bin",
                        "cannot open with FILE_FLAG_DELETE_ON_CLOSE", (DWORD)GetLastError());
            } else {
                DWORD wrote = 0;
                ok = WriteFile(h, w12, 64, &wrote, NULL) && wrote == 64;
                CloseHandle(h);
                if (!ok) {
                    rw_note(0, "delete-on-close-write", "rw/temp-delete-on-close.bin", "write failed",
                            (DWORD)GetLastError());
                } else {
                    HANDLE again = CreateFileW(tmp, GENERIC_READ, 0, NULL, OPEN_EXISTING,
                                               FILE_ATTRIBUTE_NORMAL, NULL);
                    if (again == INVALID_HANDLE_VALUE) {
                        rw_note(1, "delete-on-close", "rw/temp-delete-on-close.bin",
                                "gone after the last handle closed", 0);
                    } else {
                        CloseHandle(again);
                        rw_note(0, "delete-on-close", "rw/temp-delete-on-close.bin",
                                "still there after the last handle closed -- the option was ignored", 0);
                    }
                }
            }
            free(w12);
        }
    }

    /* 14. **Byte-range locks**, which databases and word processors take before they rewrite a file.
     *
     * The check this replaces asked only whether `LockFileEx` returned success, which a driver that
     * answers success and stores nothing passes -- and that is what the guest measured for a round
     * (`win32=1` with no lock behind it).
     *
     * **The conflict half runs in another process, on purpose.**  NT locks are per process, not per
     * handle: the package records `IoGetRequestorProcess` and lets the owner's own I/O through
     * (`ntoskrnl/fsrtl/filelock.c:700-743`), so a second handle in this process reading its own range
     * is correct behaviour, not a leak.  A check that spawned no process could not tell a driver that
     * enforces locks from one that stores nothing.  Each child's exit code is the verdict: 0 = allowed,
     * `ERROR_LOCK_VIOLATION` = refused, anything else = setup failure. */
    {
        wchar_t lock[PATH_CAP];
        wchar_t exe[PATH_CAP];
        HANDLE a = INVALID_HANDLE_VALUE;
        unsigned char *w13 = (unsigned char *)malloc(16);
        unsigned char *r13 = (unsigned char *)malloc(16);
        OVERLAPPED ov0, ov8;

        join_path(lock, PATH_CAP, dst, "rw/lock.bin", 2);
        memset(&ov0, 0, sizeof ov0);
        memset(&ov8, 0, sizeof ov8);
        ov8.Offset = 8;
        if (GetModuleFileNameW(NULL, exe, PATH_CAP) == 0) {
            exe[0] = 0;
        }
        if (w13 == NULL || r13 == NULL) {
            rw_note(0, "lock-setup", "rw/lock.bin", "no memory", 0);
        } else {
            DWORD got = 0;
            int ok;
            rw_fill(w13, 16, 0xAA);
            /* Share access is requested on purpose: the ordinary helper opens with share mode 0, and
             * two handles on one file is the whole point of a conflict test. */
            a = CreateFileW(lock, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                            CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
            if (a == INVALID_HANDLE_VALUE) {
                rw_note(0, "lock-setup", "rw/lock.bin", "cannot create", (DWORD)GetLastError());
            } else {
                rw_write_at(a, 0, w13, 16);
                /* 14a. The exclusive lock itself. */
                ok = LockFileEx(a, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 8, 0, &ov0);
                rw_note(ok, "lock", "rw/lock.bin", ok ? "exclusive range locked" : "LockFileEx failed",
                        ok ? 0 : (DWORD)GetLastError());
                if (ok) {
                    /* 14b. The owner still reads its own locked range (same process, same key). */
                    SetFilePointer(a, 0, NULL, FILE_BEGIN);
                    got = 0;
                    ok = ReadFile(a, r13, 8, &got, NULL) && got == 8 && memcmp(r13, w13, 8) == 0;
                    rw_note(ok, "lock-owner-read", "rw/lock.bin",
                            ok ? "the holder reads its own locked range"
                               : "the holder was refused its own locked range",
                            ok ? 0 : (DWORD)GetLastError());
                    /* 14c. A read from **another process** is refused. */
                    lock_row(exe, "read", lock, 0, 8, 0, "lock-conflict-read", "rw/lock.bin");
                    /* 14d. So is a write from another process. */
                    lock_row(exe, "write", lock, 0, 8, 0, "lock-conflict-write", "rw/lock.bin");
                    /* 14e. **Outside the range it is allowed**, so the refusal above was the range and
                     * not a broken handle. */
                    lock_row(exe, "read", lock, 8, 8, 1, "lock-outside-range", "rw/lock.bin");
                    /* 14f. Unlock, and another process reads the range immediately. */
                    ok = UnlockFileEx(a, 0, 8, 0, &ov0);
                    rw_note(ok, "unlock", "rw/lock.bin", ok ? "range unlocked" : "UnlockFileEx failed",
                            ok ? 0 : (DWORD)GetLastError());
                    lock_row(exe, "read", lock, 0, 8, 1, "lock-after-unlock", "rw/lock.bin");
                    /* 14g. Shared and exclusive compose across processes: an exclusive request over a
                     * shared lock is refused. */
                    ok = LockFileEx(a, LOCKFILE_FAIL_IMMEDIATELY, 0, 8, 0, &ov8);
                    if (!ok) {
                        rw_note(0, "lock-shared", "rw/lock.bin", "a shared range was refused",
                                (DWORD)GetLastError());
                    } else {
                        lock_row(exe, "lock", lock, 8, 8, 0, "lock-shared-conflict", "rw/lock.bin");
                        UnlockFileEx(a, 0, 8, 0, &ov8);
                    }
                    /* 14h. **Closing the holder releases its ranges**, or a crashed process keeps a
                     * range locked until the machine reboots. */
                    ok = LockFileEx(a, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 8, 0, &ov0);
                    if (!ok) {
                        rw_note(0, "lock-close-setup", "rw/lock.bin", "cannot take the lock before closing",
                                (DWORD)GetLastError());
                    } else {
                        CloseHandle(a);
                        a = INVALID_HANDLE_VALUE;
                        lock_row(exe, "lock", lock, 0, 8, 1, "lock-close-releases", "rw/lock.bin");
                    }
                }
                if (a != INVALID_HANDLE_VALUE) {
                    CloseHandle(a);
                }
            }
        }
        free(w13);
        free(r13);
    }

    /* 15a. **DOS attributes**, which installers set and then read back.  The driver accepted HIDDEN and SYSTEM
     * and stored nothing for a while -- a success that was not true -- so the probe demands the round trip, and
     * demands that READONLY actually refuses a write rather than merely being reported. */
    {
        wchar_t attr_path[PATH_CAP];
        DWORD got;
        join_path(attr_path, PATH_CAP, dst, "rw/attr.bin", 2);
        h = rw_open_write(attr_path, CREATE_ALWAYS);
        if (h == INVALID_HANDLE_VALUE) {
            rw_note(0, "setattr-setup", "rw/attr.bin", "cannot create", (DWORD)GetLastError());
        } else {
            DWORD wrote = 0;
            unsigned char a_byte = 0x5A;
            WriteFile(h, &a_byte, 1, &wrote, NULL);
            CloseHandle(h);
            if (SetFileAttributesW(attr_path, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE)) {
                got = GetFileAttributesW(attr_path);
                if (got != INVALID_FILE_ATTRIBUTES &&
                    (got & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE)) ==
                        (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE)) {
                    rw_note(1, "setattr-roundtrip", "rw/attr.bin",
                            "HIDDEN and ARCHIVE come back from GetFileAttributes", 0);
                } else {
                    rw_note(0, "setattr-roundtrip", "rw/attr.bin",
                            "HIDDEN or ARCHIVE did not survive the set", got);
                }
            } else {
                rw_note(0, "setattr-hidden", "rw/attr.bin", "SetFileAttributes(HIDDEN) refused",
                        (DWORD)GetLastError());
            }
            /* HIDDEN is presentation data: the file must still open by name, and it must still be listed. */
            h = rw_open_write(attr_path, OPEN_EXISTING);
            if (h != INVALID_HANDLE_VALUE) {
                CloseHandle(h);
                rw_note(1, "hidden-not-invisible", "rw/attr.bin",
                        "a hidden file still opens by name, as NT says it must", 0);
            } else {
                rw_note(0, "hidden-not-invisible", "rw/attr.bin",
                        "a hidden file could not be opened -- HIDDEN is not a permission", 0);
            }
            /* READONLY must refuse a write, not merely be reported. */
            if (SetFileAttributesW(attr_path, FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE)) {
                HANDLE ro = CreateFileW(attr_path, GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                                        FILE_ATTRIBUTE_NORMAL, NULL);
                if (ro == INVALID_HANDLE_VALUE) {
                    DWORD why = GetLastError();
                    if (why == ERROR_ACCESS_DENIED) {
                        rw_note(1, "readonly-refuses-write", "rw/attr.bin",
                                "a READONLY file refuses a write with ACCESS_DENIED", why);
                    } else {
                        rw_note(0, "readonly-refuses-write", "rw/attr.bin",
                                "refused, but with the wrong status", why);
                    }
                } else {
                    DWORD wrote = 0;
                    unsigned char b = 0x11;
                    if (WriteFile(ro, &b, 1, &wrote, NULL)) {
                        rw_note(0, "readonly-refuses-write", "rw/attr.bin",
                                "a READONLY file accepted a write", 0);
                    }
                    CloseHandle(ro);
                }
            }
            SetFileAttributesW(attr_path, FILE_ATTRIBUTE_NORMAL);
        }
    }

    /* 15. **Timestamps**, which `CopyFile` and every build tool set. */
    {
        wchar_t stamp[PATH_CAP];
        join_path(stamp, PATH_CAP, dst, "rw/stamp.bin", 2);
        h = rw_open_write(stamp, CREATE_ALWAYS);
        if (h == INVALID_HANDLE_VALUE) {
            rw_note(0, "settime-setup", "rw/stamp.bin", "cannot create", (DWORD)GetLastError());
        } else {
            FILETIME want, got;
            ULARGE_INTEGER q;
            unsigned char one = 1;
            DWORD wrote = 0;
            WriteFile(h, &one, 1, &wrote, NULL);
            /* **An exact round trip, to the 100 ns tick.**  F2FS inodes carry seconds *and* nanoseconds;
             * the driver used to populate only the seconds, and this probe used to accept the truncation --
             * which is how a timestamp that was a fixed constant passed as "coarse".  It is exact now, so
             * the check is exact. */
            q.QuadPart = (1602442491ULL + 11644473600ULL) * 10000000ULL + 12345ULL;
            want.dwLowDateTime = q.LowPart;
            want.dwHighDateTime = q.HighPart;
            ok = SetFileTime(h, NULL, NULL, &want) != 0;
            if (!ok) {
                rw_note(0, "settime", "rw/stamp.bin", "SetFileTime failed", (DWORD)GetLastError());
            } else {
                memset(&got, 0, sizeof got);
                ok = GetFileTime(h, NULL, NULL, &got) != 0;
                if (!ok) {
                    rw_note(0, "settime-read", "rw/stamp.bin", "GetFileTime failed",
                            (DWORD)GetLastError());
                } else if (got.dwLowDateTime == want.dwLowDateTime &&
                           got.dwHighDateTime == want.dwHighDateTime) {
                    rw_note(1, "settime", "rw/stamp.bin", "the timestamp round trips", 0);
                } else {
                    rw_note(0, "settime", "rw/stamp.bin",
                            "the timestamp did not round trip", 0);
                }
                /* **Does the clock advance?**  An exact round trip of a value the caller *set* cannot tell a
                 * clock from a constant, and a recency check cannot either: the constant this driver used to
                 * stamp is a fixed date close to the build date, so "near now" was true for it.  Two writes a
                 * second and a half apart must produce two different times, and the later one must be later.
                 * That is the check a constant cannot pass. */
                {
                    wchar_t first[PATH_CAP], second[PATH_CAP];
                    HANDLE hf, hs;
                    FILETIME tf, ts;
                    ULARGE_INTEGER uf, us;
                    unsigned char one2 = 1;
                    DWORD wrote2 = 0;
                    join_path(first, PATH_CAP, dst, "rw/clock-a.bin", 2);
                    join_path(second, PATH_CAP, dst, "rw/clock-b.bin", 2);
                    uf.QuadPart = 0;
                    us.QuadPart = 0;
                    hf = CreateFileW(first, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                                     FILE_ATTRIBUTE_NORMAL, NULL);
                    if (hf != INVALID_HANDLE_VALUE) {
                        WriteFile(hf, &one2, 1, &wrote2, NULL);
                        GetFileTime(hf, NULL, NULL, &tf);
                        uf.LowPart = tf.dwLowDateTime;
                        uf.HighPart = tf.dwHighDateTime;
                        CloseHandle(hf);
                        Sleep(1500);
                        hs = CreateFileW(second, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                                         FILE_ATTRIBUTE_NORMAL, NULL);
                        if (hs != INVALID_HANDLE_VALUE) {
                            WriteFile(hs, &one2, 1, &wrote2, NULL);
                            GetFileTime(hs, NULL, NULL, &ts);
                            us.LowPart = ts.dwLowDateTime;
                            us.HighPart = ts.dwHighDateTime;
                            CloseHandle(hs);
                            if (uf.QuadPart != 0 && us.QuadPart > uf.QuadPart &&
                                us.QuadPart - uf.QuadPart >= 10000000ULL) {
                                rw_note(1, "clock-advances", "rw/clock-b.bin",
                                        "two writes 1.5 s apart have two times, and the later is later", 0);
                            } else {
                                rw_note(0, "clock-advances", "rw/clock-b.bin",
                                        "both writes carry the same time -- that is a constant, not a clock", 0);
                            }
                        }
                    }
                }
            }
            CloseHandle(h);
        }
    }

    /* 16. **Memory-mapped sections.**  Until the file object publishes a `SECTION_OBJECT_POINTERS`,
     * `NtCreateSection` refuses the file outright (`ntsection.c:1495`), so nothing on the volume can be
     * an executable or a DLL and a boot from it is impossible.  This stage asks the two questions a
     * mapped file has to answer: does a view show the file's bytes, and does a write through a view
     * reach the volume?  Then it maps a **PE image** the way the loader does, because an image section
     * is the case the boot actually needs. */
    {
        wchar_t sec[PATH_CAP];
        unsigned char *seed = (unsigned char *)malloc(16384);
        join_path(sec, PATH_CAP, dst, "rw/section.bin", 2);
        if (seed == NULL) {
            rw_note(0, "section-setup", "rw/section.bin", "no memory", 0);
        } else {
            HANDLE hh = rw_open_write(sec, CREATE_ALWAYS);
            rw_fill(seed, 16384, 0x5E);
            if (hh == INVALID_HANDLE_VALUE || !rw_write_at(hh, 0, seed, 16384)) {
                rw_note(0, "section-setup", "rw/section.bin", "cannot write the file",
                        (DWORD)GetLastError());
            } else {
                CloseHandle(hh);
                hh = CreateFileW(sec, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                 NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
                if (hh == INVALID_HANDLE_VALUE) {
                    rw_note(0, "section-open", "rw/section.bin", "cannot reopen", (DWORD)GetLastError());
                } else {
                    HANDLE map;
                    /* 16a. A read-only data view shows the file's bytes. */
                    map = CreateFileMappingW(hh, NULL, PAGE_READONLY, 0, 0, NULL);
                    if (map == NULL) {
                        rw_note(0, "section-map-read", "rw/section.bin", "CreateFileMapping failed",
                                (DWORD)GetLastError());
                    } else {
                        const unsigned char *view = (const unsigned char *)MapViewOfFile(map, FILE_MAP_READ,
                                                                                        0, 0, 0);
                        if (view == NULL) {
                            rw_note(0, "section-map-read", "rw/section.bin", "MapViewOfFile failed",
                                    (DWORD)GetLastError());
                        } else {
                            int ok = memcmp(view, seed, 16384) == 0;
                            rw_note(ok, "section-map-read", "rw/section.bin",
                                    ok ? "the view matches the file byte for byte"
                                       : "the view does not match the file",
                                    0);
                            UnmapViewOfFile((LPCVOID)view);
                        }
                        CloseHandle(map);
                    }
                    /* 16b. A write through a writable view reaches the volume. */
                    map = CreateFileMappingW(hh, NULL, PAGE_READWRITE, 0, 0, NULL);
                    if (map == NULL) {
                        rw_note(0, "section-map-write", "rw/section.bin", "CreateFileMapping failed",
                                (DWORD)GetLastError());
                    } else {
                        unsigned char *view = (unsigned char *)MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, 0);
                        if (view == NULL) {
                            rw_note(0, "section-map-write", "rw/section.bin", "MapViewOfFile failed",
                                    (DWORD)GetLastError());
                        } else {
                            view[100] ^= 0xFF;
                            view[4096] = 0x00;
                            seed[100] ^= 0xFF;
                            seed[4096] = 0x00;
                            FlushViewOfFile((LPCVOID)view, 0);
                            UnmapViewOfFile((LPCVOID)view);
                        }
                        CloseHandle(map);
                    }
                    CloseHandle(hh);
                    /* Read the file back independently of the mapping: a write that only reached the
                     * page cache would pass a view-to-view comparison and lose the bytes at remount. */
                    rw_check(sec, "rw/section.bin", "section-map-write", seed, 16384);
                }
            }
            free(seed);
        }
    }

    /* 16c. **An image section**: the probe's own PE, copied to the volume and mapped the way a loader
     * maps an executable.  `CreateFileMapping` with `SEC_IMAGE` (0x01000000) has the memory manager
     * parse the PE through the same `SectionObjectPointer` a data mapping uses, and `MapViewOfFile`
     * faults the image's pages in through this driver.  This is the shape a boot needs: nothing on the
     * volume can be executed or loaded as a DLL without it.  The handle is opened `GENERIC_EXECUTE` as
     * well, because `MmCreateSection` asks for `MmMakeFileAccess[PAGE_EXECUTE_READ]`, which includes
     * `FILE_EXECUTE`; a read-only handle answers `STATUS_ACCESS_DENIED` (win32 5) before the section is
     * attempted. */
    {
        wchar_t exe_dst[PATH_CAP];
        join_path(exe_dst, PATH_CAP, dst, "rw/image.exe", 2);
        if (!CopyFileW(L"C:\\TORTURE.EXE", exe_dst, FALSE)) {
            rw_note(0, "section-setup", "rw/image.exe", "cannot copy the probe",
                    (DWORD)GetLastError());
        } else {
            HANDLE ih = CreateFileW(exe_dst, GENERIC_READ | GENERIC_EXECUTE, FILE_SHARE_READ, NULL,
                                    OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
            if (ih == INVALID_HANDLE_VALUE) {
                rw_note(0, "section-image", "rw/image.exe", "cannot open the copy",
                        (DWORD)GetLastError());
            } else {
                HANDLE im = CreateFileMappingW(ih, NULL, PAGE_EXECUTE_READ, 0, 0, NULL);
                if (im == NULL) {
                    rw_note(0, "section-image", "rw/image.exe", "SEC_IMAGE mapping refused",
                            (DWORD)GetLastError());
                } else {
                    const unsigned char *pe = (const unsigned char *)MapViewOfFile(im, FILE_MAP_READ,
                                                                                  0, 0, 0);
                    if (pe == NULL) {
                        rw_note(0, "section-image", "rw/image.exe", "image view refused",
                                (DWORD)GetLastError());
                    } else {
                        int ok = pe[0] == 'M' && pe[1] == 'Z';
                        rw_note(ok, "section-image", "rw/image.exe",
                                ok ? "the image maps and starts with MZ"
                                   : "the image view does not start with MZ",
                                0);
                        UnmapViewOfFile((LPCVOID)pe);
                    }
                    CloseHandle(im);
                }
                CloseHandle(ih);
            }
        }
    }

    /* 16d. **A write through a handle is visible in an existing mapping.**  The mapping and the cache
     * manager use the file's one section, so a cached write must show up in a view that was already
     * faulted in.  Without the cache manager the mapped page keeps the bytes it was paged with -- which
     * is exactly what this row catches (it was added with the cached-write path and fails on the raw
     * one). */
    {
        wchar_t path[PATH_CAP];
        join_path(path, PATH_CAP, dst, "rw/section.bin", 2);
        HANDLE h = CreateFileW(path, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                               NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
        if (h == INVALID_HANDLE_VALUE) {
            rw_note(0, "cached-write-mapping", "rw/section.bin", "cannot open for write",
                    (DWORD)GetLastError());
        } else {
            HANDLE map = CreateFileMappingW(h, NULL, PAGE_READONLY, 0, 0, NULL);
            const unsigned char *view = map == NULL
                                            ? NULL
                                            : (const unsigned char *)MapViewOfFile(map, FILE_MAP_READ,
                                                                                  0, 0, 0);
            if (view == NULL) {
                rw_note(0, "cached-write-mapping", "rw/section.bin", "cannot map",
                        (DWORD)GetLastError());
            } else {
                LARGE_INTEGER at;
                unsigned char want;
                DWORD wrote = 0;
                /* Fault the page in first: the point is a view that already holds the old byte. */
                int before = view[100];
                at.QuadPart = 100;
                want = (unsigned char)(before ^ 0x5A);
                if (!SetFilePointerEx(h, at, NULL, FILE_BEGIN) ||
                    !WriteFile(h, &want, 1, &wrote, NULL) || wrote != 1) {
                    rw_note(0, "cached-write-mapping", "rw/section.bin", "write failed",
                            (DWORD)GetLastError());
                } else {
                    int visible = view[100] == want;
                    rw_note(visible, "cached-write-mapping", "rw/section.bin",
                            visible ? "a cached write is visible in an existing mapping"
                                    : "the mapping still shows the byte before the write",
                            0);
                }
                UnmapViewOfFile((LPCVOID)view);
            }
            if (map != NULL) {
                CloseHandle(map);
            }
            CloseHandle(h);
        }
    }

cleanup:
    /* The directory goes too, so the volume's contents are what the copy's verification expects.
     * **Every file the exercise made has to go first**, and the first version of this forgot the four it
     * created after the rename steps: the final `RemoveDirectoryW` then answered ERROR_DIR_NOT_EMPTY, the
     * `rw` directory stayed on the volume, and the host's verification of the copy then reported EXTRA
     * entries -- a probe bug that would have read as a filesystem one. */
    {
        static const char *leftovers[] = {
            "rw/b.bin", "rw/c.bin", "rw/d.bin", "rw/copysrc.bin", "rw/copydst.bin",
            "rw/temp-delete-on-close.bin", "rw/lock.bin", "rw/stamp.bin", "rw/attr.bin",
            "rw/clock-a.bin", "rw/clock-b.bin", "rw/section.bin", "rw/image.exe",
        };
        size_t k;
        for (k = 0; k < sizeof leftovers / sizeof leftovers[0]; ++k) {
            wchar_t leftover[PATH_CAP];
            join_path(leftover, PATH_CAP, dst, leftovers[k], 2);
            DeleteFileW(leftover);
        }
        DeleteFileW(b);
    }
    {
        wchar_t dir[PATH_CAP];
        join_path(dir, PATH_CAP, dst, "rw", 2);
        if (!RemoveDirectoryW(dir)) {
            rw_note(0, "rmdir", "rw", "the exercise directory could not be removed",
                    (DWORD)GetLastError());
        } else {
            rw_note(1, "rmdir", "rw", "removed", 0);
        }
    }
done:
    free(w1);
    free(w2);
    free(w3);
    free(w4);
    free(want);
    note("RW-SUMMARY ok=%lu failed=%lu", (unsigned long)g_rw_ok, (unsigned long)g_rw_failed);
}

static int run_phase(const char *phase, const char *src_arg, const char *dst_arg, DWORD rbuf,
                     DWORD wbuf, int use_com1)
{
    wchar_t sys[8];
    wchar_t src[4], dst[4];
    wchar_t log_path[PATH_CAP];
    wchar_t index_path[PATH_CAP];
    char *index = NULL;
    unsigned long long index_len = 0;
    DWORD err = 0;
    DWORD started;
    walk_t walker;
    int from_iso = (strcmp(phase, "in") == 0);
    int i;

    system_drive();
    _snwprintf(sys, 8, L"%ls", g_system_drive);
    _snwprintf(log_path, PATH_CAP, L"%ls\\%s.LOG", sys,
                 strcmp(phase, "in") == 0 ? "PH1" : "PH2");
    if (!log_open(log_path)) {
        return 2;
    }
    if (use_com1) {
        g_com = CreateFileW(L"COM1", GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
        if (g_com == INVALID_HANDLE_VALUE) {
            note("COM1 unavailable win32=%lu", (unsigned long)GetLastError());
        } else {
            COMMTIMEOUTS timeouts;
            memset(&timeouts, 0, sizeof timeouts);
            timeouts.WriteTotalTimeoutConstant = 0;
            SetCommTimeouts(g_com, &timeouts);
        }
    }

    note("START phase=%s host=%s rbuf=%lu wbuf=%lu", phase, __DATE__, (unsigned long)rbuf,
         (unsigned long)wbuf);
    census();

    if (from_iso) {
        if (!resolve(src_arg, 1, 0, NULL, src, 4, "src-cd")) {
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
        if (!resolve(dst_arg, 0, 0, src, dst, 4, "dst-volume")) {
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
        _snwprintf(index_path, PATH_CAP, L"%ls\\index.txt", src);
        index = read_whole_file(index_path, &index_len, &err);
        if (index == NULL) {
            note("INDEX unreadable win32=%lu", (unsigned long)err);
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
        if (parse_index(index, index_len) != 0) {
            note("INDEX too many entries (cap %d)", MAX_ENTRIES);
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
        note("INDEX bytes=%llu entries=%d", index_len, g_entry_count);
    } else {
        if (!resolve(src_arg, 0, 1, NULL, src, 4, "src-volume")) {
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
        if (!resolve(dst_arg, 0, 0, src, dst, 4, "dst-volume")) {
            note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
            log_close();
            return 2;
        }
    }

    started = GetTickCount();
    memset(&walker, 0, sizeof walker);
    walker.src_root = src;
    walker.dst_root = dst;
    walker.rbuf = rbuf;
    walker.wbuf = wbuf;
    walker.from_iso = from_iso;
    walker.create_dirs = 1;
    if (rbuf < 1) {
        rbuf = 1;
    }
    if (wbuf < rbuf) {
        wbuf = rbuf;
    }
    walker.rbuf = rbuf;
    walker.wbuf = wbuf;
    walker.buffer = (char *)malloc(wbuf);
    if (walker.buffer == NULL) {
        note("cannot allocate %lu bytes", (unsigned long)wbuf);
        note("TORTURE-DONE phase=%s token=%s result=setup-failed", phase, g_token);
        log_close();
        return 2;
    }

    walk(&walker, "", 0);

    /* The index names the directories that carry no file (`empty-directory`); a walk cannot find
     * them on the source side, so copy-in creates them explicitly. */
    if (from_iso) {
        for (i = 0; i < g_entry_count; ++i) {
            if (g_entries[i].is_dir) {
                int derr = make_dir(dst, g_entries[i].rel);
                if (derr != 0) {
                    note("DIR FAIL rel=%s win32=%d", g_entries[i].rel, derr);
                    ++g_dirs_failed;
                } else {
                    ++g_dirs_ok;
                }
            }
        }
    }

    /* **The ordinary-program exercise, on the volume under test.**  A copy creates files and reads them
     * back; it never modifies one, which is how a driver that zeroed every file on `SetEndOfFile` passed
     * nineteen rounds.  Run after the copy, in a directory it removes, so the copy's own verification still
     * sees exactly the dataset. */
    if (from_iso) {
        rw_exercise(dst);
    }

    {
        DWORD elapsed = GetTickCount() - started;
        int result_ok = (g_files_failed == 0 && g_dirs_failed == 0 && g_checksum_mismatch == 0 &&
                         g_rw_failed == 0);
        if (strcmp(phase, "in") == 0) {
            /* 8.3 on purpose: a long name here was created through the same FAT path as the log,
             * and a long-name create that fails silently would leave the second boot repeating
             * phase 1.  The file lives on the system volume, never on a volume under test. */
            wchar_t flag[PATH_CAP];
            HANDLE h;
            _snwprintf(flag, PATH_CAP, L"%ls\\PHASE2.FLG", g_system_drive);
            h = CreateFileW(flag, GENERIC_WRITE, FILE_SHARE_READ, NULL, CREATE_ALWAYS,
                            FILE_ATTRIBUTE_NORMAL, NULL);
            if (h != INVALID_HANDLE_VALUE) {
                DWORD wrote = 0;
                WriteFile(h, "phase1-done\r\n", 13, &wrote, NULL);
                FlushFileBuffers(h);
                CloseHandle(h);
                note("FLAG written %ls", flag);
            } else {
                note("FLAG FAILED win32=%lu", (unsigned long)GetLastError());
            }
        }
        note("SUMMARY phase=%s files=%llu ok=%llu failed=%llu dirs_ok=%llu dirs_failed=%llu "
             "bytes=%llu seconds=%lu.%03lu rbuf=%lu wbuf=%lu seteof_refused=%llu",
             phase, g_files_ok + g_files_failed, g_files_ok, g_files_failed, g_dirs_ok,
             g_dirs_failed, g_bytes, (unsigned long)(elapsed / 1000),
             (unsigned long)(elapsed % 1000), (unsigned long)rbuf, (unsigned long)wbuf,
             g_seteof_refused);
        note("TORTURE-DONE phase=%s token=%s result=%s", phase, g_token, result_ok ? "ok" : "fail");
        free(walker.buffer);
        free(index);
        log_close();
        return result_ok ? 0 : 1;
    }
}

/* ------------------------------------------------------------------ main */

int main(int argc, char **argv)
{
    wchar_t *cmdline;
    char phase[16] = "";
    char src[32] = "";
    char dst[32] = "";
    DWORD rbuf = 65536;
    DWORD wbuf = 65536;
    int use_com1 = 0;
    int rc;

    /* argv is ANSI, but the command line is Unicode and the arguments are ASCII.  Read the
     * Unicode form so a non-ANSI system code page cannot mangle "auto". */
    cmdline = GetCommandLineW();
    {
        wchar_t *p = cmdline;
        int positional = 0;
        while (*p) {
            char tmp[64];
            int n = 0;
            while (*p == L' ' || *p == L'\t') {
                ++p;
            }
            if (*p == 0) {
                break;
            }
            if (*p == L'"') {
                ++p;
                while (*p && *p != L'"' && n < (int)sizeof tmp - 1) {
                    tmp[n++] = (char)*p++;
                }
                if (*p == L'"') {
                    ++p;
                }
            } else {
                while (*p && *p != L' ' && *p != L'\t' && n < (int)sizeof tmp - 1) {
                    tmp[n++] = (char)*p++;
                }
            }
            tmp[n] = 0;
            /* token= and com1 are flags wherever they appear; the first five ordinary words are
             * exe, phase, src, dst, rbuf, wbuf.  (`probe token=X` has only two words, so a purely
             * positional parser put the token in "src" -- measured, and the completion line then
             * could not be found on the raw disk.) */
            if (strncmp(tmp, "token=", 6) == 0) {
                _snprintf(g_token, sizeof g_token, "%s", tmp + 6);
            } else if (_stricmp(tmp, "com1") == 0) {
                use_com1 = 1;
            } else {
                switch (positional) {
                case 1: _snprintf(phase, sizeof phase, "%s", tmp); break;
                case 2: _snprintf(src, sizeof src, "%s", tmp); break;
                case 3: _snprintf(dst, sizeof dst, "%s", tmp); break;
                case 4: rbuf = (DWORD)strtoul(tmp, NULL, 10); break;
                case 5: wbuf = (DWORD)strtoul(tmp, NULL, 10); break;
                default: break;
                }
                ++positional;
            }
        }
    }
    (void)argc;
    (void)argv;

    if (strcmp(phase, "probe") == 0) {
        wchar_t log_path[PATH_CAP];
        system_drive();
        _snwprintf(log_path, PATH_CAP, L"%ls\\PRB.LOG", g_system_drive);
        if (!log_open(log_path)) {
            return 2;
        }
        rc = run_probe();
        return rc;
    }
    if (strcmp(phase, "lockprobe") == 0) {
        /* The child half of the byte-range lock exercise: `torture lockprobe <mode> <path> <at> <len>`.
         * It reports only through its exit code, so it never writes the parent's log or the completion
         * token. */
        wchar_t wpath[PATH_CAP];
        _snwprintf(wpath, PATH_CAP, L"%hs", dst);
        return lock_probe_main(src, wpath, (LONGLONG)rbuf, wbuf);
    }
    if (strcmp(phase, "in") == 0 || strcmp(phase, "out") == 0) {
        if (rbuf == 0) {
            rbuf = 65536;
        }
        if (wbuf == 0) {
            wbuf = 65536;
        }
        return run_phase(phase, src, dst, rbuf, wbuf, use_com1);
    }
    printf("usage: torture in|out [src] [dst] [rbuf] [wbuf] [com1]\n"
           "       torture probe\n");
    return 2;
}
