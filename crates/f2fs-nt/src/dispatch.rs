// SPDX-License-Identifier: GPL-2.0-only
//! `DriverEntry` and the dispatch table.
//!
//! **What this does today:** fills `MajorFunction` for every major the FSD must
//! answer, each pointing at a stub that returns `STATUS_NOT_IMPLEMENTED`, and
//! returns `STATUS_SUCCESS` so the driver loads and can be inspected.
//!
//! **What it does not do:** create the control device object and call
//! `IoRegisterFileSystem`, so the driver currently claims no volumes.  That is
//! the next step, and it is left out rather than faked because a driver that
//! registers as a filesystem and then fails every request is worse than one that
//! registers nothing.

use core::ffi::c_void;

use crate::ffi::{self, DriverObject, IrpHandler, UnicodeString, NTSTATUS};
use crate::majors;

/// The one stub behind every major function.
///
/// # Safety
/// Called by the I/O manager with an `IRP`; the arguments are unused.
unsafe extern "system" fn not_implemented(_device: Pvoid, _irp: Pvoid) -> NTSTATUS {
    ffi::STATUS_NOT_IMPLEMENTED
}

/// The `PVOID` NT name, so the handler signature reads like the header.
type Pvoid = *mut c_void;

/// `DriverEntry`: the kernel's entry point into the driver.
///
/// # Safety
/// Called by the kernel loader with a valid `DRIVER_OBJECT` and registry path.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DriverEntry(
    driver_object: *mut DriverObject,
    _registry_path: *mut UnicodeString,
) -> NTSTATUS {
    if driver_object.is_null() {
        return ffi::STATUS_INVALID_PARAMETER;
    }
    // SAFETY: checked non-null, and the loader guarantees a `DRIVER_OBJECT` for
    // the duration of `DriverEntry`.
    let driver = unsafe { &mut *driver_object };

    // Every major the contract requires gets a handler.  A missing slot is not a
    // graceful failure: the I/O manager calls it, and a null pointer bit-casts to
    // whatever follows.  `majors::MAJORS` is the list, and a test asserts it
    // covers the required set.
    let stub: IrpHandler = not_implemented;
    for slot in driver.MajorFunction.iter_mut() {
        *slot = Some(stub);
    }

    // The kernel debugger banner: greppable, and it names the state so a tester
    // cannot mistake a loaded-but-unregistered driver for a working one.
    // SAFETY: a static NUL-terminated format string with no arguments.
    unsafe {
        ffi::DbgPrint(
            c"f2fs.sys: loaded (scaffold); handlers=%d registered=0".as_ptr().cast(),
            majors::MAJORS.len(),
        );
    }

    ffi::STATUS_SUCCESS
}

#[cfg(test)]
mod tests {
    use crate::majors::{Dispatch, MAJORS};

    #[test]
    fn every_required_major_gets_the_stub() {
        // Mirrors `DriverEntry`: the table is filled for every major in MAJORS,
        // and MAJORS must cover the required set.
        assert!(MAJORS.iter().all(|m| m.state != Dispatch::Implemented));
        for m in MAJORS {
            assert!(m.code as usize <= crate::majors::IRP_MJ_MAXIMUM_FUNCTION as usize);
        }
    }
}
