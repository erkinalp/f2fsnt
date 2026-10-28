/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * fmifs-host: call `uf2fs.dll`'s exports directly, with a callback that prints every message.
 *
 * This is the *caller* half of the fmifs test.  It declares the types the way the ReactOS headers
 * declare them (each declaration below names its source file and line), loads the DLL by name with
 * `LoadLibraryA` the way `fmifs.dll` does (`dll/win32/fmifs/init.c:43`), resolves the exports with
 * `GetProcAddress` (`init.c:51-55`, `104-113`) and calls them.
 *
 * It contains no F2FS knowledge: every number it prints either came out of the DLL or is a parameter
 * it was told to pass.  A DLL that always answered "success" would still be contradicted by the
 * image afterwards -- `format` writes a volume the Linux CLI then checks, and `chkdsk` on a
 * CLI-corrupted image must report problems.
 *
 * What this program does NOT do: it is not `fmifs.dll`, and it never loads one.  It calls the
 * provider's exports with the arguments it is told to use, so it proves the *entry points* work under
 * Wine and nothing at all about whether Windows' `fmifs.dll` would call them the same way.
 *
 * Build (mingw, i686, because the DLL is PE32):
 *   i686-w64-mingw32-gcc -O2 -Wall -Wextra -o run/fmifs-host.exe fmifs-host.c
 * Run with uf2fs.dll beside the .exe (LoadLibraryA searches the executable's directory first).
 *
 * Modes:
 *   classify                                    -- GetProcAddress all five names, as init.c:104-113 does
 *                                                  (Format and Chkdsk resolve; FormatEx/ChkdskEx do
 *                                                  not, by design -- see src/entry.rs)
 *   pformat <img> [cluster] [label]             -- the plain `Format`, PULIB_FORMAT, 7 args
 *   pchkdsk <img> [flags]                       -- the plain `Chkdsk`, PULIB_CHKDSK, 11 args
 *   format  <img> [fsname] [label]              -- fmifs.dll's OWN Format, on the prefixed name
 *   formatex<img> <cluster> [fsname] [label]    -- fmifs.dll's own FormatEx, prefixed
 *   chkdsk  <img> [fsname] [flags]              -- fmifs.dll's own Chkdsk, prefixed
 *   chkdskex<img> [fsname] [flags]              -- fmifs.dll's own ChkdskEx, prefixed
 *
 * The `p*` modes are what `fmifs.dll` would call on a provider; the others are the API fmifs
 * *publishes*, kept so both shapes can be driven and compared from one binary.
 * Add `-x` anywhere to make the callback return FALSE on its first message, or `-xN` to make it
 * return FALSE on message N (the "stop" path, and the test that a stop *after* work has started
 * is still honoured rather than only the one before anything happens).
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

/* ------------------------------------------------------------------------------------------- */
/* Types, transcribed from headers that were read.                                              */
/* ------------------------------------------------------------------------------------------- */

/* CALLBACKCOMMAND -- sdk/include/reactos/libs/fmifs/fmifs.h:81-100.  All seventeen members, in
 * declaration order, with their values written out so this file fails loudly if the DLL and the host
 * ever disagree about one: a wrong number would print the wrong name in the transcript. */
typedef enum {
    PROGRESS = 0,
    DONEWITHSTRUCTURE = 1,
    UNKNOWN2 = 2,
    UNKNOWN3 = 3,
    UNKNOWN4 = 4,
    UNKNOWN5 = 5,
    INSUFFICIENTRIGHTS = 6,
    FSNOTSUPPORTED = 7,
    VOLUMEINUSE = 8,
    UNKNOWN9 = 9,
    UNKNOWNA = 10,
    DONE = 11,
    UNKNOWNC = 12,
    UNKNOWND = 13,
    OUTPUT = 14,
    STRUCTUREPROGRESS = 15,
    CLUSTERSIZETOOSMALL = 16
} CALLBACKCOMMAND;

/* FMIFS_MEDIA_FLAG -- fmifs.h:51-78.  Only the three named members are listed; the rest of the
 * 0..23 range is FMIFS_UNKNOWNn, and the explicit values are the header's positions. */
typedef enum {
    FMIFS_FLOPPY = 8,
    FMIFS_REMOVABLE = 11,
    FMIFS_HARDDISK = 12
} FMIFS_MEDIA_FLAG;

/* TEXTOUTPUT -- fmifs.h:30-34: { ULONG Lines; PCHAR Output; } */
typedef struct {
    ULONG Lines;
    PCHAR Output;
} TEXTOUTPUT, *PTEXTOUTPUT;

/* UNICODE_STRING -- /usr/i686-w64-mingw32/include/winternl.h:37-41 (identical to ReactOS's
 * sdk/include/ndk/umtypes.h:143-148): { USHORT Length; USHORT MaximumLength; PWSTR Buffer; }
 * `Length` is in BYTES. */
typedef struct {
    USHORT Length;
    USHORT MaximumLength;
    PWSTR Buffer;
} UNICODE_STRING_HOST, *PUNICODE_STRING_HOST;

/* MEDIA_TYPE -- sdk/include/psdk/winioctl.h:339-366, `typedef enum _MEDIA_TYPE {...} MEDIA_TYPE;`.
 * A C enum, so `int`-sized; passed by value in a 32-bit slot. */
typedef int MEDIA_TYPE_ABI;

/* PFMIFSCALLBACK -- fmifs.h:102-107.  `BOOLEAN` is `typedef BYTE BOOLEAN` (winnt.h:637), i.e. one
 * byte, and `NTAPI` is stdcall. */
typedef BOOLEAN(WINAPI *PFMIFSCALLBACK)(CALLBACKCOMMAND Command, ULONG SubAction, PVOID ActionInfo);

/* The two shapes.  `Format`/`FormatEx`/`Chkdsk`/`ChkdskEx` are fmifs.h:109-168 (what fmifs.dll
 * exports); `provider_*` are PULIB_FORMAT/PULIB_CHKDSK at fmifs.h:232-240 / 216-228 (what ReactOS's
 * fmifs.dll calls on a provider).  They are different signatures and the DLL exports both. */
typedef VOID(WINAPI *format_fn)(PWCHAR DriveRoot, FMIFS_MEDIA_FLAG MediaFlag, PWCHAR Format,
                                PWCHAR Label, BOOLEAN QuickFormat, PFMIFSCALLBACK Callback);
typedef VOID(WINAPI *formatex_fn)(PWCHAR DriveRoot, FMIFS_MEDIA_FLAG MediaFlag, PWCHAR Format,
                                  PWCHAR Label, BOOLEAN QuickFormat, ULONG ClusterSize,
                                  PFMIFSCALLBACK Callback);
typedef VOID(WINAPI *chkdsk_fn)(PWCHAR DriveRoot, PWCHAR Format, BOOLEAN CorrectErrors,
                                BOOLEAN Verbose, BOOLEAN CheckOnlyIfDirty, BOOLEAN ScanDrive,
                                PVOID Unused2, PVOID Unused3, PFMIFSCALLBACK Callback);
typedef BOOLEAN(WINAPI *provider_format_fn)(PUNICODE_STRING_HOST DriveRoot,
                                            PFMIFSCALLBACK Callback, BOOLEAN QuickFormat,
                                            BOOLEAN BackwardCompatible, MEDIA_TYPE_ABI MediaType,
                                            PUNICODE_STRING_HOST Label, ULONG ClusterSize);
typedef BOOLEAN(WINAPI *provider_chkdsk_fn)(PUNICODE_STRING_HOST DriveRoot,
                                            PFMIFSCALLBACK Callback, BOOLEAN FixErrors,
                                            BOOLEAN Verbose, BOOLEAN CheckOnlyIfDirty,
                                            BOOLEAN ScanDrive, PVOID p1, PVOID p2, PVOID p3,
                                            PVOID p4, PULONG ExitStatus);

/* The layout facts the Rust side asserts too.  If either side is wrong these fire at compile time
 * instead of the call reading the other side's memory. */
_Static_assert(sizeof(BOOLEAN) == 1, "BOOLEAN is one byte (winnt.h:637)");
_Static_assert(sizeof(CALLBACKCOMMAND) == 4, "a C enum is int-sized, so 4 bytes on i386");
_Static_assert(sizeof(FMIFS_MEDIA_FLAG) == 4, "a C enum is int-sized");
_Static_assert(sizeof(TEXTOUTPUT) == 8, "ULONG + PCHAR on i386");
_Static_assert(sizeof(UNICODE_STRING_HOST) == 8, "two USHORTs + pointer on i386");
_Static_assert(sizeof(MEDIA_TYPE_ABI) == 4, "MEDIA_TYPE is a C enum");

/* ------------------------------------------------------------------------------------------- */
/* The callback.                                                                               */
/* ------------------------------------------------------------------------------------------- */

static const char *command_name(CALLBACKCOMMAND c)
{
    switch (c) {
    case PROGRESS: return "PROGRESS";
    case DONEWITHSTRUCTURE: return "DONEWITHSTRUCTURE";
    case UNKNOWN2: return "UNKNOWN2";
    case UNKNOWN3: return "UNKNOWN3";
    case UNKNOWN4: return "UNKNOWN4";
    case UNKNOWN5: return "UNKNOWN5";
    case INSUFFICIENTRIGHTS: return "INSUFFICIENTRIGHTS";
    case FSNOTSUPPORTED: return "FSNOTSUPPORTED";
    case VOLUMEINUSE: return "VOLUMEINUSE";
    case UNKNOWN9: return "UNKNOWN9";
    case UNKNOWNA: return "UNKNOWNA";
    case DONE: return "DONE";
    case UNKNOWNC: return "UNKNOWNC";
    case UNKNOWND: return "UNKNOWND";
    case OUTPUT: return "OUTPUT";
    case STRUCTUREPROGRESS: return "STRUCTUREPROGRESS";
    case CLUSTERSIZETOOSMALL: return "CLUSTERSIZETOOSMALL";
    }
    return "OUT-OF-RANGE";
}

static int g_stop_after = 0;      /* 0 = never stop; N = answer FALSE on the Nth message */
static int g_messages = 0;
static int g_done_seen = 0;
static int g_done_success = -1;   /* -1 until a DONE arrives */
static ULONG g_done_status = 0;

/* `-x` or `-xN`.  `-x` is message 1; `-x3` answers FALSE on the third message, which is the only
 * way to test that a stop arriving *after* the operation started is honoured. */
static int is_stop_flag(const char *arg)
{
    if (arg[0] != '-' || arg[1] != 'x') {
        return 0;
    }
    if (arg[2] == '\0') {
        return 1;
    }
    for (const char *p = arg + 2; *p != '\0'; p++) {
        if (*p < '0' || *p > '9') {
            return 0;
        }
    }
    return 1;
}

/* Every message is printed with its numeric command and its name, so a DLL that sends the right
 * number with the wrong meaning is visible rather than plausible. */
static BOOLEAN WINAPI trace_callback(CALLBACKCOMMAND command, ULONG sub_action, PVOID action_info)
{
    g_messages++;
    printf("[cb] cmd=%s(%d) sub=%lu actioninfo=%p\n", command_name(command), (int)command,
           (unsigned long)sub_action, action_info);
    if (command == OUTPUT && action_info != NULL) {
        PTEXTOUTPUT text = (PTEXTOUTPUT)action_info;
        printf("[cb]   OUTPUT.Lines=%lu OUTPUT.Output=\"%s\"\n", (unsigned long)text->Lines,
               text->Output != NULL ? text->Output : "(null)");
    } else if (command == DONE) {
        /* fmifs.h: DONE carries a BOOLEAN* -- the shapes fmifs.dll itself uses at
         * chkdsk.c:95 and format.c:137. */
        BOOLEAN *ok = (BOOLEAN *)action_info;
        g_done_seen = 1;
        g_done_status = sub_action;
        g_done_success = (ok != NULL) ? (int)*ok : -2;
        printf("[cb]   DONE status=%lu success=%d%s\n", (unsigned long)sub_action, g_done_success,
               ok == NULL ? " (ActionInfo was NULL)" : "");
    } else if (command == PROGRESS) {
        printf("[cb]   PROGRESS percentage=%lu (SubAction; ActionInfo is NULL)\n",
               (unsigned long)sub_action);
    } else if (action_info != NULL) {
        printf("[cb]   (ActionInfo not interpreted: the header associates no structure with %s)\n",
               command_name(command));
    }
    if (g_stop_after != 0 && g_messages >= g_stop_after) {
        printf("[cb] returning FALSE on message %d: the caller asks the DLL to stop\n", g_messages);
        return 0;
    }
    return 1;
}

/* ------------------------------------------------------------------------------------------- */
/* Helpers.                                                                                    */
/* ------------------------------------------------------------------------------------------- */

static void die(const char *what)
{
    fprintf(stderr, "%s failed: GetLastError()=%lu\n", what, (unsigned long)GetLastError());
    exit(70);
}

static WCHAR *to_wide(const char *text)
{
    int n = MultiByteToWideChar(CP_ACP, 0, text, -1, NULL, 0);
    WCHAR *wide = (WCHAR *)calloc((size_t)(n > 0 ? n : 1), sizeof(WCHAR));
    if (wide == NULL) {
        die("calloc");
    }
    MultiByteToWideChar(CP_ACP, 0, text, -1, wide, n);
    return wide;
}

static void fill_unicode_string(UNICODE_STRING_HOST *us, WCHAR *text)
{
    size_t len = wcslen(text);
    us->Buffer = text;
    us->Length = (USHORT)(len * sizeof(WCHAR));
    us->MaximumLength = (USHORT)(us->Length + sizeof(WCHAR));
}

static void report_summary(const char *what)
{
    printf("summary: %s messages=%d", what, g_messages);
    if (g_done_seen) {
        printf(" done_status=%lu done_success=%d", (unsigned long)g_done_status, g_done_success);
    } else {
        printf(" done=none%s", strncmp(what, "p", 1) == 0
                                     ? " (expected: the provider shape lets fmifs emit DONE)"
                                     : " (the DLL sent no DONE at all)");
    }
    printf("\n");
}

/* ------------------------------------------------------------------------------------------- */
/* Modes.                                                                                      */
/* ------------------------------------------------------------------------------------------- */

static HMODULE load(void)
{
    HMODULE dll = LoadLibraryA("uf2fs.dll");
    if (dll == NULL) {
        die("LoadLibraryA(\"uf2fs.dll\")");
    }
    printf("loaded uf2fs.dll at %p\n", (void *)dll);
    return dll;
}

static void *resolve(HMODULE dll, const char *name)
{
    void *fn = (void *)GetProcAddress(dll, name);
    printf("GetProcAddress(\"%s\") -> %p%s\n", name, fn, fn == NULL ? "   NOT FOUND" : "");
    return fn;
}

/* `init.c:104-113`: fmifs decides a provider is one by counting how many of five names resolve. */
static int mode_classify(void)
{
    static const char *names[] = {"Chkdsk", "ChkdskEx", "Extend", "Format", "FormatEx"};
    HMODULE dll = load();
    int count = 0;
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        if (resolve(dll, names[i]) != NULL) {
            count++;
        }
    }
    printf("classification: ProcCount=%d (init.c:104-113); a provider is anything above 0\n", count);
    FreeLibrary(dll);
    return count > 0 ? 0 : 1;
}

