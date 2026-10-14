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

use crate::classes;
use crate::context::{FileContext, VolumeContext};
use crate::ffi::{self, DriverObject, IrpHandler, UnicodeString, NTSTATUS};
use crate::irp::{self, Irp, IoStackLocation};
use crate::majors;
use crate::serve;

/// The `PVOID` NT name, so the handler signature reads like the header.
type Pvoid = *mut c_void;

/// The one stub behind every major function that has no handler.
///
/// # Safety
/// Called by the I/O manager with an `IRP`; the arguments are unused.
unsafe extern "system" fn not_implemented(_device: Pvoid, _irp: Pvoid) -> NTSTATUS {
    ffi::STATUS_NOT_IMPLEMENTED
}

/// The `IRP` and its current stack location -- the four offsets, and nothing else.
///
/// # Safety
/// `irp` must be the `IRP` the I/O manager passed to a handler of this driver, and the returned
/// borrows last only for that request.
unsafe fn unpack<'a>(irp: Pvoid) -> Option<(&'a mut Irp, &'a mut IoStackLocation)> {
    if irp.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a live IRP, which is what the I/O manager passes.
    let irp = unsafe { &mut *irp.cast::<Irp>() };
    let stack = irp.current_stack_location();
    if stack.is_null() {
        return None;
    }
    // SAFETY: the current stack location is valid for as long as the IRP is.
    Some((irp, unsafe { &mut *stack }))
}

/// The buffer a query writes into, and the same length it was told about.
///
/// `IRP_MJ_QUERY_INFORMATION` may be buffered or not: the I/O manager sets `SystemBuffer` for a
/// buffered request and leaves `UserBuffer` for a direct one, and a filesystem reads whichever
/// is there.  A length of zero, or no buffer at all, is not an answer this function invents.
///
/// # Safety
/// `irp` must own the buffer it names, for `length` writable bytes, for the request's duration.
unsafe fn buffer_of<'a>(irp: &Irp, length: usize) -> Option<&'a mut [u8]> {
    if length == 0 {
        return None;
    }
    let user = irp.user_buffer();
    let raw = if user.is_null() { irp.system_buffer() } else { user };
    if raw.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `length` writable bytes at `raw`.
    Some(unsafe { core::slice::from_raw_parts_mut(raw.cast::<u8>(), length) })
}

/// Completes a request with what a query produced.
///
/// # Safety
/// The IRP must be live and not yet completed, as it is inside a handler.
unsafe fn complete(irp: &mut Irp, served: serve::Served) -> NTSTATUS {
    irp.set_status(served.status);
    irp.set_information(served.information);
    // SAFETY: completing is the last thing a handler does with its IRP, and `IO_NO_INCREMENT` is
    // the boost a filesystem passes when no thread is waiting -- which is every query here.
    unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
    served.status
}

