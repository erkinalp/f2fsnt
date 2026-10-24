//! Loads a kernel driver by its service registry key, without going through the service manager.
//!
//! `sc start` consults the SCM's own database, and on ReactOS's live environment that database is
//! populated at boot -- a service key added afterwards is invisible to it, and `sc start` answers
//! ERROR 1060 "the specified service does not exist" while `reg query` shows the key present and
//! correct.  `NtLoadDriver` reads the key it is handed directly, so it works where `sc` cannot.
//!
//! It needs `SeLoadDriverPrivilege`, which the live environment's account has but which must be
//! enabled in the token explicitly.

#![windows_subsystem = "console"]

use std::ffi::c_void;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct Luid {
    low: u32,
    high: i32,
}

#[repr(C)]
struct LuidAndAttributes {
    luid: Luid,
    attributes: u32,
}

#[repr(C)]
struct TokenPrivileges {
    count: u32,
    privileges: [LuidAndAttributes; 1],
}

const SE_PRIVILEGE_ENABLED: u32 = 2;
const TOKEN_ADJUST_PRIVILEGES: u32 = 0x20;
const TOKEN_QUERY: u32 = 0x8;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlInitUnicodeString(dest: *mut UnicodeString, src: *const u16);
    fn NtLoadDriver(image: *const UnicodeString) -> i32;
    fn NtUnloadDriver(image: *const UnicodeString) -> i32;
}

// `OpenProcessToken`, `LookupPrivilegeValueW` and `AdjustTokenPrivileges` live in advapi32, not
// kernel32 -- the link said so, which is cheaper than remembering.
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn LookupPrivilegeValueW(system: *const u16, name: *const u16, luid: *mut Luid) -> i32;
    fn AdjustTokenPrivileges(
        token: *mut c_void,
        disable_all: i32,
        new_state: *const TokenPrivileges,
        len: u32,
        previous: *mut c_void,
        ret_len: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Enables `SeLoadDriverPrivilege` in this process's token.
fn enable_load_driver() -> Result<(), u32> {
    let name = wide("SeLoadDriverPrivilege");
    let mut luid = Luid { low: 0, high: 0 };
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) } == 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
    }
    let mut token: *mut c_void = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
    }
    let state = TokenPrivileges {
        count: 1,
        privileges: [LuidAndAttributes { luid, attributes: SE_PRIVILEGE_ENABLED }],
    };
    if unsafe {
        AdjustTokenPrivileges(token, 0, &state, 0, std::ptr::null_mut(), std::ptr::null_mut())
    } == 0
    {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32);
    }
    Ok(())
}

fn main() {
    let key = r"\Registry\Machine\SYSTEM\CurrentControlSet\Services\f2fs";
    println!("=== NtLoadDriver probe ===");
    match enable_load_driver() {
        Ok(()) => println!("SeLoadDriverPrivilege: enabled"),
        Err(e) => println!("SeLoadDriverPrivilege: FAILED (win32 error {e})"),
    }
    let wkey = wide(key);
    let mut us = UnicodeString { length: 0, maximum_length: 0, buffer: std::ptr::null_mut() };
    unsafe { RtlInitUnicodeString(&mut us, wkey.as_ptr()) };
    let status = unsafe { NtLoadDriver(&us) };
    println!("NtLoadDriver({key}) -> {status:#010x}");

    if std::env::args().any(|a| a == "/unload") {
        let s = unsafe { NtUnloadDriver(&us) };
        println!("NtUnloadDriver -> {s:#010x}");
    }
    println!("=== done ===");
}
