/* Round-trip probe for the LiberNT F2FS FSD.
 *
 * Everything happens through the Win32 API on the F2FS volume: create, write, read back, append,
 * truncate and extend, rename, hard link, case-insensitive open, directory enumeration, short
 * names, sparse writes at a 4 MiB offset, delete.  Each check logs PASS/FAIL and the last error, so
 * a failure names the operation rather than the file.  A `verify` argument re-reads the persistent
 * file after a reboot; that is the round-trip half of the test (write, power off, boot again, read).
 *
 * Logs to the F2FS root (the live session is SYSTEM and can write there; the installed session
 * falls back to %TEMP%).
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <wchar.h>

static FILE *logf;
static int f2fs_letter;
static int failures;
static WCHAR root[MAX_PATH];
static WCHAR dir[MAX_PATH];

static void out(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfprintf(logf, fmt, ap);
    va_end(ap);
    fflush(logf);
}

static void check(const char *what, int ok, DWORD err) {
    out("%s %s err=%lu\n", ok ? "PASS" : "FAIL", what, (unsigned long)err);
    if (!ok) failures++;
}

static void find_f2fs(void) {
    WCHAR drive[4] = L"?:\\";
    for (int i = 0; i < 26; i++) {
        WCHAR fs[64] = {0};
        drive[0] = (WCHAR)(L'A' + i);
        if (GetVolumeInformationW(drive, NULL, 0, NULL, NULL, NULL, fs, 64) && !wcscmp(fs, L"F2FS")) {
            f2fs_letter = L'A' + i;
            return;
        }
    }
}

static void path_of(WCHAR *out_path, const WCHAR *relative) {
    swprintf(out_path, MAX_PATH, L"%ls\\%ls", dir, relative);
}

static HANDLE make(const WCHAR *name, DWORD disposition) {
    WCHAR p[MAX_PATH];
    path_of(p, name);
    return CreateFileW(p, GENERIC_READ | GENERIC_WRITE, 0, NULL, disposition, FILE_ATTRIBUTE_NORMAL, NULL);
}

static void pattern(BYTE *data, DWORD len, DWORD seed) {
    for (DWORD i = 0; i < len; i++) data[i] = (BYTE)((i * 31u + seed * 17u) & 0xFF);
}

/* Writes `len` bytes, flushes, closes.  Returns the Win32 error (0 on success). */
static DWORD write_whole(const WCHAR *name, const BYTE *data, DWORD len) {
    HANDLE h = make(name, CREATE_ALWAYS);
    if (h == INVALID_HANDLE_VALUE) return GetLastError();
    DWORD written = 0;
    BOOL ok = WriteFile(h, data, len, &written, NULL) && written == len && FlushFileBuffers(h);
    DWORD err = ok ? 0 : GetLastError();
    CloseHandle(h);
    return err;
}

/* Reads the whole file and compares it with `data`/`len`; also reports its size. */
static DWORD read_whole(const WCHAR *name, const BYTE *data, DWORD len, DWORD *got_len) {
    HANDLE h = make(name, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) return GetLastError();
    LARGE_INTEGER size;
    DWORD err = 0;
    if (!GetFileSizeEx(h, &size)) err = GetLastError();
    BYTE *buf = NULL;
    DWORD want = (DWORD)size.QuadPart;
    if (!err && want != len) err = ERROR_INVALID_DATA;
    if (!err) {
        buf = (BYTE *)malloc(want ? want : 1);
        if (!buf) err = ERROR_NOT_ENOUGH_MEMORY;
    }
    if (!err) {
        DWORD done = 0, n = 0;
        while (done < want && ReadFile(h, buf + done, want - done, &n, NULL) && n > 0) done += n;
        if (done != want) err = GetLastError() ? GetLastError() : ERROR_INVALID_DATA;
        else if (memcmp(buf, data, want) != 0) err = ERROR_INVALID_DATA;
        if (!err) *got_len = done;
    }
    free(buf);
    CloseHandle(h);
    return err;
}

