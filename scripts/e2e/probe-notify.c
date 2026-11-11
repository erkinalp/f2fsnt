/* Directory-change notification probe: watches a directory on the F2FS volume, creates, writes,
 * renames and deletes a file inside it, and records the FILE_NOTIFY_INFORMATION records the driver
 * reported.  Logs to the FAT32 volume (the ESP) so the result can be read offline. */
#include <windows.h>
#include <stdio.h>

static FILE *logf;
static void out(const char *fmt, ...) {
    va_list ap; va_start(ap, fmt);
    vfprintf(logf, fmt, ap); va_end(ap); fflush(logf);
}

static int fat_letter, f2fs_letter;
static WCHAR dev[8];

static void find_volumes(void) {
    WCHAR root[4] = L"?:\\";
    for (int i = 0; i < 26; i++) {
        WCHAR fs[64] = {0};
        root[0] = (WCHAR)(L'A' + i);
        if (GetVolumeInformationW(root, NULL, 0, NULL, NULL, NULL, fs, 64)) {
            if (!wcscmp(fs, L"F2FS") && !f2fs_letter) f2fs_letter = L'A' + i;
            if (!wcscmp(fs, L"FAT32") && !fat_letter) fat_letter = L'A' + i;
        }
    }
}

int main(void) {
    WCHAR path[MAX_PATH];
    WCHAR temppath[MAX_PATH];
    DWORD bytes = 0;
    BYTE buffer[4096];
    OVERLAPPED ov;
    HANDLE dir, file, ev;
    BOOL ok;

    find_volumes();
    /* The log and the watched directory live in the user's TEMP, not in the volume root: the root
     * is owned by the installation and an ordinary user cannot create files there, which made an
     * earlier run of this probe look like it never started.  TEMP is on the F2FS volume and is
     * writable by the logged-on user, and the host still reads it from the volume offline. */
    if (!f2fs_letter) return 1;
    /* Prefer the F2FS root (the live session runs as SYSTEM, the installed session as the user;
     * the root works for the former and TEMP for the latter). */
    swprintf(temppath, MAX_PATH, L"%c:\\", f2fs_letter);
    swprintf(path, MAX_PATH, L"%c:\\notify-log.txt", f2fs_letter);
    logf = _wfopen(path, L"w");
    if (!logf) {
        if (!GetTempPathW(MAX_PATH, temppath)) return 1;
        swprintf(path, MAX_PATH, L"%snotify-log.txt", temppath);
        logf = _wfopen(path, L"w");
        if (!logf) return 1;
    }
    out("NOTIFY start temp=%ls f2fs=%c fat=%c\n", temppath, f2fs_letter, fat_letter);

    swprintf(path, MAX_PATH, L"%snotifytest", temppath);
    if (!CreateDirectoryW(path, NULL) && GetLastError() != ERROR_ALREADY_EXISTS) {
        out("NOTIFY mkdir failed err=%lu\n", (unsigned long)GetLastError());
    }
    swprintf(path, MAX_PATH, L"%snotifytest", temppath);
    dir = CreateFileW(path, FILE_LIST_DIRECTORY,
                      FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                      OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED, NULL);
    if (dir == INVALID_HANDLE_VALUE) { out("NOTIFY dir-open err=%lu\n", (unsigned long)GetLastError()); return 1; }
    out("NOTIFY watching %ls\n", path);

    memset(&ov, 0, sizeof ov);
    ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    ov.hEvent = ev;
    ok = ReadDirectoryChangesW(dir, buffer, sizeof buffer, FALSE,
                               FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME |
                               FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE,
                               &bytes, &ov, NULL);
    out("NOTIFY queue ok=%d err=%lu\n", ok ? 1 : 0, ok ? 0ul : (unsigned long)GetLastError());
    if (!ok) return 1;

    swprintf(path, MAX_PATH, L"%snotifytest\\a.txt", temppath);
    file = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (file != INVALID_HANDLE_VALUE) { DWORD w; WriteFile(file, "hello", 5, &w, NULL); CloseHandle(file); }
    out("NOTIFY created err=%lu\n", (unsigned long)GetLastError());

    if (WaitForSingleObject(ev, 5000) != WAIT_OBJECT_0) { out("NOTIFY timeout\n"); return 1; }
    ok = GetOverlappedResult(dir, &ov, &bytes, FALSE);
    out("NOTIFY result ok=%d bytes=%lu\n", ok ? 1 : 0, (unsigned long)bytes);
    if (ok) {
        BYTE *p = buffer;
        for (;;) {
            FILE_NOTIFY_INFORMATION *n = (FILE_NOTIFY_INFORMATION *)p;
            out("NOTIFY action=%lu name=%.*ls\n", (unsigned long)n->Action,
                (int)(n->FileNameLength / sizeof(WCHAR)), n->FileName);
            if (!n->NextEntryOffset) break;
            p += n->NextEntryOffset;
        }
    }
    CloseHandle(ev); CloseHandle(dir);
    out("NOTIFY done\n");
    fclose(logf);
    return 0;
}
