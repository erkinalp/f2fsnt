// Minimal reproduction, kept as evidence: does an i386 build reference `IoCompleteRequest`?
//
// Build it so that nothing links, and read the undefined symbols:
//
//   rustc --crate-name repro --edition 2024 --target i686-pc-windows-gnu \
//         --crate-type lib --emit=obj -O -o repro.o codegen-repro.rs
//   i686-w64-mingw32-nm -u repro.o | grep Io
//
// It prints both `_IoCompleteRequest@8` and `_IoCreateDevice@28` at `-O0` and at `-O`, which is what
// shows that the declaration, the stdcall decoration and the target are all correct -- and that the
// release i386 build of the real crate dropping the reference is a codegen difference in that crate.

#![no_std]
#![crate_type = "lib"]
use core::ffi::c_void;

unsafe extern "system" {
    fn IoCompleteRequest(Irp: *mut c_void, PriorityBoost: i8);
    fn IoCreateDevice(Driver: *mut c_void, Size: u32, Name: *mut c_void, Type: u32,
                      Characteristics: u32, Exclusive: bool, Device: *mut *mut c_void) -> i32;
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DriverEntry(driver: *mut c_void, _path: *mut c_void) -> i32 {
    let mut device: *mut c_void = core::ptr::null_mut();
    // SAFETY: a call into the kernel's own export, with nulls as placeholders.
    unsafe { IoCreateDevice(driver, 0, core::ptr::null_mut(), 8, 0, false, &raw mut device) };
    // SAFETY: as above; these are placeholder arguments for a codegen experiment.
    unsafe { IoCompleteRequest(core::ptr::null_mut(), 0) };
    0
}