static DWORD file_size(const WCHAR *name, LONGLONG *size) {
    HANDLE h = make(name, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) return GetLastError();
    LARGE_INTEGER s;
    DWORD err = GetFileSizeEx(h, &s) ? 0 : GetLastError();
    if (!err) *size = s.QuadPart;
    CloseHandle(h);
    return err;
}

static int exists(const WCHAR *name) {
    HANDLE h = make(name, OPEN_EXISTING);
    if (h == INVALID_HANDLE_VALUE) return 0;
    CloseHandle(h);
    return 1;
}

static void test_sizes(void) {
    static const DWORD sizes[] = {0, 1, 511, 512, 4096, 65536, 1048576 + 7};
    for (unsigned s = 0; s < sizeof(sizes) / sizeof(sizes[0]); s++) {
        DWORD len = sizes[s];
        BYTE *data = (BYTE *)malloc(len ? len : 1);
        if (!data) { check("alloc", 0, ERROR_NOT_ENOUGH_MEMORY); continue; }
        pattern(data, len, s);
        DWORD err = write_whole(L"sized.bin", data, len);
        if (!err) {
            DWORD got = 0;
            err = read_whole(L"sized.bin", data, len, &got);
        }
        char name[64];
        sprintf(name, "size-%lu roundtrip", (unsigned long)len);
        check(name, err == 0, err);
        free(data);
    }
}

static void test_append(void) {
    BYTE first[512], more[300], expect[812];
    pattern(first, sizeof first, 1);
    pattern(more, sizeof more, 2);
    memcpy(expect, first, sizeof first);
    memcpy(expect + sizeof first, more, sizeof more);
    DWORD err = write_whole(L"append.bin", first, sizeof first);
    if (!err) {
        HANDLE h = make(L"append.bin", OPEN_EXISTING);
        err = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
        if (!err) {
            LARGE_INTEGER zero = {{0, 0}};
            DWORD written = 0;
            err = SetFilePointerEx(h, zero, NULL, FILE_END)
                      ? (WriteFile(h, more, sizeof more, &written, NULL) && written == sizeof more ? 0 : GetLastError())
                      : GetLastError();
        }
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    }
    if (!err) { DWORD got = 0; err = read_whole(L"append.bin", expect, sizeof expect, &got); }
    check("append 300 bytes", err == 0, err);
}

static void test_truncate_extend(void) {
    BYTE data[100]; pattern(data, sizeof data, 3);
    DWORD err = write_whole(L"trunc.bin", data, sizeof data);
    if (!err) {
        HANDLE h = make(L"trunc.bin", OPEN_EXISTING);
        err = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
        if (!err) {
            LARGE_INTEGER where;
            where.QuadPart = 5000;
            err = SetFilePointerEx(h, where, NULL, FILE_BEGIN) && SetEndOfFile(h) ? 0 : GetLastError();
        }
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    }
    LONGLONG size = -1;
    if (!err) err = file_size(L"trunc.bin", &size);
    check("extend to 5000", err == 0 && size == 5000, err);
    if (!err && size == 5000) {
        BYTE *buf = (BYTE *)calloc(5000, 1);
        memcpy(buf, data, sizeof data);
        DWORD got = 0;
        err = read_whole(L"trunc.bin", buf, 5000, &got);
        free(buf);
        check("extended bytes read as zeros", err == 0, err);
    }
    if (!err) {
        HANDLE h = make(L"trunc.bin", OPEN_EXISTING);
        err = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
        if (!err) {
            LARGE_INTEGER where;
            where.QuadPart = 100;
            err = SetFilePointerEx(h, where, NULL, FILE_BEGIN) && SetEndOfFile(h) ? 0 : GetLastError();
        }
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    }
    size = -1;
    if (!err) err = file_size(L"trunc.bin", &size);
    check("truncate back to 100", err == 0 && size == 100, err);
}

