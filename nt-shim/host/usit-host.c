/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * usit-host: load `usit.dll` the way `fmifs.dll` would, and print the verdict.
 *
 * This is the *caller* half of the DLL test: `LoadLibraryA` by name, `GetProcAddress` of
 * the one export, then the call.  It contains no checking logic and no knowledge of the
 * format -- if it printed a verdict, the verdict came out of the DLL.
 *
 * `F2fsVerdict` mirrors `#[repr(C)] struct F2fsVerdict { status: c_int, problems: u64 }`
 * in ../src/lib.rs.  On i686 that is 12 bytes, so both sides return it through a hidden
 * pointer; the agreement is *measured* by the verdict being correct, not assumed from the
 * declarations matching.
 *
 * Built with mingw gcc, i686, because the DLL is a PE32 image:
 *   i686-w64-mingw32-gcc -O2 -Wall -Wextra -o usit-host.exe usit-host.c
 * Run with usit.dll in the same directory (LoadLibraryA searches the executable's own
 * directory first, which is also where Windows' loader would look for a provider).
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>

/* Same shape as the Rust `#[repr(C)]` struct; 0 = clean, 1 = problems, 2 = not checkable. */
typedef struct {
    int status;
    unsigned long long problems;
} F2fsVerdict;

typedef F2fsVerdict(__cdecl *f2fs_check_fn)(const char *path);

int main(int argc, char **argv)
{
    HMODULE dll;
    f2fs_check_fn check;
    F2fsVerdict verdict;
    const char *what;

    if (argc != 2) {
        fprintf(stderr, "usage: %s <image path as Win32 sees it, e.g. Z:\\var\\tmp\\x.img>\n",
                argv[0]);
        return 64;
    }

    dll = LoadLibraryA("usit.dll");
    if (dll == NULL) {
        fprintf(stderr, "LoadLibraryA(\"usit.dll\") failed: GetLastError()=%lu\n",
                (unsigned long)GetLastError());
        return 70;
    }
    printf("loaded usit.dll at %p\n", (void *)dll);

    check = (f2fs_check_fn)(void *)GetProcAddress(dll, "f2fs_usit_check");
    if (check == NULL) {
        fprintf(stderr, "GetProcAddress(\"f2fs_usit_check\") failed: GetLastError()=%lu\n",
                (unsigned long)GetLastError());
        FreeLibrary(dll);
        return 71;
    }
    printf("f2fs_usit_check at %p, checking %s\n", (void *)check, argv[1]);

    verdict = check(argv[1]);

    what = verdict.status == 0 ? "clean"
         : verdict.status == 1 ? "problems found"
         : verdict.status == 2 ? "could not be checked"
                               : "unknown status";
    printf("verdict: status=%d (%s) problems=%llu\n", verdict.status, what, verdict.problems);

    FreeLibrary(dll);
    /* The exit code carries the verdict, so a runner can compare it with the CLI's. */
    return verdict.status == 0 ? 0 : verdict.status == 1 ? 1 : verdict.status == 2 ? 2 : 3;
}
