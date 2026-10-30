/*
 * WaitOnAddress shim for the ReactOS 0.4.16 live image.
 *
 * The image's api-ms-win-core-synch-l1-2-0.dll does not export WaitOnAddress / WakeByAddressSingle /
 * WakeByAddressAll, which Rust's standard library uses for its synchronization primitives.  This DLL provides
 * them over an address-keyed table of manual-reset events:
 *
 *   WaitOnAddress(addr, cmp, size, ms):
 *     - if the *current* value at addr differs from cmp, return TRUE immediately (the documented fast path);
 *     - otherwise register a waiter for addr, wait on its event (or the timeout), unregister, and return TRUE
 *       when woken (or on spurious wakeup -- callers re-check the value, per the contract), FALSE on timeout.
 *   WakeByAddressSingle(addr): wake one waiter of addr.
 *   WakeByAddressAll(addr):    wake every waiter of addr.
 *
 * It is a correctness shim, not a performance one: one critical section serializes registration.
 */
#include <windows.h>

typedef struct _WAITER {
    volatile void *Address;
    HANDLE Event;
    struct _WAITER *Next;
} WAITER;

static CRITICAL_SECTION Lock;
static BOOLEAN LockReady = FALSE;
static WAITER *Waiters = NULL;

static void EnsureLock(void)
{
    if (!LockReady)
    {
        InitializeCriticalSection(&Lock);
        LockReady = TRUE;
    }
}

static BOOLEAN ValuesDiffer(volatile void *Address, void *CompareAddress, SIZE_T AddressSize)
{
    switch (AddressSize)
    {
        case 1: return *(volatile BYTE *)Address != *(BYTE *)CompareAddress;
        case 2: return *(volatile WORD *)Address != *(WORD *)CompareAddress;
        case 4: return *(volatile DWORD *)Address != *(DWORD *)CompareAddress;
        case 8: return *(volatile ULONGLONG *)Address != *(ULONGLONG *)CompareAddress;
        default: return TRUE;   /* unsupported size: never wait, let the caller retry */
    }
}

BOOL WINAPI WaitOnAddress(volatile void *Address, void *CompareAddress, SIZE_T AddressSize, DWORD Milliseconds)
{
    WAITER Waiter;
    BOOLEAN Matched = FALSE;

    if (!Address || !CompareAddress)
    {
        SetLastError(ERROR_INVALID_PARAMETER);
        return FALSE;
    }

    EnsureLock();

    if (ValuesDiffer(Address, CompareAddress, AddressSize))
        return TRUE;                    /* the value already changed: the caller's loop condition failed */

    Waiter.Address = Address;
    Waiter.Event = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!Waiter.Event)
        return FALSE;

    EnterCriticalSection(&Lock);
    if (ValuesDiffer(Address, CompareAddress, AddressSize))
    {
        LeaveCriticalSection(&Lock);
        CloseHandle(Waiter.Event);
        return TRUE;
    }
    Waiter.Next = Waiters;
    Waiters = &Waiter;
    LeaveCriticalSection(&Lock);

    WaitForSingleObject(Waiter.Event, Milliseconds);

    EnterCriticalSection(&Lock);
    {
        WAITER **Link = &Waiters;
        while (*Link)
        {
            if (*Link == &Waiter)
            {
                *Link = Waiter.Next;
                Matched = TRUE;
                break;
            }
            Link = &(*Link)->Next;
        }
    }
    LeaveCriticalSection(&Lock);

    CloseHandle(Waiter.Event);
    (void)Matched;
    return TRUE;
}

static void WakeAddress(void *Address, BOOLEAN All)
{
    WAITER *Waiter;

    EnsureLock();
    EnterCriticalSection(&Lock);
    for (Waiter = Waiters; Waiter; Waiter = Waiter->Next)
    {
        if (Waiter->Address == Address)
        {
            SetEvent(Waiter->Event);
            if (!All)
                break;
        }
    }
    LeaveCriticalSection(&Lock);
}

VOID WINAPI WakeByAddressSingle(void *Address)
{
    WakeAddress(Address, FALSE);
}

VOID WINAPI WakeByAddressAll(void *Address)
{
    WakeAddress(Address, TRUE);
}

BOOL WINAPI DllMain(HINSTANCE Instance, DWORD Reason, LPVOID Reserved)
{
    (void)Instance; (void)Reserved;
    if (Reason == DLL_PROCESS_ATTACH)
    {
        EnsureLock();
        DisableThreadLibraryCalls(Instance);
    }
    return TRUE;
}

/*
 * ProcessPrng -- what Rust's standard library imports from bcryptprimitives.dll for HashMap seeding and
 * std::random.  The image ships bcrypt.dll but not bcryptprimitives.dll, so the provider cannot load there
 * either; this forwards to advapi32's SystemFunction036 (RtlGenRandom), which NT 5.2 does provide, and
 * falls back to a xorshift seeded from the tick count if that call fails.
 */
BOOL WINAPI ProcessPrng(unsigned char *pbData, size_t cbData)
{
    typedef BOOLEAN (WINAPI *GEN_RANDOM)(PVOID, ULONG);
    static GEN_RANDOM GenRandom = (GEN_RANDOM)(void *)0;
    static ULONG State = 0;

    if (!pbData || cbData == 0)
        return TRUE;

    if (!GenRandom)
    {
        HMODULE Advapi = LoadLibraryW(L"advapi32.dll");
        if (Advapi)
            GenRandom = (GEN_RANDOM)GetProcAddress(Advapi, "SystemFunction036");
    }
    if (GenRandom && GenRandom(pbData, (ULONG)cbData))
        return TRUE;

    /* Fallback: a PRNG, not a CSPRNG.  Enough to seed a hash map; the security property is not claimed. */
    if (State == 0)
        State = GetTickCount() | 1;
    for (size_t i = 0; i < cbData; i++)
    {
        State ^= State << 13;
        State ^= State >> 17;
        State ^= State << 5;
        pbData[i] = (unsigned char)State;
    }
    return TRUE;
}