static void test_rename_link_case(void) {
    BYTE data[2048]; pattern(data, sizeof data, 4);
    DWORD err = write_whole(L"a.bin", data, sizeof data);
    WCHAR p[MAX_PATH], q[MAX_PATH];
    path_of(p, L"a.bin"); path_of(q, L"b.bin");
    if (!err) err = MoveFileExW(p, q, MOVEFILE_REPLACE_EXISTING) ? 0 : GetLastError();
    check("rename a.bin -> b.bin", err == 0, err);
    if (!err) check("old name is gone", !exists(L"a.bin"), 0);
    if (!err) { DWORD got = 0; err = read_whole(L"b.bin", data, sizeof data, &got); check("renamed file reads", err == 0, err); }

    path_of(p, L"b.bin"); path_of(q, L"c.bin");
    err = CreateHardLinkW(q, p, NULL) ? 0 : GetLastError();
    check("hard link c.bin -> b.bin", err == 0, err);
    if (!err) { DWORD got = 0; err = read_whole(L"c.bin", data, sizeof data, &got); check("hard link reads same bytes", err == 0, err); }

    DWORD got = 0;
    err = read_whole(L"B.BIN", data, sizeof data, &got);
    check("case-insensitive open B.BIN", err == 0, err);
}

static void test_directory_shortname(void) {
    BYTE small[16]; pattern(small, sizeof small, 5);
    DWORD err = write_whole(L"longfilename.txt", small, sizeof small);
    check("create longfilename.txt", err == 0, err);

    WCHAR p[MAX_PATH];
    path_of(p, L"longfilename.txt");
    WIN32_FIND_DATAW fd;
    HANDLE f = FindFirstFileW(p, &fd);
    err = f == INVALID_HANDLE_VALUE ? GetLastError() : 0;
    int alt = f != INVALID_HANDLE_VALUE && fd.cAlternateFileName[0] != 0;
    if (f != INVALID_HANDLE_VALUE) FindClose(f);
    check("FindFirstFile finds longfilename.txt", err == 0, err);
    check("alternate short name is present", alt, 0);
    if (alt) {
        WCHAR altpath[MAX_PATH];
        path_of(altpath, fd.cAlternateFileName);
        HANDLE h = CreateFileW(altpath, GENERIC_READ, 0, NULL, OPEN_EXISTING, 0, NULL);
        DWORD e = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        check("open by short name", e == 0, e);
    }

    /* Enumerate the directory: every file created so far must appear. */
    path_of(p, L"*");
    int count = 0;
    f = FindFirstFileW(p, &fd);
    if (f != INVALID_HANDLE_VALUE) {
        do {
            if (wcscmp(fd.cFileName, L".") && wcscmp(fd.cFileName, L"..")) count++;
        } while (FindNextFileW(f, &fd));
        FindClose(f);
    }
    check("directory enumeration sees the files", count >= 5, 0);
}

