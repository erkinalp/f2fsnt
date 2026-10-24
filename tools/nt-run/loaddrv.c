/* Loads a kernel driver by service key and probes what the kernel exposes.
 *
 * Written in C rather than Rust because Rust's std calls `WaitOnAddress`, which ReactOS 0.4.16 does
 * not implement -- the driver under test is no_std and unaffected, but the harness cannot be.
 *
 * `sc start` cannot be used for this: on ReactOS's live environment the SCM's database is built at
 * boot, so a service key added afterwards is invisible to it and `sc start` answers ERROR 1060 while
 * `reg query` shows the key present and correct.  `NtLoadDriver` reads the key it is handed.
 *
 * Two things this learned the hard way:
 *   * `CurrentControlSet` is a link, and `NtLoadDriver` answered STATUS_OBJECT_PATH_NOT_FOUND
 *     (0xC000003A) for the path through it, so each candidate control-set path is tried in turn;
 *   * a raw-disk `ReadFile` needs a **sector-aligned** buffer as well as an aligned offset, and a
 *     stack array is not: the read failed with ERROR_INVALID_PARAMETER until this used one.
 */
#include <windows.h>
#include <stdio.h>
#include <string.h>
#include <wchar.h>

typedef LONG NTSTATUS;
/* Declared here rather than taken from winternl.h, which does not expose UNICODE_STRING unless a
 * minimum Windows version is set -- this struct's layout is fixed and documented, so owning it is
 * both simpler and honest about what is being passed to NtLoadDriver. */
typedef struct _MY_UNICODE_STRING {
    USHORT Length;
    USHORT MaximumLength;
    PWSTR  Buffer;
} MY_UNICODE_STRING;
typedef NTSTATUS (NTAPI *PFN_NtLoadDriver)(MY_UNICODE_STRING *);
typedef NTSTATUS (NTAPI *PFN_NtUnloadDriver)(MY_UNICODE_STRING *);

static int enable_privilege(void)
{
    HANDLE token;
    TOKEN_PRIVILEGES tp;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &token))
        return -1;
    tp.PrivilegeCount = 1;
    if (!LookupPrivilegeValueW(NULL, L"SeLoadDriverPrivilege", &tp.Privileges[0].Luid))
        return -1;
    tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
    if (!AdjustTokenPrivileges(token, FALSE, &tp, 0, NULL, NULL))
        return -1;
    return GetLastError() == ERROR_SUCCESS ? 0 : -1;
}

static void set_path(MY_UNICODE_STRING *us, WCHAR *buf, const char *ascii)
{
    int n = MultiByteToWideChar(CP_ACP, 0, ascii, -1, buf, 512);
    us->Buffer = buf;
    us->Length = (USHORT)((n - 1) * sizeof(WCHAR));
    us->MaximumLength = (USHORT)(us->Length + sizeof(WCHAR));
}

/* A sector-aligned scratch buffer: the kernel's disk read refuses an unaligned one. */
static __attribute__((aligned(4096))) unsigned char sector[1024];

static void probe(void)
{
    DWORD mask = GetLogicalDrives();
    HANDLE h;

    printf("--- probe ---\n");
    printf("logical drives mask: %#lx  (bit0=A:, bit3=D:)\n", (unsigned long)mask);

    h = CreateFileA("\\\\.\\PhysicalDrive0", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
                    NULL, OPEN_EXISTING, 0, NULL);
    printf("open \\\\.\\PhysicalDrive0: %s (err %lu)\n",
           h == INVALID_HANDLE_VALUE ? "failed" : "OPEN", (unsigned long)GetLastError());
    if (h != INVALID_HANDLE_VALUE)
    {
        LARGE_INTEGER off;
        DWORD n = 0;
        off.QuadPart = 1024;
        if (SetFilePointerEx(h, off, NULL, FILE_BEGIN) &&
            ReadFile(h, sector, 512, &n, NULL) && n == 512)
        {
            printf("  superblock@1024 = %02x %02x %02x %02x%s\n",
                   sector[0], sector[1], sector[2], sector[3],
                   (sector[0] == 0x10 && sector[1] == 0x20 && sector[2] == 0xF5 && sector[3] == 0xF2)
                       ? "  <-- F2FS magic" : "");
        }
        else
            printf("  aligned read at 1024 failed (err %lu)\n", (unsigned long)GetLastError());
        CloseHandle(h);
    }

    /* The thing actually wanted: a drive letter serving the files sload.f2fs wrote. */
    for (char c = 'A'; c <= 'Z'; c++)
    {
        char path[64];
        sprintf(path, "%c:\\hello.txt", c);
        h = CreateFileA(path, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING, 0, NULL);
        if (h != INVALID_HANDLE_VALUE)
        {
            char buf[64] = {0};
            DWORD n = 0;
            ReadFile(h, buf, sizeof buf - 1, &n, NULL);
            printf("READ %s -> \"%s\"\n", path, buf);
            CloseHandle(h);
        }
    }
    printf("--- probe done ---\n");
}

int main(int argc, char **argv)
{
    HMODULE ntdll = GetModuleHandleA("ntdll.dll");
    PFN_NtLoadDriver load = (PFN_NtLoadDriver)GetProcAddress(ntdll, "NtLoadDriver");
    WCHAR buf[512];
    MY_UNICODE_STRING key;
    NTSTATUS st = 0;
    static const char *candidates[] = {
        "\\Registry\\Machine\\SYSTEM\\CurrentControlSet\\Services\\f2fs",
        "\\Registry\\Machine\\SYSTEM\\ControlSet001\\Services\\f2fs",
        "\\Registry\\Machine\\System\\ControlSet001\\Services\\f2fs",
    };
    /* A control: a driver service that certainly exists.  If this also answers
     * STATUS_OBJECT_PATH_NOT_FOUND then the *path form* is wrong and the f2fs key was never the
     * problem; if it answers something else, the path form is right and the key is. */
    static const char *control = "\\Registry\\Machine\\SYSTEM\\CurrentControlSet\\Services\\Null";

    printf("=== f2fs driver loader ===\n");
    printf("privilege: %s\n", enable_privilege() == 0 ? "enabled" : "FAILED");

    for (int i = 0; i < (int)(sizeof candidates / sizeof candidates[0]); i++)
    {
        set_path(&key, buf, candidates[i]);
        st = load(&key);
        printf("NtLoadDriver(%s) -> %#010lx%s\n", candidates[i], (unsigned long)st,
               st == 0 ? "  <-- LOADED" :
               st == (NTSTATUS)0xC000010E ? "  (already loaded)" : "");
        if (st == 0 || st == (NTSTATUS)0xC000010E)
            break;
    }

    {
        NTSTATUS cs;
        set_path(&key, buf, control);
        cs = load(&key);
        printf("control NtLoadDriver(...\\Services\\Null) -> %#010lx%s\n", (unsigned long)cs,
               cs == (NTSTATUS)0xC000003A ? "  (same status: path form is the problem)" : "");
    }

    if (argc > 1 && strcmp(argv[1], "unload") == 0)
    {
        PFN_NtUnloadDriver unload = (PFN_NtUnloadDriver)GetProcAddress(ntdll, "NtUnloadDriver");
        set_path(&key, buf, candidates[0]);
        printf("NtUnloadDriver -> %#010lx\n", (unsigned long)unload(&key));
        return 0;
    }
    probe();
    return 0;
}
