// SPDX-License-Identifier: GPL-2.0-only
//! `WaitOnAddress` for images whose apiset DLL does not provide it.
//!
//! Rust's standard library implements its synchronisation primitives (`Once`, `Condvar`, the
//! `std::sync` machinery) on Windows with `WaitOnAddress`/`WakeByAddressSingle`, imported from
//! `api-ms-win-core-synch-l1-2-0.dll`.  The ReactOS 0.4.16 image this project targets resolves
//! `api-ms-win-core-*` names through its apiset schema and does **not** provide those entry points, so a
//! Rust DLL that imports them cannot load there at all -- measured: `reactos.exe - Entry Point Not Found:
//! The procedure entry point WaitOnAddress could not be located in api-ms-win-core-synch-l1-2-0.dll`
//! (docs/vm-evidence.md, "the Rust provider cannot load").  A shim DLL with that apiset name cannot help
//! either: ReactOS resolves the name before any file lookup (measured -- same error with the DLL present).
//!
//! This module removes the import by defining the symbols inside the image: the import pointers the linker
//! would take from the apiset import library (`__imp__WaitOnAddress@16`, `__imp__WakeByAddressSingle@4`,
//! `__imp__WakeByAddressAll@4`), and -- because some references use the plain names -- the undecorated entry
//! points themselves, emitted in assembly as jumps to the implementations below.
//!
//! The semantics are the documented ones: compare 1/2/4/8 bytes at the address with the comparand, return
//! immediately when they already differ, otherwise block on an event keyed by the address until a wake call
//! or the timeout, and let the caller re-check (spurious wakes are allowed).  No heap and no `std::sync`
//! here -- using the latter would call the very functions this module replaces.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// `WaitForSingleObject`'s "signalled" result.
const WAIT_OBJECT_0: u32 = 0;
/// `WaitForSingleObject`'s "not signalled in time" result.
const WAIT_TIMEOUT: u32 = 258;
/// `INFINITE`.
const INFINITE: u32 = 0xFFFF_FFFF;
/// How many waiters can be parked at once.  A provider formats one volume with one thread; the slots are
/// shared by every `WaitOnAddress` caller in the process, so this is generous.
const SLOTS: usize = 64;

extern "system" {
    fn CreateEventW(
        attributes: *mut c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *mut u16,
    ) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn WaitForSingleObject(event: *mut c_void, milliseconds: u32) -> u32;
    fn CloseHandle(object: *mut c_void) -> i32;
}

/// One parked waiter: the address it waits on (0 = free) and the event it sleeps on.
struct Slot {
    address: AtomicUsize,
    event: AtomicUsize,
}

impl Slot {
    const fn new() -> Self {
        Self {
            address: AtomicUsize::new(0),
            event: AtomicUsize::new(0),
        }
    }
}

/// The waiter table and the spin lock that serializes registration.  The table is initialized by the
/// compiler into `.bss` (the atomic zeros `Slot::new` produces), so no `Copy` is needed.
static SLOTS_TABLE: [Slot; SLOTS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const EMPTY: Slot = Slot::new();
    [EMPTY; SLOTS]
};
static LOCK: AtomicBool = AtomicBool::new(false);