static void test_sparse(void) {
    const DWORD offset = 4u * 1024u * 1024u;
    BYTE tail[16]; pattern(tail, sizeof tail, 6);
    WCHAR p[MAX_PATH];
    path_of(p, L"big.bin");
    HANDLE h = CreateFileW(p, GENERIC_READ | GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    DWORD err = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
    if (!err) {
        LARGE_INTEGER where;
        where.QuadPart = offset;
        DWORD written = 0;
        err = SetFilePointerEx(h, where, NULL, FILE_BEGIN)
                  ? (WriteFile(h, tail, sizeof tail, &written, NULL) && written == sizeof tail ? 0 : GetLastError())
                  : GetLastError();
        if (!err) err = SetEndOfFile(h) ? 0 : GetLastError();
    }
    if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
    LONGLONG size = -1;
    if (!err) err = file_size(L"big.bin", &size);
    check("sparse write at 4 MiB", err == 0 && size == (LONGLONG)offset + (LONGLONG)sizeof tail, err);
    if (!err) {
        h = CreateFileW(p, GENERIC_READ, 0, NULL, OPEN_EXISTING, 0, NULL);
        BYTE head[16] = {1};
        DWORD got = 0;
        LARGE_INTEGER where;
        where.QuadPart = 0;
        DWORD e = h == INVALID_HANDLE_VALUE ? GetLastError() : 0;
        if (!e) {
            e = SetFilePointerEx(h, where, NULL, FILE_BEGIN) && ReadFile(h, head, sizeof head, &got, NULL) ? 0 : GetLastError();
            if (!e) for (DWORD i = 0; i < got; i++) if (head[i] != 0) { e = ERROR_INVALID_DATA; break; }
        }
        if (h != INVALID_HANDLE_VALUE) CloseHandle(h);
        check("bytes before the sparse tail read as zeros", e == 0, e);
    }
}

static void test_delete(void) {
    WCHAR p[MAX_PATH];
    path_of(p, L"trunc.bin");
    DWORD err = DeleteFileW(p) ? 0 : GetLastError();
    check("delete trunc.bin", err == 0, err);
    check("deleted file is gone", !exists(L"trunc.bin"), 0);
    path_of(p, L"c.bin");
    err = DeleteFileW(p) ? 0 : GetLastError();
    check("delete hard link c.bin", err == 0, err);
    check("b.bin survives the hard-link delete", exists(L"b.bin") ? 1 : 0, 0);
}

static void write_persist(void) {
    static const char text[] = "PERSIST-ROUNDTRIP-OK\n";
    DWORD err = write_whole(L"persist.txt", (const BYTE *)text, (DWORD)strlen(text));
    check("write persistent file", err == 0, err);
}

static int verify_persist(void) {
    static const char text[] = "PERSIST-ROUNDTRIP-OK\n";
    DWORD got = 0;
    DWORD err = read_whole(L"persist.txt", (const BYTE *)text, (DWORD)strlen(text), &got);
    check("persistent file after reboot", err == 0, err);
    return err == 0;
}

int main(int argc, char **argv) {
    WCHAR logpath[MAX_PATH];
    find_f2fs();
    if (!f2fs_letter) { wprintf(L"ROUNDTRIP no F2FS volume\n"); return 1; }
    swprintf(root, MAX_PATH, L"%c:\\", f2fs_letter);
    swprintf(logpath, MAX_PATH, L"%c:\\rt-log.txt", f2fs_letter);
    logf = _wfopen(logpath, L"w");
    if (!logf) {
        WCHAR temp[MAX_PATH];
        if (GetTempPathW(MAX_PATH, temp)) {
            swprintf(logpath, MAX_PATH, L"%srt-log.txt", temp);
            logf = _wfopen(logpath, L"w");
        }
    }
    if (!logf) {
        swprintf(logpath, MAX_PATH, L"X:\\rt-log.txt");
        logf = _wfopen(logpath, L"w");
        if (!logf) { wprintf(L"ROUNDTRIP cannot open a log\n"); return 1; }
    }
    swprintf(dir, MAX_PATH, L"%c:\\rt", f2fs_letter);
    if (!CreateDirectoryW(dir, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
        /* The installed user cannot create under the volume root; TEMP is on the same volume. */
        WCHAR temp[MAX_PATH];
        if (GetTempPathW(MAX_PATH, temp)) {
            swprintf(dir, MAX_PATH, L"%srt", temp);
            CreateDirectoryW(dir, NULL);
        }
    }
    wprintf(L"ROUNDTRIP volume=%c log=%ls dir=%ls\n", f2fs_letter, logpath, dir);
    fflush(stdout);
    out("ROUNDTRIP volume=%c dir=%ls mode=%s\n", f2fs_letter, dir, argc > 1 ? argv[1] : "full");

    if (argc > 1 && !strcmp(argv[1], "verify")) {
        verify_persist();
        out("ROUNDTRIP failures=%d\n", failures);
        return failures ? 1 : 0;
    }

    if (!CreateDirectoryW(dir, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
        check("create directory", 0, GetLastError());
        out("ROUNDTRIP failures=%d\n", failures);
        return 1;
    }
    check("create directory", 1, 0);

    test_sizes();
    test_append();
    test_truncate_extend();
    test_rename_link_case();
    test_directory_shortname();
    test_sparse();
    test_delete();
    write_persist();

    out("ROUNDTRIP failures=%d\n", failures);
    return failures ? 1 : 0;
}
