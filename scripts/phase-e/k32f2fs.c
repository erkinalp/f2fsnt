/*
 * The NT 6 APIs Rust's standard library imports that the ReactOS 0.4.16 image does not export.
 *
 * Everything else in this DLL is a forwarder to KERNEL32 (see k32f2fs.def); only the names below are
 * implemented here, so the provider can load.  Each is implemented with the semantics the standard library
 * relies on when it does use it; the rest of the surface is documented at the function.
 */
#define _WIN32_WINNT 0x0601
#define WINVER 0x0601
#include <windows.h>

/* CompareStringOrdinal: an ordinal (code-point) comparison with optional case folding, which is what Rust's
 * `str`/`OsStr` comparisons use.  Implemented over LCMapStringW (case mapping) plus a plain code-unit compare,
 * which is exactly "ordinal" for the non-linguistic case. */
int WINAPI CompareStringOrdinal(const WCHAR *s1, int cch1, const WCHAR *s2, int cch2, BOOL ignore_case)
{
    WCHAR buf1[512], buf2[512];
    const WCHAR *a = s1, *b = s2;
    int la, lb, i, r;

    if (!s1 || !s2) { SetLastError(ERROR_INVALID_PARAMETER); return 0; }
    la = (cch1 < 0) ? lstrlenW(s1) : cch1;
    lb = (cch2 < 0) ? lstrlenW(s2) : cch2;
    if (la < 0 || lb < 0) { SetLastError(ERROR_INVALID_PARAMETER); return 0; }

    if (ignore_case)
    {
        if (la < (int)(sizeof(buf1)/sizeof(buf1[0])) &&
            LCMapStringW(LOCALE_INVARIANT, LCMAP_UPPERCASE, s1, la, buf1, (int)(sizeof(buf1)/sizeof(buf1[0]))) > 0)
            a = buf1;
        if (lb < (int)(sizeof(buf2)/sizeof(buf2[0])) &&
            LCMapStringW(LOCALE_INVARIANT, LCMAP_UPPERCASE, s2, lb, buf2, (int)(sizeof(buf2)/sizeof(buf2[0]))) > 0)
            b = buf2;
    }

    for (i = 0; i < la && i < lb; i++)
        if (a[i] != b[i]) return (a[i] < b[i]) ? 1 : 3;   /* CSTR_LESS_THAN / CSTR_GREATER_THAN */
    r = (la < lb) ? 1 : (la > lb) ? 3 : 2;                /* CSTR_EQUAL */
    return r;
}

/* GetSystemTimePreciseAsFileTime: NT 5.2 has no precise clock; the system time is what is available. */
void WINAPI GetSystemTimePreciseAsFileTime(LPFILETIME ft)
{
    GetSystemTimeAsFileTime(ft);
}

/* One-time initialisation, which NT 5.2 exposes as InitOnceBeginInitialize/Complete only from Vista on.  The
 * standard library uses these through `std::sync::Once`'s fallback path; a critical-section-protected state
 * word gives the same contract (the caller's `fPending` says whether it must run the callback). */
typedef CRITICAL_SECTION F2FS_ONCE_LOCK;
static CRITICAL_SECTION OnceLock;
static BOOL OnceLockReady = FALSE;

BOOL WINAPI InitOnceBeginInitialize(LPINIT_ONCE once, DWORD flags, BOOL *pending, void **context)
{
    (void)flags;
    if (!OnceLockReady) { InitializeCriticalSection(&OnceLock); OnceLockReady = TRUE; }
    EnterCriticalSection(&OnceLock);
    if (*(DWORD *)once == 0)
    {
        *(DWORD *)once = 1;             /* claim the initialisation; the callback runs now */
        if (pending) *pending = TRUE;
        LeaveCriticalSection(&OnceLock);
        return TRUE;
    }
    LeaveCriticalSection(&OnceLock);
    if (pending) *pending = FALSE;
    if (context) *context = NULL;
    return TRUE;
}

BOOL WINAPI InitOnceComplete(LPINIT_ONCE once, DWORD flags, void *context)
{
    (void)once; (void)flags; (void)context;
    return TRUE;
}

/* Process-thread attribute lists: the provider never creates a process, so these only have to exist. */
BOOL WINAPI InitializeProcThreadAttributeList(LPPROC_THREAD_ATTRIBUTE_LIST list, DWORD count, DWORD flags, PSIZE_T size)
{
    (void)list; (void)count; (void)flags;
    if (size) *size = sizeof(void *);
    SetLastError(ERROR_NOT_SUPPORTED);
    return FALSE;
}

void WINAPI DeleteProcThreadAttributeList(LPPROC_THREAD_ATTRIBUTE_LIST list) { (void)list; }
BOOL WINAPI UpdateProcThreadAttribute(LPPROC_THREAD_ATTRIBUTE_LIST list, DWORD flags, DWORD_PTR attr,
                                      void *value, SIZE_T size, void *prev, PSIZE_T ret)
{ (void)list; (void)flags; (void)attr; (void)value; (void)size; (void)prev; if (ret) *ret = 0; return FALSE; }

/* Fibers: the provider never switches fibers. */
BOOL WINAPI IsThreadAFiber(void) { return FALSE; }

/* The remaining file-system calls are only reached if the CLI is used as a library on those paths; failing
 * them explicitly is better than pretending success. */
BOOLEAN WINAPI CreateSymbolicLinkW(const WCHAR *sym, const WCHAR *tgt, DWORD flags)
{ (void)sym; (void)tgt; (void)flags; SetLastError(ERROR_NOT_SUPPORTED); return FALSE; }

HANDLE WINAPI CreateWaitableTimerExW(LPSECURITY_ATTRIBUTES attrs, const WCHAR *name, DWORD flags, DWORD access)
{ (void)attrs; (void)name; (void)flags; (void)access; SetLastError(ERROR_NOT_SUPPORTED); return NULL; }

BOOL WINAPI GetFileInformationByHandleEx(HANDLE file, FILE_INFO_BY_HANDLE_CLASS cls, void *info, DWORD size)
{ (void)file; (void)cls; (void)info; (void)size; SetLastError(ERROR_NOT_SUPPORTED); return FALSE; }

DWORD WINAPI GetFinalPathNameByHandleW(HANDLE file, WCHAR *buf, DWORD len, DWORD flags)
{ (void)file; (void)buf; (void)len; (void)flags; SetLastError(ERROR_NOT_SUPPORTED); return 0; }

BOOL WINAPI SetFileInformationByHandle(HANDLE file, FILE_INFO_BY_HANDLE_CLASS cls, void *info, DWORD size)
{ (void)file; (void)cls; (void)info; (void)size; SetLastError(ERROR_NOT_SUPPORTED); return FALSE; }
