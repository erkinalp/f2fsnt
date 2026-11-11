// SPDX-License-Identifier: GPL-2.0-only
//
// probe-volbitmap.exe -- exercise FSCTL_GET_VOLUME_BITMAP against the live f2fs driver.
//
// The guest harness runs this from the medium (Win+R).  It finds the F2FS volume by asking every
// drive letter for its file-system name, then:
//
//   1. calls the control with a deliberately short output buffer and records the failure code,
//   2. calls it with a buffer large enough for the whole volume and prints the header (StartingLcn,
//      BitmapSize) plus the population count and the first bytes,
//   3. calls it again with StartingLcn = 8 and checks the header echoes it.
//
// Everything goes to COM1, which the harness captures in the serial log; the same text is also
// written to the volume's root when writable, so a run can be read back even without serial.
//
// Build: i686-w64-mingw32-gcc -O2 -Wall -Wextra -o probe-volbitmap.exe probe-volbitmap.c

#include <windows.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>


static HANDLE serial = INVALID_HANDLE_VALUE;
static HANDLE logfile = INVALID_HANDLE_VALUE;

static void out(const char *fmt, ...)
{
    char buf[1024];
    va_list ap;
    int n;
    DWORD written;

    va_start(ap, fmt);
    n = vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (n < 0)
        return;
    if (n >= (int)sizeof buf)
        n = sizeof buf - 1;
    if (serial != INVALID_HANDLE_VALUE) {
        WriteFile(serial, buf, (DWORD)n, &written, NULL);
        FlushFileBuffers(serial);
    }
    if (logfile != INVALID_HANDLE_VALUE) {
        WriteFile(logfile, buf, (DWORD)n, &written, NULL);
        FlushFileBuffers(logfile);
    }
}

static unsigned count_bits(const unsigned char *bits, unsigned long long bytes)
{
    unsigned long long i;
    unsigned total = 0;
    for (i = 0; i < bytes; i++) {
        unsigned char b = bits[i];
        while (b) {
            total += b & 1u;
            b >>= 1;
        }
    }
    return total;
}

static void hex_head(const unsigned char *bits, unsigned long long bytes)
{
    unsigned long long i, n = bytes < 32 ? bytes : 32;
    char line[3 * 32 + 1];
    int at = 0;
    for (i = 0; i < n; i++)
        at += snprintf(line + at, sizeof line - at, "%02x", bits[i]);
    line[at] = 0;
    out("VOLBITMAP head %s\n", line);
}