int main(int argc, char **argv)
{
    const char *mode;
    int argi = 1;

    if (argc < 2) {
        fprintf(stderr,
                "usage: %s <classify|format|formatex|chkdsk|chkdskex|pformat|pchkdsk> <args> [-x[N]]\n",
                argv[0]);
        return 64;
    }
    /* `-x` / `-xN` anywhere: the callback returns FALSE on message 1, or on message N. */
    for (int i = 1; i < argc; i++) {
        if (is_stop_flag(argv[i])) {
            g_stop_after = (argv[i][2] == '\0') ? 1 : atoi(argv[i] + 2);
        }
    }
    mode = argv[argi++];

    if (strcmp(mode, "classify") == 0) {
        return mode_classify();
    }

    if (strcmp(mode, "format") == 0 || strcmp(mode, "formatex") == 0) {
        /* format  <img> [fsname] [label]     -> cluster 0
         * formatex<img> <cluster> [fsname] [label] */
        const char *image;
        ULONG cluster = 0;
        const char *fsname = "F2FS";
        const char *label = "fmifs-host";
        HMODULE dll;
        WCHAR *wide_image, *wide_fs, *wide_label;
        int rc;

        if (argc < 3) {
            fprintf(stderr, "usage: %s %s <img> [cluster] [fsname] [label]\n", argv[0], mode);
            return 64;
        }
        image = argv[argi++];
        if (strcmp(mode, "formatex") == 0) {
            if (argi >= argc) {
                fprintf(stderr, "formatex needs a cluster size\n");
                return 64;
            }
            cluster = (ULONG)strtoul(argv[argi++], NULL, 0);
        }
        if (argi < argc && !is_stop_flag(argv[argi])) {
            fsname = argv[argi++];
        }
        if (argi < argc && !is_stop_flag(argv[argi])) {
            label = argv[argi++];
        }
        dll = load();
        wide_image = to_wide(image);
        wide_fs = to_wide(fsname);
        wide_label = to_wide(label);
        printf("calling %s(\"%s\", FMIFS_HARDDISK, \"%s\", \"%s\", quick=1, cluster=%lu)\n",
               strcmp(mode, "format") == 0 ? "Format" : "FormatEx", image, fsname, label,
               (unsigned long)cluster);
        if (strcmp(mode, "format") == 0) {
            format_fn fn = (format_fn)resolve(dll, "f2fs_uf2fs_fmifs_format");
            if (fn == NULL) {
                return 71;
            }
            fn(wide_image, FMIFS_HARDDISK, wide_fs, wide_label, 1, trace_callback);
            printf("Format returned (it is VOID; the result must come through DONE)\n");
        } else {
            formatex_fn fn = (formatex_fn)resolve(dll, "f2fs_uf2fs_fmifs_formatex");
            if (fn == NULL) {
                return 71;
            }
            fn(wide_image, FMIFS_HARDDISK, wide_fs, wide_label, 1, cluster, trace_callback);
            printf("FormatEx returned (it is VOID; the result must come through DONE)\n");
        }
        report_summary(mode);
        FreeLibrary(dll);
        free(wide_image);
        free(wide_fs);
        free(wide_label);
        if (!g_done_seen) {
            return 72; /* no DONE at all: nothing was reported, which is a contract failure */
        }
        /* The exit code carries the verdict: 0 the request was done and the volume is clean,
         * 1 the request was done and found problems, 2 could not be checked, 3 refused/failed. */
        rc = (g_done_success != 1) ? 3 : (g_done_status == 0 ? 0 : g_done_status == 1 ? 1 : 2);
        printf("exit %d (DONE success=%d status=%lu)\n", rc, g_done_success,
               (unsigned long)g_done_status);
        return rc;
    }

    if (strcmp(mode, "chkdsk") == 0 || strcmp(mode, "chkdskex") == 0) {
        const char *image;
        const char *fsname = "F2FS";
        BOOLEAN fix = 0, verbose = 0, only_dirty = 0, scan = 0;
        HMODULE dll;
        WCHAR *wide_image, *wide_fs;
        int rc;

        if (argc < 3) {
            fprintf(stderr, "usage: %s %s <img> [fsname] [-f] [-v] [-d] [-s] [-x[N]]\n", argv[0], mode);
            return 64;
        }
        image = argv[argi++];
        for (; argi < argc; argi++) {
            if (strcmp(argv[argi], "-f") == 0) {
                fix = 1;
            } else if (strcmp(argv[argi], "-v") == 0) {
                verbose = 1;
            } else if (strcmp(argv[argi], "-d") == 0) {
                only_dirty = 1;
            } else if (strcmp(argv[argi], "-s") == 0) {
                scan = 1;
            } else if (!is_stop_flag(argv[argi])) {
                fsname = argv[argi];
            }
        }
        dll = load();
        wide_image = to_wide(image);
        wide_fs = to_wide(fsname);
        printf("calling %s(\"%s\", \"%s\", correct=%d, verbose=%d, only_if_dirty=%d, scan=%d)\n",
               strcmp(mode, "chkdsk") == 0 ? "Chkdsk" : "ChkdskEx", image, fsname, fix, verbose,
               only_dirty, scan);
        {
            chkdsk_fn fn = (chkdsk_fn)resolve(dll, strcmp(mode, "chkdsk") == 0
                                                    ? "f2fs_uf2fs_fmifs_chkdsk"
                                                    : "f2fs_uf2fs_fmifs_chkdskex");
            if (fn == NULL) {
                return 71;
            }
            fn(wide_image, wide_fs, fix, verbose, only_dirty, scan, NULL, NULL, trace_callback);
        }
        printf("%s returned (it is VOID; the result must come through DONE)\n", mode);
        report_summary(mode);
        FreeLibrary(dll);
        free(wide_image);
        free(wide_fs);
        if (!g_done_seen) {
            return 72;
        }
        rc = (g_done_success != 1) ? 3 : (g_done_status == 0 ? 0 : g_done_status == 1 ? 1 : 2);
        printf("exit %d (DONE success=%d status=%lu)\n", rc, g_done_success,
               (unsigned long)g_done_status);
        return rc;
    }

    if (strcmp(mode, "pformat") == 0) {
        /* The provider shape: PUNICODE_STRINGs, no file-system name, BOOLEAN return. */
        const char *image;
        ULONG cluster = 0;
        const char *label = "provider-format";
        HMODULE dll;
        WCHAR *wide_image, *wide_label;
        UNICODE_STRING_HOST us_image, us_label;
        provider_format_fn fn;
        int rc;

        if (argc < 3) {
            fprintf(stderr, "usage: %s pformat <img> [cluster] [label]\n", argv[0]);
            return 64;
        }
        image = argv[argi++];
        if (argi < argc && !is_stop_flag(argv[argi])) {
            /* A numeric argument is the cluster size; anything else is taken as the label. */
            char *end = NULL;
            unsigned long value = strtoul(argv[argi], &end, 0);
            if (end != NULL && *end == '\0' && end != argv[argi]) {
                cluster = (ULONG)value;
                argi++;
            }
        }
        if (argi < argc && !is_stop_flag(argv[argi])) {
            label = argv[argi++];
        }
        dll = load();
        wide_image = to_wide(image);
        wide_label = to_wide(label);
        fill_unicode_string(&us_image, wide_image);
        fill_unicode_string(&us_label, wide_label);
        /* 12 = FixedMedia in the MEDIA_TYPE enum (sdk/include/psdk/winioctl.h:339-366); the enum is
         * a different one from FMIFS_MEDIA_FLAG even though 11/12 coincide in both. */
        printf("calling provider Format(PUNICODE_STRING \"%s\", cb, quick=1, backward=0, "
               "MediaType=FixedMedia(12), PUNICODE_STRING \"%s\", cluster=%lu)\n",
               image, label, (unsigned long)cluster);
        fn = (provider_format_fn)resolve(dll, "Format");
        if (fn == NULL) {
            return 71;
        }
        rc = (int)fn(&us_image, trace_callback, 1, 0, 12, &us_label, cluster);
        printf("provider Format returned %d (%s)\n", rc, rc != 0 ? "success" : "failure");
        report_summary("pformat");
        FreeLibrary(dll);
        free(wide_image);
        free(wide_label);
        return rc != 0 ? 0 : 1;
    }

    if (strcmp(mode, "pchkdsk") == 0) {
        const char *image;
        BOOLEAN fix = 0, verbose = 0, only_dirty = 0, scan = 0;
        HMODULE dll;
        WCHAR *wide_image;
        UNICODE_STRING_HOST us_image;
        provider_chkdsk_fn fn;
        ULONG exit_status = 0xdeadbeef;
        int rc;

        if (argc < 3) {
            fprintf(stderr, "usage: %s pchkdsk <img> [-f] [-v] [-d] [-s]\n", argv[0]);
            return 64;
        }
        image = argv[argi++];
        for (; argi < argc; argi++) {
            if (strcmp(argv[argi], "-f") == 0) {
                fix = 1;
            } else if (strcmp(argv[argi], "-v") == 0) {
                verbose = 1;
            } else if (strcmp(argv[argi], "-d") == 0) {
                only_dirty = 1;
            } else if (strcmp(argv[argi], "-s") == 0) {
                scan = 1;
            }
        }
        dll = load();
        wide_image = to_wide(image);
        fill_unicode_string(&us_image, wide_image);
        printf("calling provider Chkdsk(PUNICODE_STRING \"%s\", cb, fix=%d, verbose=%d, "
               "only_if_dirty=%d, scan=%d, ExitStatus=&0x%lx)\n",
               image, fix, verbose, only_dirty, scan, (unsigned long)exit_status);
        fn = (provider_chkdsk_fn)resolve(dll, "Chkdsk");
        if (fn == NULL) {
            return 71;
        }
        rc = (int)fn(&us_image, trace_callback, fix, verbose, only_dirty, scan, NULL, NULL, NULL,
                     NULL, &exit_status);
        printf("provider Chkdsk returned %d (%s) and wrote ExitStatus=%lu\n", rc,
               rc != 0 ? "success" : "failure", (unsigned long)exit_status);
        report_summary("pchkdsk");
        FreeLibrary(dll);
        free(wide_image);
        return rc != 0 ? 0 : 1;
    }

    fprintf(stderr, "unknown mode %s\n", mode);
    return 64;
}