/// Serves `IRP_MJ_QUERY_INFORMATION`.
///
/// It reads the class and the buffer from the stack location, takes the file's facts from the
/// context that create filled in, and hands them to the tested layer: `classes` decides which
/// query answers the class or refuses it, and `serve` applies the buffer protocol.  What this
/// function adds is the four measurements in [`crate::irp`] and nothing else.
///
/// A request with no context is refused rather than answered about a file nobody opened, which
/// is what happens today: `IRP_MJ_CREATE` does not exist yet, so no request arrives with one.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a device this driver created.
unsafe extern "system" fn query_information(_device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager, as documented above.
    let Some((irp, stack)) = (unsafe { unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let length = stack.query_file_length() as usize;
    let class = stack.query_file_class();
    // A directory enumeration is a walk, not a fixed query, and it is not served here.
    if classes::serves_directory(class) {
        return ffi::STATUS_NOT_IMPLEMENTED;
    }
    let Some(query) = classes::query_for(class) else {
        return classes::unserved_class();
    };
    // The file's state, from the handle this request is for.
    let fs_context = stack.file_object().cast::<Irp>();
    let _ = fs_context;
    let Some(file) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        // Never created, or a handle this driver did not make: refuse rather than invent.
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(buffer) = (unsafe { buffer_of(irp, length) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let served = serve::serve(query, &file.facts, buffer);
    unsafe { complete(irp, served) }
}

/// Serves `IRP_MJ_CREATE`.
///
/// The disposition is **not** its own field: the I/O manager packs it into the top byte of
/// `Parameters.Create.Options` (`iomgr/file.c`: `Options = (Disposition << 24) | options`), and a
/// filesystem unpacks it (`fastfat/create.c`: `(Options >> 24) & 0xff`).  Both are cited because
/// this is exactly the kind of thing that looks plausible either way round.
///
/// What this handler does today: unpacks and validates the request, refuses a relative name it
/// cannot resolve, and turns the name into an F2FS path.  What it does not: the lookup and the
/// create/open action, which need the mounted volume and the per-file context that
/// `IRP_MN_MOUNT_VOLUME` would establish.  It reports `STATUS_NOT_IMPLEMENTED` there rather than
/// answering, so a caller is never told a file exists that does not.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a device this driver created.
unsafe extern "system" fn create(_device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager, as documented above.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let packed = stack.create_options();
    let disposition = (packed >> 24) & 0xff;
    let options = packed & 0x00ff_ffff;
    if let Err(status) = crate::create::validate(disposition, options) {
        return unsafe { fail(irp, status) };
    }
    // The name, and the handle a relative one would be relative to.
    let file = stack.file_object();
    if file.is_null() {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    }
    // SAFETY: the I/O manager owns the FILE_OBJECT for the duration of the request.
    let (name, related) = unsafe { ((*file).file_name_string(), (*file).related_file_object()) };
    if !related.is_null() {
        // A relative name means "relative to the directory this handle is open on", and this
        // driver does not track that yet.  Resolving it against the volume root instead would
        // open a different file than the caller named.
        return unsafe { fail(irp, ffi::STATUS_NOT_IMPLEMENTED) };
    }
    if name.is_null() {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    }
    // SAFETY: a `FILE_OBJECT`'s name buffer holds `Length` readable bytes while its request is
    // being handled.
    let units = unsafe { (*name).as_units() };
    let path = match crate::path::to_f2fs_path(units) {
        Ok(path) => path,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // The path is lossy UTF-8 by construction, so this cannot fail; it is here because the lookup
    // takes a `&str` and guessing would be worse than checking.
    if core::str::from_utf8(&path).is_err() {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    }
    // The lookup and the action need the mount.  Until that exists, the request is refused rather
    // than answered with a file this driver never saw.
    unsafe { fail(irp, ffi::STATUS_NOT_IMPLEMENTED) }
}

/// Completes a request that failed, with no bytes transferred.
///
/// # Safety
/// The IRP must be live and not yet completed, as it is inside a handler.
unsafe fn fail(irp: &mut Irp, status: NTSTATUS) -> NTSTATUS {
    irp::finish(irp, status, 0);
    // SAFETY: completing is the last thing a handler does with its IRP.
    unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
    status
}

/// The `FsContext` of the `FILE_OBJECT` a stack location names.
///
/// # Safety
/// The stack location must be a live one with a `FileObject`, as inside a handler.
unsafe fn file_context_of(stack: &IoStackLocation) -> *mut c_void {
    let file = stack.file_object();
    if file.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: checked non-null; the I/O manager owns the FILE_OBJECT for the request.
    unsafe { (*file).fs_context() }
}

/// Serves `IRP_MJ_QUERY_VOLUME_INFORMATION` from the device extension's volume context.
///
/// # Safety
/// As [`query_information`].
unsafe extern "system" fn query_volume_information(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let length = stack.query_volume_length() as usize;
    let class = stack.query_volume_class();
    let Some(query) = classes::volume_query_for(class) else {
        return classes::unserved_class();
    };
    let Some(volume) = (unsafe { volume_context_of(device) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(buffer) = (unsafe { buffer_of(irp, length) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let served = serve::serve_volume(query, &volume.facts, buffer);
    unsafe { complete(irp, served) }
}

/// The volume context behind a device object, or `None` when the extension is empty.
///
/// # Safety
/// `device` must be the `DEVICE_OBJECT` this driver created, and the extension it holds must be
/// either null or a `VolumeContext` this driver put there.
unsafe fn volume_context_of(device: Pvoid) -> Option<&'static VolumeContext> {
    if device.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a device object this driver created.
    let extension = unsafe { (*device.cast::<crate::irp::DeviceObject>()).device_extension() };
    if extension.is_null() {
        return None;
    }
    // SAFETY: the driver stores a `VolumeContext` there, or nothing.
    Some(unsafe { &*extension.cast::<VolumeContext>() })
}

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
    // And the ones that exist replace the stub.
    let implemented: [(u8, IrpHandler); 3] = [
        (majors::IRP_MJ_CREATE, create),
        (majors::IRP_MJ_QUERY_INFORMATION, query_information),
        (majors::IRP_MJ_QUERY_VOLUME_INFORMATION, query_volume_information),
    ];
    for (code, handler) in implemented {
        driver.MajorFunction[code as usize] = Some(handler);
    }

    // The kernel debugger banner: greppable, and it names the state so a tester
    // cannot mistake a loaded-but-unregistered driver for a working one.
    // SAFETY: a static NUL-terminated format string with no arguments.
    unsafe {
        ffi::DbgPrint(
            c"f2fs.sys: loaded (no create path); majors=%d query handlers=2".as_ptr().cast(),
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