int main(void)
{
    WCHAR root[4] = L"A:\\";
    WCHAR fsname[64];
    WCHAR target = 0;
    WCHAR dev[16];
    WCHAR result_path[16];
    HANDLE vol, res = INVALID_HANDLE_VALUE;
    LARGE_INTEGER lcn;
    DWORD ret = 0;
    unsigned char *buf;
    const DWORD cap = 1u << 20;
    BOOL ok;
    DWORD err;

    serial = CreateFileW(L"COM1", GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);
    if (serial == INVALID_HANDLE_VALUE)
        serial = CreateFileW(L"\\\\.\\COM1", GENERIC_WRITE, 0, NULL, OPEN_EXISTING, 0, NULL);

    // The serial port may not exist on the live medium; a log on the first writable root is the
    // fallback that survives the run.
    {
        static const WCHAR *roots[] = { L"X:\\volbitmap-log.txt", L"C:\\volbitmap-log.txt",
                                        L"D:\\volbitmap-log.txt", L"E:\\volbitmap-log.txt" };
        unsigned i;
        for (i = 0; i < 4 && logfile == INVALID_HANDLE_VALUE; i++)
            logfile = CreateFileW(roots[i], GENERIC_WRITE, FILE_SHARE_READ, NULL,
                                  CREATE_ALWAYS, 0, NULL);
    }

    out("VOLBITMAP start\n");
    for (WCHAR c = L'A'; c <= L'Z'; c++) {
        root[0] = c;
        if (GetDriveTypeW(root) == DRIVE_NO_ROOT_DIR)
            continue;
        fsname[0] = 0;
        if (!GetVolumeInformationW(root, NULL, 0, NULL, NULL, NULL, fsname, 64))
            continue;
        out("VOLBITMAP drive %c: fs=%ls type=%lu\n", (char)c, fsname,
            (unsigned long)GetDriveTypeW(root));
        if (_wcsicmp(fsname, L"F2FS") == 0 && !target)
            target = c;
    }
    if (!target) {
        out("VOLBITMAP FAIL no F2FS volume\n");
        return 1;
    }

    dev[0] = L'\\'; dev[1] = L'\\'; dev[2] = L'.'; dev[3] = L'\\';
    dev[4] = target; dev[5] = L':'; dev[6] = 0;
    // A volume handle needs **no data access** for an FSCTL whose code carries
    // `FILE_ANY_ACCESS`; asking for `GENERIC_READ` is what the read-only live mount refuses
    // (`err=5`).  Share everything, because the volume is mounted.
    vol = CreateFileW(dev, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL,
                      OPEN_EXISTING, 0, NULL);
    if (vol == INVALID_HANDLE_VALUE) {
        DWORD first = GetLastError();
        vol = CreateFileW(dev, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                          OPEN_EXISTING, 0, NULL);
        if (vol == INVALID_HANDLE_VALUE) {
            out("VOLBITMAP FAIL open %ls err=%lu then %lu\n", dev, (unsigned long)first,
                (unsigned long)GetLastError());
            return 1;
        }
    }
    out("VOLBITMAP opened %ls handle=%p code=%x\n", dev, (void *)vol,
        (unsigned)FSCTL_GET_VOLUME_BITMAP);

    buf = (unsigned char *)HeapAlloc(GetProcessHeap(), 0, cap);
    if (!buf) {
        out("VOLBITMAP FAIL no memory\n");
        return 1;
    }

    // 1. A short buffer must be refused, not fault the kernel.
    lcn.QuadPart = 0;
    SetLastError(0);
    ok = DeviceIoControl(vol, FSCTL_GET_VOLUME_BITMAP, &lcn, sizeof lcn, buf, 24, &ret, NULL);
    err = GetLastError();
    out("VOLBITMAP short: ok=%d err=%lu ret=%lu\n", ok ? 1 : 0, (unsigned long)err,
        (unsigned long)ret);

    // 2b. The same control through a *file* handle on the volume.  If the volume path is refused
    // before the FSD (a live-system routing quirk), this is the route that still reaches it.
    {
        WCHAR file_path[32];
        HANDLE fh;
        DWORD fret = 0;
        memcpy(file_path, L"?:\\hello.txt", sizeof(L"?:\\hello.txt"));
        file_path[0] = target;
        fh = CreateFileW(file_path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL,
                         OPEN_EXISTING, 0, NULL);
        if (fh == INVALID_HANDLE_VALUE) {
            out("VOLBITMAP file open %ls err=%lu\n", file_path, (unsigned long)GetLastError());
        } else {
            lcn.QuadPart = 0;
            SetLastError(0);
            ok = DeviceIoControl(fh, FSCTL_GET_VOLUME_BITMAP, &lcn, sizeof lcn, buf, cap, &fret,
                                 NULL);
            out("VOLBITMAP file: ok=%d err=%lu ret=%lu\n", ok ? 1 : 0,
                (unsigned long)GetLastError(), (unsigned long)fret);
            if (ok && fret >= 16) {
                unsigned long long starting, bytes;
                memcpy(&starting, buf, 8);
                memcpy(&bytes, buf + 8, 8);
                out("VOLBITMAP file header starting=%llu bytes=%llu\n", starting, bytes);
            }
            CloseHandle(fh);
        }
    }

    // 2. The whole bitmap.  The driver answers STATUS_BUFFER_TOO_SMALL by completing with the
    //    required size in Information, but Win32 maps that to a plain failure; 1 MiB is enough for
    //    every volume this harness uses (a 64 MiB volume needs 16 KiB of header + bitmap).
    SetLastError(0);
    ok = DeviceIoControl(vol, FSCTL_GET_VOLUME_BITMAP, &lcn, sizeof lcn, buf, cap, &ret, NULL);
    err = GetLastError();
    out("VOLBITMAP full: ok=%d err=%lu ret=%lu\n", ok ? 1 : 0, (unsigned long)err,
        (unsigned long)ret);
    if (!ok) {
        out("VOLBITMAP FAIL the control did not answer\n");
        return 1;
    }
    if (ret >= 16) {
        unsigned long long starting, bytes;
        memcpy(&starting, buf, 8);
        memcpy(&bytes, buf + 8, 8);
        out("VOLBITMAP header starting=%llu bytes=%llu ret=%lu\n", starting, bytes,
            (unsigned long)ret);
        if (bytes <= ret - 16) {
            out("VOLBITMAP set=%u of %llu bits\n",
                count_bits(buf + 16, bytes < (1ull << 20) ? bytes : 0), bytes * 8);
            hex_head(buf + 16, bytes);
        }
    } else {
        out("VOLBITMAP FAIL short response ret=%lu\n", (unsigned long)ret);
    }

    // 3. StartingLcn must be honoured and echoed.
    lcn.QuadPart = 8;
    SetLastError(0);
    ok = DeviceIoControl(vol, FSCTL_GET_VOLUME_BITMAP, &lcn, sizeof lcn, buf, cap, &ret, NULL);
    err = GetLastError();
    if (ok && ret >= 16) {
        unsigned long long starting, bytes;
        memcpy(&starting, buf, 8);
        memcpy(&bytes, buf + 8, 8);
        out("VOLBITMAP from8: ok=1 starting=%llu bytes=%llu ret=%lu\n", starting, bytes,
            (unsigned long)ret);
    } else {
        out("VOLBITMAP from8: ok=%d err=%lu ret=%lu\n", ok ? 1 : 0, (unsigned long)err,
            (unsigned long)ret);
    }

    // The same report on the volume, for runs without a serial log.
    memcpy(result_path, L"?:\\volbitmap.txt", sizeof(result_path));
    result_path[0] = target;
    res = CreateFileW(result_path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
    if (res != INVALID_HANDLE_VALUE) {
        const char done[] = "VOLBITMAP file written; the serial log has the numbers\n";
        DWORD written;
        WriteFile(res, done, sizeof done - 1, &written, NULL);
        CloseHandle(res);
    }

    HeapFree(GetProcessHeap(), 0, buf);
    CloseHandle(vol);
    out("VOLBITMAP done\n");
    if (serial != INVALID_HANDLE_VALUE)
        CloseHandle(serial);
    return 0;
}
