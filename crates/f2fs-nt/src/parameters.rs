//! The registry parameters a mount reads once.
//!
//! There is exactly one today: **`WriteBack`**, under the service's `Parameters` key, which selects how writes
//! become durable.  It defaults to write-through (0), so a driver that was never configured, or whose key
//! could not be read, behaves exactly as it always has -- a missing parameter must not be a behaviour change,
//! or a typo in the registry would look like one.
//!
//! # What is tested and what is not
//!
//! [`write_mode_from`] is pure and unit-tested: absent or unrecognised means write-through, 1 means write-back,
//! and every other value means write-through rather than "maybe".
//!
//! [`read_dword`] is **not** exercised by any test in this tree: it calls `ZwOpenKey` and `ZwQueryValueKey`,
//! which only exist inside a Windows kernel.  It is written to the documented shapes and compiled for every
//! supported target, and it is on the list to be measured on a guest before anyone claims a volume honours the
//! parameter.  If it is wrong, the mount takes the `Option::None` path and stays write-through, which is the
//! safe direction for a defect to point.

#[cfg(any(windows, test))]
use alloc::vec::Vec;

use crate::context::WriteMode;
#[cfg(windows)]
use crate::ffi::{self, KeyValuePartialInformation, ObjectAttributes, UnicodeString};

/// `KEY_READ`.
#[cfg(windows)]
const KEY_READ: u32 = 0x0002_0019;
/// `OBJ_CASE_INSENSITIVE`: registry names are case-insensitive by contract.
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
/// `KeyValuePartialInformation`.
#[cfg(windows)]
const KEY_VALUE_PARTIAL_INFORMATION: u32 = 2;
/// `REG_DWORD`.
#[cfg(windows)]
const REG_DWORD: u32 = 4;

/// The service key this driver's parameters live under.
///
/// The service name is fixed by `f2fs.inf`, so the path is a constant rather than something read from the
/// `DriverObject`: a driver that found its own parameters by asking the object manager, and looked in the
/// wrong place, would silently take its defaults.
const PARAMETERS_KEY: &[u16] = &[
    b'\\' as u16, b'R' as u16, b'e' as u16, b'g' as u16, b'i' as u16, b's' as u16, b't' as u16, b'r' as u16,
    b'y' as u16, b'\\' as u16, b'M' as u16, b'a' as u16, b'c' as u16, b'h' as u16, b'i' as u16, b'n' as u16,
    b'e' as u16, b'\\' as u16, b'S' as u16, b'y' as u16, b's' as u16, b't' as u16, b'e' as u16, b'm' as u16,
    b'\\' as u16, b'C' as u16, b'u' as u16, b'r' as u16, b'r' as u16, b'e' as u16, b'n' as u16, b't' as u16,
    b'C' as u16, b'o' as u16, b'n' as u16, b't' as u16, b'r' as u16, b'o' as u16, b'l' as u16, b'S' as u16,
    b'e' as u16, b't' as u16, b'\\' as u16, b'S' as u16, b'e' as u16, b'r' as u16, b'v' as u16, b'i' as u16,
    b'c' as u16, b'e' as u16, b's' as u16, b'\\' as u16, b'f' as u16, b'2' as u16, b'f' as u16, b's' as u16,
    b'\\' as u16, b'P' as u16, b'a' as u16, b'r' as u16, b'a' as u16, b'm' as u16, b'e' as u16, b't' as u16,
    b'e' as u16, b'r' as u16, b's' as u16,
];

/// The value's name: `WriteBack`.
const WRITE_BACK_VALUE: &[u16] = &[
    b'W' as u16, b'r' as u16, b'i' as u16, b't' as u16, b'e' as u16, b'B' as u16, b'a' as u16, b'c' as u16,
    b'k' as u16,
];

/// The write mode a parameter value selects.
///
/// **Absent means write-through.**  The alternative -- treating "no value" as write-back because write-back is
/// what a configured driver picks -- would make the absence of configuration a durability change, and the
/// failure would be silent: the volume would look configured and lose data between flush points.
///
/// Unrecognised values also mean write-through, for the same reason: only an explicit 1 selects write-back, so
/// a typo cannot quietly enable the lossy mode.
#[must_use]
pub fn write_mode_from(value: Option<u32>) -> WriteMode {
    match value {
        Some(1) => WriteMode::WriteBack,
        _ => WriteMode::WriteThrough,
    }
}

/// The write mode this mount should use, read from the service's parameters.
///
/// # Errors
/// None: an unreadable key is `None`, which [`write_mode_from`] turns into write-through.
#[cfg(windows)]
#[must_use]
pub fn write_mode() -> WriteMode {
    // SAFETY: `read_dword` builds both names in this function's own `Vec`s, which outlive the call, and
    // `ZwQueryValueKey` is asked for a 16-byte buffer and told its length.
    let value = unsafe { read_dword(PARAMETERS_KEY, WRITE_BACK_VALUE) };
    let mode = write_mode_from(value);
    // **Say which mode this mount took, and why.**  The mode is otherwise invisible: a read that failed and a
    // volume that was never configured produce the same behaviour, and telling them apart from outside needs
    // timing -- while the driver's own log is already captured on the guest's serial line.  A line per mount
    // is cheaper than an experiment per question.
    let line: &[u8] = match value {
        Some(1) => &b"f2fs.sys: write mode=write-back (parameter=1)\0"[..],
        Some(_) => &b"f2fs.sys: write mode=write-through (parameter present, not 1)\0"[..],
        None => &b"f2fs.sys: write mode=write-through (parameter absent or unreadable)\0"[..],
    };
    // SAFETY: a NUL-terminated byte string with no format arguments.
    unsafe { ffi::DbgPrint(line.as_ptr().cast()) };
    mode
}