fn lock() {
    while LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

fn unlock() {
    LOCK.store(false, Ordering::Release);
}

/// Compare the value at `address` with the comparand, for the sizes the contract defines.
///
/// # Safety
/// `address` and `compare` must be readable for `size` bytes.
unsafe fn differs(address: *const c_void, compare: *const c_void, size: usize) -> bool {
    match size {
        1 => {
            let a = unsafe { core::ptr::read_volatile(address.cast::<u8>()) };
            let b = unsafe { core::ptr::read_volatile(compare.cast::<u8>()) };
            a != b
        }
        2 => {
            let a = unsafe { core::ptr::read_volatile(address.cast::<u16>()) };
            let b = unsafe { core::ptr::read_volatile(compare.cast::<u16>()) };
            a != b
        }
        4 => {
            let a = unsafe { core::ptr::read_volatile(address.cast::<u32>()) };
            let b = unsafe { core::ptr::read_volatile(compare.cast::<u32>()) };
            a != b
        }
        8 => {
            let a = unsafe { core::ptr::read_volatile(address.cast::<u64>()) };
            let b = unsafe { core::ptr::read_volatile(compare.cast::<u64>()) };
            a != b
        }
        // An unsupported size is never "equal": the caller retries instead of blocking forever.
        _ => true,
    }
}

/// `BOOL WaitOnAddress(volatile VOID *Address, PVOID CompareAddress, SIZE_T AddressSize, DWORD ms)`.
///
/// # Safety
/// `address` must point at a value of `size` bytes that other threads also access atomically, as the
/// documented contract requires; `compare` at `size` readable bytes.
unsafe extern "system" fn wait_on_address(
    address: *mut c_void,
    compare: *mut c_void,
    size: usize,
    milliseconds: u32,
) -> i32 {
    if address.is_null() || compare.is_null() {
        return 0;
    }
    if unsafe { differs(address.cast_const(), compare.cast_const(), size) } {
        return 1;
    }

    let event = unsafe { CreateEventW(core::ptr::null_mut(), 1, 0, core::ptr::null_mut()) };
    if event.is_null() {
        return 0;
    }
    let event_key = event as usize;

    lock();
    if unsafe { differs(address.cast_const(), compare.cast_const(), size) } {
        unlock();
        unsafe { CloseHandle(event) };
        return 1;
    }
    let mut registered = false;
    for slot in SLOTS_TABLE.iter() {
        if slot
            .address
            .compare_exchange(0, address as usize, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            slot.event.store(event_key, Ordering::Release);
            registered = true;
            break;
        }
    }
    unlock();

    if !registered {
        unsafe { CloseHandle(event) };
        return 1;
    }

    let result = unsafe { WaitForSingleObject(event, milliseconds) };
    let signalled = result == WAIT_OBJECT_0;

    lock();
    for slot in SLOTS_TABLE.iter() {
        if slot.address.load(Ordering::Acquire) == address as usize
            && slot.event.load(Ordering::Acquire) == event_key
        {
            slot.address.store(0, Ordering::Release);
            slot.event.store(0, Ordering::Release);
            break;
        }
    }
    unlock();

    unsafe { CloseHandle(event) };
    if signalled || milliseconds == INFINITE || result != WAIT_TIMEOUT {
        1
    } else {
        0
    }
}

fn wake(address: *mut c_void, all: bool) {
    if address.is_null() {
        return;
    }
    lock();
    for slot in SLOTS_TABLE.iter() {
        if slot.address.load(Ordering::Acquire) == address as usize {
            let event = slot.event.load(Ordering::Acquire) as *mut c_void;
            if !event.is_null() {
                unsafe { SetEvent(event) };
            }
            if !all {
                break;
            }
        }
    }
    unlock();
}

unsafe extern "system" fn wake_by_address_single(address: *mut c_void) {
    wake(address, false);
}

unsafe extern "system" fn wake_by_address_all(address: *mut c_void) {
    wake(address, true);
}

type WaitOnAddressFn = unsafe extern "system" fn(*mut c_void, *mut c_void, usize, u32) -> i32;
type WakeFn = unsafe extern "system" fn(*mut c_void);

/// The import pointers Rust's standard library would otherwise take from the apiset import library.
///
/// The i686 ABI prepends an underscore to `#[export_name]`, so the attribute carries `_imp__X@N` and the
/// final symbol is the `__imp__X@N` the linker looks for.
#[used]
#[export_name = "_imp__WaitOnAddress@16"]
static IMP_WAIT_ON_ADDRESS: WaitOnAddressFn = wait_on_address;

#[used]
#[export_name = "_imp__WakeByAddressSingle@4"]
static IMP_WAKE_BY_ADDRESS_SINGLE: WakeFn = wake_by_address_single;

#[used]
#[export_name = "_imp__WakeByAddressAll@4"]
static IMP_WAKE_BY_ADDRESS_ALL: WakeFn = wake_by_address_all;

// The apiset import library names its pointers WITHOUT the stdcall decoration (`__imp_WaitOnAddress`, not
// `__imp__WaitOnAddress@16`), and std's import thunks use those names; measured with `nm`, both spellings are
// referenced.  Define the undecorated pair as well (`_imp_X` + the ABI's leading underscore).
#[used]
#[export_name = "_imp_WaitOnAddress"]
static IMP_WAIT_ON_ADDRESS_PLAIN: WaitOnAddressFn = wait_on_address;

#[used]
#[export_name = "_imp__WakeByAddressSingle"]
static IMP_WAKE_BY_ADDRESS_SINGLE_PLAIN: WakeFn = wake_by_address_single;

#[used]
#[export_name = "_imp__WakeByAddressAll"]
static IMP_WAKE_BY_ADDRESS_ALL_PLAIN: WakeFn = wake_by_address_all;

// Some references use the plain, undecorated names, which `#[export_name]` cannot express on this ABI (it
// always gains the i686 leading underscore).  Emit those three entry points in assembly as jumps to the
// implementations above; Rust's prebuilt std carries import thunks for the same symbols, so
// `link-user-mode.sh` passes -Wl,--allow-multiple-definition and the definitions here (first on the link
// line) win, which is what removes the apiset from the import table.
// **i686 only.**  The reason for this block is the leading underscore the i686 ABI puts on every symbol,
// which `#[export_name]` cannot avoid; on x86-64 and ARM64 symbols are undecorated, so the `#[used]`
// statics above already define exactly the names std imports, and this asm would not even assemble there.
#[cfg(target_arch = "x86")]
core::arch::global_asm!(
    r#"
    .globl WaitOnAddress
    WaitOnAddress:
        jmp {wait}
    .globl WakeByAddressSingle
    WakeByAddressSingle:
        jmp {single}
    .globl WakeByAddressAll
    WakeByAddressAll:
        jmp {all}
    "#,
    wait = sym wait_on_address,
    single = sym wake_by_address_single,
    all = sym wake_by_address_all,
);