/// The write mode on a host without a registry: write-through, which is what an unconfigured driver does.
#[cfg(not(windows))]
#[must_use]
pub fn write_mode() -> WriteMode {
    WriteMode::WriteThrough
}

/// Reads a `REG_DWORD` from a key, or `None` if anything about it is not exactly that.
///
/// Windows-only, because the registry is: on the host there is no `ZwOpenKey` to call, and `write_mode`
/// answers write-through there.
///
/// # Safety
/// Calls kernel registry routines; must be at `PASSIVE_LEVEL` (a mount is).
#[cfg(windows)]
unsafe fn read_dword(key: &[u16], name: &[u16]) -> Option<u32> {
    let key = key.to_vec();
    let name = name.to_vec();
    let mut key_name = UnicodeString {
        Length: u16::try_from(key.len() * 2).ok()?,
        MaximumLength: u16::try_from(key.len() * 2).ok()?,
        Buffer: key.as_ptr().cast_mut(),
    };
    let mut attributes = ObjectAttributes {
        Length: u32::try_from(core::mem::size_of::<ObjectAttributes>()).ok()?,
        RootDirectory: core::ptr::null_mut(),
        ObjectName: &mut key_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: core::ptr::null_mut(),
        SecurityQualityOfService: core::ptr::null_mut(),
    };
    let mut handle: ffi::PVOID = core::ptr::null_mut();
    // SAFETY: every pointer above outlives the call.
    if unsafe { ffi::ZwOpenKey(&mut handle, KEY_READ, &mut attributes) } != 0 {
        return None;
    }
    let mut value_name = UnicodeString {
        Length: u16::try_from(name.len() * 2).ok()?,
        MaximumLength: u16::try_from(name.len() * 2).ok()?,
        Buffer: name.as_ptr().cast_mut(),
    };
    // The header plus one `REG_DWORD`; asking for more than is needed would make the call depend on the
    // value's size rather than on it being the size this driver understands.
    let mut buffer = [0u8; core::mem::size_of::<KeyValuePartialInformation>()];
    let mut returned: u32 = 0;
    // SAFETY: the buffer is exactly the size passed, and `returned` is a live `u32`.
    let status = unsafe {
        ffi::ZwQueryValueKey(
            handle,
            &mut value_name,
            KEY_VALUE_PARTIAL_INFORMATION,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).ok()?,
            &mut returned,
        )
    };
    // SAFETY: the handle came from `ZwOpenKey` and is closed exactly once.
    unsafe { ffi::ZwClose(handle) };
    if status != 0 {
        return None;
    }
    // The buffer is `[u8; N]`, so its alignment is 1 and the header must be read unaligned.
    // SAFETY: `buffer` is at least `size_of::<KeyValuePartialInformation>()` bytes, which is what is read.
    let info = unsafe { core::ptr::read_unaligned(buffer.as_ptr().cast::<KeyValuePartialInformation>()) };
    if info.Type != REG_DWORD || info.DataLength != 4 {
        return None;
    }
    Some(u32::from_le_bytes(info.Data))
}

/// One `Vec` of UTF-16 units per name, so the caller's slices stay alive for the call.
#[cfg(test)]
fn utf16(name: &str) -> Vec<u16> {
    name.encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Absent, zero and every unrecognised value mean write-through; only an explicit 1 opts in.
    #[test]
    fn only_an_explicit_one_selects_write_back() {
        assert_eq!(write_mode_from(None), WriteMode::WriteThrough);
        assert_eq!(write_mode_from(Some(0)), WriteMode::WriteThrough);
        assert_eq!(write_mode_from(Some(1)), WriteMode::WriteBack);
        for other in [2, 7, 0xFFFF_FFFF] {
            assert_eq!(
                write_mode_from(Some(other)),
                WriteMode::WriteThrough,
                "only 1 opts in, and {other} must not"
            );
        }
    }

    /// The two names are the strings the driver documents, not something that merely compiles.
    #[test]
    fn the_names_are_the_documented_ones() {
        assert_eq!(alloc::string::String::from_utf16(PARAMETERS_KEY).unwrap(), "\\Registry\\Machine\\System\\CurrentControlSet\\Services\\f2fs\\Parameters");
        assert_eq!(alloc::string::String::from_utf16(WRITE_BACK_VALUE).unwrap(), "WriteBack");
        assert_eq!(utf16("WriteBack"), WRITE_BACK_VALUE.to_vec());
    }
}
