// SPDX-License-Identifier: GPL-2.0-only
//! The NT dispatch surface: which major functions an FSD must handle.
//!
//! This module is deliberately free of FFI so that it compiles and is tested on
//! Linux.  It is also the crate's honesty mechanism: each entry records whether
//! the handler behind it is implemented, and a test asserts that the implemented
//! count matches what the documentation claims, so the table cannot drift ahead
//! of the code.

/// `IRP_MJ_MAXIMUM_FUNCTION`: the highest major function code, so a dispatch
/// table needs `IRP_MJ_MAXIMUM_FUNCTION + 1` slots.
pub const IRP_MJ_MAXIMUM_FUNCTION: u8 = 0x1b;

/// The majors `dispatch.rs` installs handlers for.  This is the code's side of the
/// correspondence that `nothing_claims_to_be_implemented_that_is_not` checks against the table's
/// documented states, so neither can drift ahead of the other.
pub const INSTALLED_MAJORS: [u8; 16] = [
    IRP_MJ_DEVICE_CONTROL,
    IRP_MJ_CREATE,
    IRP_MJ_CLOSE,
    IRP_MJ_READ,
    IRP_MJ_WRITE,
    IRP_MJ_SET_INFORMATION,
    IRP_MJ_CLEANUP,
    IRP_MJ_FLUSH_BUFFERS,
    IRP_MJ_QUERY_INFORMATION,
    IRP_MJ_QUERY_VOLUME_INFORMATION,
    IRP_MJ_DIRECTORY_CONTROL,
    IRP_MJ_FILE_SYSTEM_CONTROL,
    IRP_MJ_QUERY_SECURITY,
    IRP_MJ_SET_SECURITY,
    IRP_MJ_SHUTDOWN,
    IRP_MJ_LOCK_CONTROL,
];

/// `IRP_MJ_LOCK_CONTROL`: NT byte-range locks, through the `FsRtl` lock package.
///
/// Its `Parameters.LockControl` arm is `{ Length: *mut LARGE_INTEGER, Key, ByteOffset }` in the
/// filter-driver header, but only the first three fields exist in this toolchain's DDK view (measured
/// by `tools/nt-offsets`) -- and the handler needs none of them, because the lock package reads the
/// whole arm, including the flags in the stack location's `Flags` word, itself.
pub const IRP_MJ_LOCK_CONTROL: u8 = 0x11;

/// `IRP_MJ_QUERY_SECURITY`: read a handle's security descriptor.
pub const IRP_MJ_QUERY_SECURITY: u8 = 0x14;
/// `IRP_MJ_SET_SECURITY`: apply one.
pub const IRP_MJ_SET_SECURITY: u8 = 0x15;
/// `IRP_MJ_CLEANUP`: the handle is closing.
pub const IRP_MJ_CLEANUP: u8 = 0x12;
/// `IRP_MJ_FLUSH_BUFFERS`: make what has been written durable.
pub const IRP_MJ_FLUSH_BUFFERS: u8 = 0x09;

/// `IRP_MJ_SHUTDOWN`: the system is going down, so state the volume cleanly unmounted.
pub const IRP_MJ_SHUTDOWN: u8 = 0x10;
/// `IRP_MJ_SET_INFORMATION`: truncate and delete, from `Parameters.SetFile`.
pub const IRP_MJ_SET_INFORMATION: u8 = 0x06;
/// `IRP_MJ_WRITE`: a write, at the byte offset in `Parameters.Write.ByteOffset`.
pub const IRP_MJ_WRITE: u8 = 0x04;
/// `IRP_MJ_CLOSE`: the last request for a file object, and where its context is freed.
pub const IRP_MJ_CLOSE: u8 = 0x02;
/// `IRP_MJ_READ`: a read, at the byte offset in `Parameters.Read.ByteOffset`.
pub const IRP_MJ_READ: u8 = 0x03;
/// `IRP_MJ_DIRECTORY_CONTROL`: where a directory is listed.
pub const IRP_MJ_DIRECTORY_CONTROL: u8 = 0x0c;

/// `IRP_MJ_DEVICE_CONTROL`: where `FSCTL_*` requests arrive.  Confusingly adjacent to
/// `IRP_MJ_FILE_SYSTEM_CONTROL`, which carries the volume (`IRP_MN_*`) minor functions instead.
pub const IRP_MJ_DEVICE_CONTROL: u8 = 0x0e;
/// `IRP_MJ_FILE_SYSTEM_CONTROL`: where a volume is claimed and verified.
pub const IRP_MJ_FILE_SYSTEM_CONTROL: u8 = 0x0d;
/// `IRP_MJ_CREATE`: the major `dispatch` installs `create` for.
pub const IRP_MJ_CREATE: u8 = 0x00;
/// `IRP_MJ_QUERY_INFORMATION`: the major `dispatch` installs `query_information` for.
pub const IRP_MJ_QUERY_INFORMATION: u8 = 0x05;
/// `IRP_MJ_QUERY_VOLUME_INFORMATION`: the major `dispatch` installs `query_volume_information`
/// for.
pub const IRP_MJ_QUERY_VOLUME_INFORMATION: u8 = 0x0a;

/// Number of slots a `DRIVER_OBJECT::MajorFunction` array needs.
pub const DISPATCH_TABLE_LEN: usize = IRP_MJ_MAXIMUM_FUNCTION as usize + 1;

/// Whether a handler exists yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Real handler, delegating to `f2fs-core`, and **reachable**: the path that supplies what
    /// it needs exists, so a request can be answered.
    Implemented,
    /// Real handler, delegating to `f2fs-core`, but not yet reachable: something it depends on
    /// -- a create path to set a file context, a mount -- does not exist, so it refuses or fails
    /// every request.  Distinct from [`Self::Scaffold`] because the handler is written and does
    /// delegate; distinct from [`Self::Implemented`] because nothing can yet succeed through it.
    Delegating,
    /// Declared with its NT signature; returns `STATUS_NOT_IMPLEMENTED`.
    Scaffold,
    /// Required by the contract but meaningfully answered by the I/O manager.
    Delegated,
}

/// One entry of the dispatch surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Major {
    /// The `IRP_MJ_*` code.
    pub code: u8,
    /// The `IRP_MJ_*` name, for diagnostics.
    pub name: &'static str,
    /// Implementation state.
    pub state: Dispatch,
    /// Why it is needed, for anyone reading the gap list.
    pub why: &'static str,
}

/// Every major function an F2FS FSD must answer.
///
/// The set is not optional: the I/O manager calls these on any volume the driver
/// claims, and a missing entry is a null-pointer call, not a graceful failure.
pub const MAJORS: &[Major] = &[
    Major { code: 0x00, name: "IRP_MJ_CREATE", state: Dispatch::Implemented,
        why: "unpacks the packed disposition, validates it, resolves the name against the mount, decides with the disposition table, carries the action out, and fills the handle's context" },
    Major { code: 0x02, name: "IRP_MJ_CLOSE", state: Dispatch::Implemented,
        why: "frees the FileContext that IRP_MJ_CREATE allocated and clears the pointer from FsContext.  Without it the driver leaks a context per file opened" },
    Major { code: 0x03, name: "IRP_MJ_READ", state: Dispatch::Implemented,
        why: "reads through the tested read path, with the volume device buffered so a caller's buffer arrives in SystemBuffer; a read at the end of the file completes with STATUS_END_OF_FILE, which is how a caller tells an exhausted file from a failure" },
    Major { code: 0x04, name: "IRP_MJ_WRITE", state: Dispatch::Implemented,
        why: "writes through the tested write path, which commits so the bytes survive to the next mount.  `Parameters.Write` is measured identical to `Parameters.Read`, and a directory is refused the way the read path refuses it" },
    Major { code: 0x05, name: "IRP_MJ_QUERY_INFORMATION", state: Dispatch::Implemented,
        why: "answers from the generated class dispatch and the tested query protocol, using the file context IRP_MJ_CREATE fills in" },
    Major { code: 0x06, name: "IRP_MJ_SET_INFORMATION", state: Dispatch::Implemented,
        why: "serves FileEndOfFileInformation and FileDispositionInformation; a rename is refused because FILE_RENAME_INFORMATION is not declared in the headers this project measures against" },
    Major { code: 0x09, name: "IRP_MJ_FLUSH_BUFFERS", state: Dispatch::Implemented,
        why: "flushes the volume's device, because the filesystem caches nothing but the device may -- a flush that stopped at the filesystem would be a durability claim it cannot make" },
    Major { code: 0x0a, name: "IRP_MJ_QUERY_VOLUME_INFORMATION", state: Dispatch::Implemented,
        why: "answers from the volume-information layer, using the device extension IRP_MN_MOUNT_VOLUME fills" },
    Major { code: 0x0c, name: "IRP_MJ_DIRECTORY_CONTROL", state: Dispatch::Implemented,
        why: "answers from the tested record builder, buffer protocol and wildcard match, with the scan position kept on the handle -- without which a caller's enumeration restarts and never ends.  IRP_MN_NOTIFY_CHANGE_DIRECTORY is refused" },
    Major { code: 0x0d, name: "IRP_MJ_FILE_SYSTEM_CONTROL", state: Dispatch::Delegating,
        why: "IRP_MN_MOUNT_VOLUME creates the volume device, fills its extension and links the VPB; IRP_MN_VERIFY_VOLUME compares the superblock UUID; IRP_MN_USER_FS_REQUEST carries the FSCTLs (DeviceIoControl on a volume handle arrives here, not at IRP_MJ_DEVICE_CONTROL).  Every other minor function is refused" },
    Major { code: 0x0e, name: "IRP_MJ_DEVICE_CONTROL", state: Dispatch::Delegating,
        why: "answers FSCTL_IS_VOLUME_DIRTY from the last checkpoint, accepts FSCTL_MARK_VOLUME_DIRTY, answers FSCTL_FILE_LEVEL_TRIM with a bounded compaction (Retrim), and answers FSCTL_GET_VOLUME_BITMAP with a segment-granular bitmap copied to the caller through MmCopyVirtualMemory (METHOD_NEITHER); refuses a recognised code it does not perform with STATUS_NOT_SUPPORTED (FSCTL_MOVE_FILE is declined because a move on a log-structured volume is a rewrite) and an unknown one with STATUS_INVALID_DEVICE_REQUEST" },
    Major { code: 0x10, name: "IRP_MJ_SHUTDOWN", state: Dispatch::Implemented,
        why: "writes a checkpoint with CP_UMOUNT_FLAG set, so the next boot does not pay for a repair with nothing to repair; the volume device is registered through IoRegisterShutdownNotification, without which the handler would exist and never run" },
    Major { code: 0x11, name: "IRP_MJ_LOCK_CONTROL", state: Dispatch::Implemented,
        why: "hands the request to FsRtlProcessFileLock, which owns the IRP; the inode's FILE_LOCK is allocated on the first lock and freed after its last handle, read and write consult FsRtlFastCheckLockForRead/ForWrite, and cleanup drops the closing file object's ranges" },
    Major { code: 0x12, name: "IRP_MJ_CLEANUP", state: Dispatch::Implemented,
        why: "completes without doing anything, and the why matters: the name is removed at delete time and the inode goes to the checkpoint's orphan list, so nothing is pending on the handle, and share access is not tracked, so nothing is released" },
    Major { code: 0x14, name: "IRP_MJ_QUERY_SECURITY", state: Dispatch::Implemented,
        why: "answers with the descriptor the inode's mode maps to, after the kernel's SeAccessCheck grants READ_CONTROL (or ACCESS_SYSTEM_SECURITY for the SACL and label) for the parts the request names; the volume does not claim FILE_PERSISTENT_ACLS, because no path except these two majors enforces the descriptor" },
    Major { code: 0x15, name: "IRP_MJ_SET_SECURITY", state: Dispatch::Implemented,
        why: "applies only the parts the SECURITY_INFORMATION mask names, after SeAccessCheck grants WRITE_DAC, WRITE_OWNER or ACCESS_SYSTEM_SECURITY for exactly those parts; what it stores is the mode the DACL maps to, which is why the volume does not advertise persistent ACLs" },
    Major { code: 0x1b, name: "IRP_MJ_PNP", state: Dispatch::Scaffold,
        why: "volume arrival and removal" },
];

/// Looks up a major function's entry.
#[must_use]
pub fn lookup(code: u8) -> Option<&'static Major> {
    MAJORS.iter().find(|m| m.code == code)
}

/// How many handlers are implemented.
#[must_use]
pub fn implemented_count() -> usize {
    MAJORS.iter().filter(|m| m.state == Dispatch::Implemented).count()
}

// `IRP_MN_*` minors, which select behaviour inside a major.
/// `IRP_MN_USER_FS_REQUEST`: a file-system control code from `DeviceIoControl`.
pub const IRP_MN_USER_FS_REQUEST: u8 = 0x00;

/// `IRP_MN_NOTIFY_CHANGE_DIRECTORY`: the request behind `ReadDirectoryChangesW`.
pub const IRP_MN_NOTIFY_CHANGE_DIRECTORY: u8 = 0x02;

/// `SL_PENDING_RETURNED`, the `Control` bit `IoMarkIrpPending` sets.
pub const SL_PENDING_RETURNED: u8 = 0x01;

/// `IRP_MN_MOUNT_VOLUME`.
pub const IRP_MN_MOUNT_VOLUME: u8 = 0x01;
/// `IRP_MN_VERIFY_VOLUME`.
pub const IRP_MN_VERIFY_VOLUME: u8 = 0x02;
/// `IRP_MN_LOAD_FILE_SYSTEM`.
pub const IRP_MN_LOAD_FILE_SYSTEM: u8 = 0x03;
/// `IRP_MN_QUERY_DIRECTORY`.
pub const IRP_MN_QUERY_DIRECTORY: u8 = 0x01;

// -------------------------------------------------------------------------------------------
// The two security majors: what the kernel's access check is asked, and where the request's
// fields are.
//
// `IRP_MJ_QUERY_SECURITY` and `IRP_MJ_SET_SECURITY` are the only majors whose answer is a
// *permission*.  A caller may read a descriptor only with `READ_CONTROL`, change a DACL only with
// `WRITE_DAC`, change the owner or group only with `WRITE_OWNER`, and touch the SACL only with
// `ACCESS_SYSTEM_SECURITY`; the decision belongs to the kernel's `SeAccessCheck`, not to this
// driver.  The rules below are the reference FSD's own (`drivers/filesystems/ntfs_new/security.c`
// in the ReactOS/LiberNT tree, which gates exactly these bits on exactly these mask names), and
// the values are measured rather than remembered: every `ACCESS_MASK` and `SECURITY_INFORMATION`
// constant here is `#define`d identically in LiberNT's `sdk/include/xdk/setypes.h` and in ReactOS
// master's, and identical again in the mingw-w64 `winnt.h` this crate is compiled against --
// `READ_CONTROL 0x00020000L`, `WRITE_DAC 0x00040000L`, `WRITE_OWNER 0x00080000L`,
// `ACCESS_SYSTEM_SECURITY 0x01000000L`, `SACL_SECURITY_INFORMATION 0x00000008L`.
// -------------------------------------------------------------------------------------------

/// `READ_CONTROL`: read an object's `SECURITY_DESCRIPTOR`.
pub const READ_CONTROL: u32 = 0x0002_0000;
/// `WRITE_DAC`: change an object's DACL.
pub const WRITE_DAC: u32 = 0x0004_0000;
/// `WRITE_OWNER`: change an object's owner or group.
pub const WRITE_OWNER: u32 = 0x0008_0000;
/// `ACCESS_SYSTEM_SECURITY`: read or change an object's SACL.
pub const ACCESS_SYSTEM_SECURITY: u32 = 0x0100_0000;
/// `SACL_SECURITY_INFORMATION`.
pub const SACL_SECURITY_INFORMATION: u32 = 0x0000_0008;
/// `LABEL_SECURITY_INFORMATION`: the mandatory integrity label.
///
/// A label is an ACE type inside the SACL, so reading one costs `ACCESS_SYSTEM_SECURITY`.  What
/// changing one costs is a policy the reference FSD states rather than the header: `ntfs_new` puts
/// `LABEL_SECURITY_INFORMATION` with `WRITE_OWNER`, and that is what [`set_security_access`] does.
pub const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;

/// `KernelMode`, as both `KPROCESSOR_MODE` and `IRP.RequestorMode` spell it (measured: 0).
pub const KERNEL_MODE_REQUESTOR: u8 = 0;
/// `UserMode` (measured: 1).
pub const USER_MODE_REQUESTOR: u8 = 1;

/// The access an `IRP_MJ_QUERY_SECURITY` request needs, from the parts it names.
///
/// `OWNER`, `GROUP` and `DACL` are all read with `READ_CONTROL`; the SACL -- and therefore the
/// integrity label inside it -- is a separate right, and is *not* implied by `READ_CONTROL` on any
/// NT, which is why the two are accumulated rather than chosen between.
#[must_use]
pub const fn query_security_access(information: u32) -> u32 {
    let mut required = 0;
    if information
        & (crate::perform::OWNER_SECURITY_INFORMATION
            | crate::perform::GROUP_SECURITY_INFORMATION
            | crate::perform::DACL_SECURITY_INFORMATION)
        != 0
    {
        required |= READ_CONTROL;
    }
    if information & (SACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION) != 0 {
        required |= ACCESS_SYSTEM_SECURITY;
    }
    required
}

/// The access an `IRP_MJ_SET_SECURITY` request needs, from the parts it names.
///
/// The owner, the group and the label are `WRITE_OWNER`; the DACL is `WRITE_DAC`; the SACL is
/// `ACCESS_SYSTEM_SECURITY`.  **The three are independent on purpose**: a mask that carries a DACL
/// and no owner must not be refused because the caller could not change the owner, and a mask that
/// carries an owner and no DACL must not silently be given DACL rights.  Collapsing them would be
/// the one mistake this handler must not make.
#[must_use]
pub const fn set_security_access(information: u32) -> u32 {
    let mut required = 0;
    if information
        & (crate::perform::OWNER_SECURITY_INFORMATION
            | crate::perform::GROUP_SECURITY_INFORMATION
            | LABEL_SECURITY_INFORMATION)
        != 0
    {
        required |= WRITE_OWNER;
    }
    if information & crate::perform::DACL_SECURITY_INFORMATION != 0 {
        required |= WRITE_DAC;
    }
    if information & SACL_SECURITY_INFORMATION != 0 {
        required |= ACCESS_SYSTEM_SECURITY;
    }
    required
}

/// The verdict a checked security request hands back to its handler.
///
/// Three cases, and each of them is a decision rather than a default:
///
/// * **nothing named, nothing to check** -- a mask of zero asks for no part of the descriptor, so
///   there is nothing to protect and the request proceeds.  Refusing it would deny a request that
///   cannot disclose or change anything;
/// * **granted** -- the kernel said yes;
/// * **denied** -- the kernel's own status is passed through when it produced one (a bad
///   impersonation level is `STATUS_BAD_IMPERSONATION_LEVEL`, not `STATUS_ACCESS_DENIED`), and a
///   refusal with no status becomes `STATUS_ACCESS_DENIED` rather than `STATUS_SUCCESS`, which is
///   the one answer a denial must never turn into.
pub fn security_verdict(required: u32, granted: bool, kernel_status: i32) -> Result<(), i32> {
    if required == 0 || granted {
        return Ok(());
    }
    if kernel_status == crate::status::STATUS_SUCCESS {
        Err(crate::status::STATUS_ACCESS_DENIED)
    } else {
        Err(kernel_status)
    }
}

/// The byte count a **failed** `IRP_MJ_QUERY_SECURITY` reports.
///
/// NT's callers size a security buffer in two steps: ask, be refused with
/// `STATUS_BUFFER_TOO_SMALL`, read the required size out of `IoStatus.Information`, and ask again.
/// The size therefore belongs in the byte count on that one status and nowhere else -- reporting it
/// with a failure that has no size would look like bytes transferred.
#[must_use]
pub fn query_security_failure_information(status: i32, checked: usize) -> usize {
    if status == crate::status::STATUS_BUFFER_TOO_SMALL {
        checked
    } else {
        0
    }
}

/// The status an `IRP_MJ_QUERY_SECURITY` with **no buffer** must report.
///
/// NT sizes a security buffer in two steps, and the first step passes `Length = 0`; the kernel's own
/// `ObGetObjectSecurity` does exactly that and treats anything other than `STATUS_BUFFER_TOO_SMALL`
/// as a hard failure.  A zero length is therefore a probe; a missing buffer at a non-zero length is
/// still `STATUS_INVALID_PARAMETER`.
#[must_use]
pub fn query_security_buffer_status(length: usize) -> i32 {
    if length == 0 {
        crate::status::STATUS_BUFFER_TOO_SMALL
    } else {
        crate::status::STATUS_INVALID_PARAMETER
    }
}

/// `IRP.RequestorMode`, measured at 64 on x86-64.
///
/// Measured the way `tools/nt-offsets` measures everything -- a C compiler asked for `offsetof`
/// against `ddk/ntddk.h`, both architectures -- and pinned by
/// `the_measured_security_layout_is_the_compilers`.
#[cfg(target_pointer_width = "64")]
pub const IRP_REQUESTOR_MODE: usize = 64;
/// `IRP.RequestorMode`, measured at 32 on i386.
#[cfg(target_pointer_width = "32")]
pub const IRP_REQUESTOR_MODE: usize = 32;

/// `Parameters.QuerySecurity.SecurityInformation`: the **first** member of its arm.
///
/// This was believed to be `Parameters.QuerySecurity.Length`'s slot, and it is not: the structure
/// is `{ SECURITY_INFORMATION SecurityInformation; ULONG POINTER_ALIGNMENT Length; }` -- in the
/// target kernel's own `iotypes.h`, in ReactOS master's, and in the mingw-w64 `wdm.h` this crate is
/// compiled against.  Reading a length at the first slot returned the mask instead, so every query
/// was refused with `STATUS_BUFFER_TOO_SMALL` for a one-to-fifteen-byte buffer; see
/// [`QUERY_SECURITY_LENGTH`] and `the_measured_security_layout_is_the_compilers`.
#[cfg(target_pointer_width = "64")]
pub const QUERY_SECURITY_INFORMATION: usize = 8;
/// `Parameters.QuerySecurity.SecurityInformation`, measured at 4 on i386.
#[cfg(target_pointer_width = "32")]
pub const QUERY_SECURITY_INFORMATION: usize = 4;

/// `Parameters.QuerySecurity.Length`: one pointer past the information mask, because the header
/// gives it `POINTER_ALIGNMENT`.
#[cfg(target_pointer_width = "64")]
pub const QUERY_SECURITY_LENGTH: usize = 16;
/// `Parameters.QuerySecurity.Length`, measured at 8 on i386.
#[cfg(target_pointer_width = "32")]
pub const QUERY_SECURITY_LENGTH: usize = 8;

/// `Parameters.SetSecurity.SecurityInformation`: again the first member of its arm.
///
/// The same mistake lived here: the descriptor was read at the arm's first slot, which is the mask
/// -- so `SET_SECURITY` would have treated a mask of `3` as a pointer and read a descriptor from a
/// low address.  `the_measured_security_layout_is_the_compilers` pins both slots.
#[cfg(target_pointer_width = "64")]
pub const SET_SECURITY_INFORMATION: usize = 8;
/// `Parameters.SetSecurity.SecurityInformation`, measured at 4 on i386.
#[cfg(target_pointer_width = "32")]
pub const SET_SECURITY_INFORMATION: usize = 4;

/// `Parameters.SetSecurity.SecurityDescriptor`, one pointer past the mask.
#[cfg(target_pointer_width = "64")]
pub const SET_SECURITY_DESCRIPTOR: usize = 16;
/// `Parameters.SetSecurity.SecurityDescriptor`, measured at 8 on i386.
#[cfg(target_pointer_width = "32")]
pub const SET_SECURITY_DESCRIPTOR: usize = 8;

/// `sizeof(SECURITY_SUBJECT_CONTEXT)`, the structure `SeCaptureSubjectContext` fills.
///
/// 32 bytes on x86-64 and 16 on i386, measured the same way.  The driver only ever hands its
/// address to the kernel, so its size is the only thing this crate needs to know about it.
#[cfg(target_pointer_width = "64")]
pub const SECURITY_SUBJECT_CONTEXT_SIZE: usize = 32;
/// `sizeof(SECURITY_SUBJECT_CONTEXT)`, measured at 16 on i386.
#[cfg(target_pointer_width = "32")]
pub const SECURITY_SUBJECT_CONTEXT_SIZE: usize = 16;

/// How large a buffer the security handlers use for a descriptor.
///
/// The descriptors this driver produces come from [`crate::security::Descriptor::from_mode`],
/// which emits at most three `ACCESS_ALLOWED_ACE`s (one per POSIX class) over two `S-1-22-*` SIDs,
/// and `the_security_buffer_holds_what_the_mapping_writes` requires that the widest descriptor it
/// can emit fits.  A descriptor that does not fit is refused rather than truncated, so this being
/// too small fails closed.
pub const SECURITY_DESCRIPTOR_MAX: usize = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_required_major_is_present_exactly_once() {
        // The required set: omitting any of these means the I/O manager calls a
        // null pointer on a volume the driver claimed.
        for required in [
            "IRP_MJ_CREATE", "IRP_MJ_CLOSE", "IRP_MJ_READ", "IRP_MJ_WRITE",
            "IRP_MJ_QUERY_INFORMATION", "IRP_MJ_SET_INFORMATION",
            "IRP_MJ_FLUSH_BUFFERS", "IRP_MJ_QUERY_VOLUME_INFORMATION",
            "IRP_MJ_DIRECTORY_CONTROL", "IRP_MJ_FILE_SYSTEM_CONTROL",
            "IRP_MJ_DEVICE_CONTROL", "IRP_MJ_SHUTDOWN", "IRP_MJ_LOCK_CONTROL",
            "IRP_MJ_CLEANUP", "IRP_MJ_QUERY_SECURITY", "IRP_MJ_SET_SECURITY",
            "IRP_MJ_PNP",
        ] {
            let n = MAJORS.iter().filter(|m| m.name == required).count();
            assert_eq!(n, 1, "{required} must appear exactly once, found {n}");
        }
        // Every code is distinct and fits the dispatch array.
        let mut seen = alloc::vec::Vec::new();
        for m in MAJORS {
            assert!(!seen.contains(&m.code), "duplicate major {:#04x}", m.code);
            seen.push(m.code);
            assert!(
                (m.code as usize) < DISPATCH_TABLE_LEN,
                "{m:?} does not fit the dispatch array"
            );
            assert!(!m.why.is_empty(), "{m:?} must say why it is needed");
        }
        assert_eq!(DISPATCH_TABLE_LEN, 28, "IRP_MJ_MAXIMUM_FUNCTION is 0x1b");
    }

    /// The honesty check: the documented state and the installed handlers must correspond.
    ///
    /// This asserted that *nothing* was implemented, and said so in its own failure message: "if a
    /// handler is implemented, update this test and the crate docs together".  A count of zero is
    /// the right claim while the driver installs no handlers, and the wrong one once it does, so
    /// the check is now the correspondence itself -- every installed major is claimed, and nothing
    /// is claimed that is not installed.  It cannot be satisfied by editing a number.
    #[test]
    fn nothing_claims_to_be_implemented_that_is_not() {
        for code in INSTALLED_MAJORS {
            let entry = lookup(code)
                .unwrap_or_else(|| panic!("installed major {code:#04x} is not in the table"));
            assert!(
                matches!(entry.state, Dispatch::Implemented | Dispatch::Delegating),
                "{} has a handler installed but the table calls it {:?}",
                entry.name,
                entry.state
            );
        }
        for m in MAJORS
            .iter()
            .filter(|m| matches!(m.state, Dispatch::Implemented | Dispatch::Delegating))
        {
            assert!(
                INSTALLED_MAJORS.contains(&m.code),
                "{} claims {:?} but `dispatch.rs` installs no handler for it",
                m.name,
                m.state
            );
        }
        assert_eq!(
            MAJORS.iter().filter(|m| m.state == Dispatch::Implemented).count(),
            14,
            "everything that reaches the volume -- create, close, read, write, set-information, cleanup, flush, the two query majors, directory control, the two security majors and lock control -- plus shutdown, which states the volume cleanly unmounted"
        );
        // The policy that *is* implemented lives in f2fs-core and is tested
        // there against real images: volume probing, attributes and volume flags.
        assert!(f2fs_core::probe_volume(&f2fs_core::blockdev::VecDevice::zeroed(64))
            == f2fs_core::ProbeOutcome::NotF2fs);
    }

    #[test]
    fn lookup_is_exact() {
        assert_eq!(lookup(0x0d).map(|m| m.name), Some("IRP_MJ_FILE_SYSTEM_CONTROL"));
        assert!(lookup(0x01).is_none(), "named-pipe create is not an FSD concern");
    }
    /// The table's states, pinned to what `dispatch.rs` actually installs.
    ///
    /// This is the honesty mechanism doing its job: the two majors that answer by *dispatching on a
    /// sub-code* are `Delegating` -- file-system control by `IRP_MN_*`, device control by FSCTL code
    /// -- and the twelve whose handlers answer a request directly are `Implemented`.
    #[test]
    fn the_states_match_what_the_driver_installs() {
        let count = |state: Dispatch| MAJORS.iter().filter(|m| m.state == state).count();
        assert_eq!(
            count(Dispatch::Delegating),
            2,
            "file-system control (the volume minor functions) and device control (the FSCTLs)"
        );
        assert_eq!(
            count(Dispatch::Implemented),
            14,
            "and read, write, set-information, cleanup, flush, close, lock control and the two security majors"
        );
        assert_eq!(count(Dispatch::Delegated), 0, "no major is delegated to the I/O manager");
        // The states partition the table, so a new entry cannot be added without landing in one.
        assert_eq!(
            count(Dispatch::Scaffold)
                + count(Dispatch::Delegating)
                + count(Dispatch::Implemented)
                + count(Dispatch::Delegated),
            MAJORS.len()
        );
        // And the majors the handlers are installed for are the ones the table names.
        for code in [
            IRP_MJ_CREATE,
            IRP_MJ_CLOSE,
            IRP_MJ_READ,
            IRP_MJ_WRITE,
            IRP_MJ_SET_INFORMATION,
            IRP_MJ_CLEANUP,
            IRP_MJ_FLUSH_BUFFERS,
            IRP_MJ_QUERY_INFORMATION,
            IRP_MJ_QUERY_VOLUME_INFORMATION,
        ] {
            let entry = lookup(code).expect("the major is in the table");
            assert_eq!(entry.state, Dispatch::Implemented, "{}", entry.name);
        }
        let fsctl = lookup(IRP_MJ_FILE_SYSTEM_CONTROL).expect("the major is in the table");
        assert_eq!(fsctl.state, Dispatch::Delegating, "{}", fsctl.name);
    }

    /// The device type a filesystem's control device must carry, and the reason it is not the
    /// obvious one.
    ///
    /// `FILE_DEVICE_FILE_SYSTEM` is 9 and reads like the name for the job; ReactOS's
    /// `IoRegisterFileSystem` switches on the type, falls through for anything that is not one of
    /// the four `*_FILE_SYSTEM` values, and registers nothing.  A driver that picked 9 would never be
    /// offered a volume -- with no error anywhere to explain it.
    #[test]
    fn the_control_device_type_is_the_one_that_registers() {
        assert_eq!(crate::status::FILE_DEVICE_DISK_FILE_SYSTEM, 8);
        assert_eq!(crate::status::FILE_DEVICE_DISK, 7, "and it is not the disk type either");
        assert_ne!(
            crate::status::FILE_DEVICE_DISK_FILE_SYSTEM,
            9,
            "9 is FILE_DEVICE_FILE_SYSTEM, which registers nothing"
        );
    }

    // -------------------------------------------------------------------------------------
    // The security majors.
    // -------------------------------------------------------------------------------------

    /// Which `ACCESS_MASK` each `SECURITY_INFORMATION` part costs.
    ///
    /// The reference FSD's own mapping (`ntfs_new/security.c`), stated as a table so that a change
    /// to it is a failing test rather than a quiet widening.  The negative assertions are the
    /// point: `DACL` must **not** be reachable with `READ_CONTROL` on the write side (that would let
    /// a reader rewrite the DACL), and `OWNER` must not need `WRITE_DAC` (that would refuse an
    /// owner change to a caller who legitimately has `WRITE_OWNER` and no DACL right).
    #[test]
    fn each_security_information_part_costs_its_own_access() {
        use crate::perform::{DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};

        // Query: the DACL, owner and group are all read with READ_CONTROL.
        for information in [
            OWNER_SECURITY_INFORMATION,
            GROUP_SECURITY_INFORMATION,
            DACL_SECURITY_INFORMATION,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
        ] {
            assert_eq!(
                query_security_access(information),
                READ_CONTROL,
                "query of {information:#x} is a READ_CONTROL request"
            );
        }
        // The SACL (and the label inside it) is ACCESS_SYSTEM_SECURITY, and READ_CONTROL does not
        // imply it: a mask naming both parts must ask for both rights.
        assert_eq!(query_security_access(SACL_SECURITY_INFORMATION), ACCESS_SYSTEM_SECURITY);
        assert_eq!(query_security_access(LABEL_SECURITY_INFORMATION), ACCESS_SYSTEM_SECURITY);
        assert_eq!(
            query_security_access(DACL_SECURITY_INFORMATION | SACL_SECURITY_INFORMATION),
            READ_CONTROL | ACCESS_SYSTEM_SECURITY,
            "both parts named, both rights required"
        );
        assert_eq!(query_security_access(0), 0, "nothing named, nothing required");

        // Set: the DACL is WRITE_DAC and nothing else.
        assert_eq!(set_security_access(DACL_SECURITY_INFORMATION), WRITE_DAC);
        assert_ne!(
            set_security_access(DACL_SECURITY_INFORMATION),
            READ_CONTROL,
            "a DACL write is not a read right"
        );
        // The owner and the group are WRITE_OWNER, and a DACL right is not required for them.
        assert_eq!(set_security_access(OWNER_SECURITY_INFORMATION), WRITE_OWNER);
        assert_eq!(set_security_access(GROUP_SECURITY_INFORMATION), WRITE_OWNER);
        assert_ne!(
            set_security_access(OWNER_SECURITY_INFORMATION),
            set_security_access(DACL_SECURITY_INFORMATION),
            "an owner change and a DACL change are different rights"
        );
        // The three are independent: a mask naming all of them needs all three.
        assert_eq!(
            set_security_access(
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | SACL_SECURITY_INFORMATION
            ),
            WRITE_OWNER | WRITE_DAC | ACCESS_SYSTEM_SECURITY
        );
        // The label is an SACL ACE, so changing one is a WRITE_OWNER operation (the reference FSD's
        // rule), not an ACCESS_SYSTEM_SECURITY one.
        assert_eq!(set_security_access(LABEL_SECURITY_INFORMATION), WRITE_OWNER);
        assert_eq!(set_security_access(0), 0);
    }

    /// A denial becomes `STATUS_ACCESS_DENIED` and never `STATUS_SUCCESS`.
    ///
    /// This is the test that would catch the failure that matters most: a handler that "simplifies"
    /// the verdict to a status passthrough would turn a kernel refusal with a zero status into
    /// success, and the security descriptor would be handed over anyway.
    #[test]
    fn a_refused_security_request_never_becomes_success() {
        use crate::status::{STATUS_ACCESS_DENIED, STATUS_INVALID_SECURITY_DESCR, STATUS_SUCCESS};

        assert_eq!(security_verdict(READ_CONTROL, true, STATUS_SUCCESS), Ok(()));
        assert_eq!(
            security_verdict(READ_CONTROL, false, STATUS_ACCESS_DENIED),
            Err(STATUS_ACCESS_DENIED)
        );
        // The kernel's own reason is passed through rather than flattened, so a caller can tell
        // *why* it was refused.  (The value used here is the crate's own pinned status; the point
        // is only that a produced status is not replaced by a generic one.)
        assert_eq!(
            security_verdict(WRITE_DAC, false, STATUS_INVALID_SECURITY_DESCR),
            Err(STATUS_INVALID_SECURITY_DESCR)
        );
        // A refusal with no status is a refusal, not a success.
        assert_eq!(security_verdict(WRITE_DAC, false, STATUS_SUCCESS), Err(STATUS_ACCESS_DENIED));
        // A request that names no part of the descriptor has nothing to check -- and must not be
        // denied for a check that was never made.
        assert_eq!(security_verdict(0, false, STATUS_ACCESS_DENIED), Ok(()));
    }

    /// A zero-length query is the kernel's size probe, and must not be reported as a bad parameter.
    ///
    /// `ObGetObjectSecurity` passes `Length = 0` first and accepts only `STATUS_BUFFER_TOO_SMALL`;
    /// measured: answering `STATUS_INVALID_PARAMETER` made every `ObCheckObjectAccess` on a file
    /// object fail, so `NtSaveKeyEx`'s kernel-handle open returned `0xC000000D` and setup reported
    /// `ERROR_CREATE_HIVE`.  A non-zero length with no usable buffer is still a bad parameter.
    #[test]
    fn a_zero_length_query_is_a_probe_not_a_bad_parameter() {
        use crate::status::{STATUS_BUFFER_TOO_SMALL, STATUS_INVALID_PARAMETER};

        assert_eq!(query_security_buffer_status(0), STATUS_BUFFER_TOO_SMALL);
        assert_eq!(query_security_buffer_status(1), STATUS_INVALID_PARAMETER);
        assert_eq!(query_security_buffer_status(512), STATUS_INVALID_PARAMETER);
    }

    /// A refused query reports the buffer size the caller needs, and a failed one reports nothing.
    ///
    /// This is the two-call protocol every caller of `GetFileSecurity` uses: the refusal must carry
    /// the required length, because that is the only place it can come from.
    #[test]
    fn a_small_buffer_tells_the_caller_what_to_allocate() {
        use crate::status::{STATUS_BUFFER_TOO_SMALL, STATUS_OBJECT_NAME_NOT_FOUND};

        assert_eq!(
            query_security_failure_information(STATUS_BUFFER_TOO_SMALL, 132),
            132,
            "the size the gate measured travels in the byte count"
        );
        assert_eq!(
            query_security_failure_information(STATUS_OBJECT_NAME_NOT_FOUND, 132),
            0,
            "a failure that is not about the buffer transfers nothing"
        );
    }

    /// The offsets the two security handlers read, measured, and *not* the ones they used to read.
    ///
    /// Measured by compiling a probe against mingw-w64's `ddk/ntddk.h` for both architectures --
    /// the `tools/nt-offsets` method -- and cross-checked here against two numbers the crate already
    /// measured independently: `IOSL_PARAMS` (where `Parameters` begins) and the pointer width.
    /// `IO_SECURITY_CONTEXT`, `IRP` and `SECURITY_SUBJECT_CONTEXT` were measured by the same probe.
    ///
    /// The `assert_ne!` is the bug this pins.  `Parameters.QuerySecurity` is
    /// `{ SECURITY_INFORMATION SecurityInformation; ULONG POINTER_ALIGNMENT Length; }`, so its first
    /// member is the *mask*, not the length -- and the handler used the `QueryDirectory` length
    /// offset, which is that first member.  A query therefore asked `perform::query_security` for a
    /// one-to-fifteen-byte buffer and always failed `STATUS_BUFFER_TOO_SMALL`; the same mistake on
    /// the set side made a mask look like a `SECURITY_DESCRIPTOR *`.
    #[test]
    fn the_measured_security_layout_is_the_compilers() {
        use core::mem::size_of;

        let pointer = size_of::<usize>();
        // Parameters begins at IOSL_PARAMS; both security arms put the information mask first.
        assert_eq!(QUERY_SECURITY_INFORMATION, crate::measured::IOSL_PARAMS);
        assert_eq!(SET_SECURITY_INFORMATION, crate::measured::IOSL_PARAMS);
        // Length is pointer-aligned behind the mask, and the descriptor is one pointer behind it.
        // Both `Parameters` arms begin on a pointer boundary (`IOSL_PARAMS` is 8 on x86-64 and 4 on
        // i386), so "four bytes, then round up to the pointer width" is exactly one pointer width --
        // which is why these two offsets are pointer-sized steps rather than the four bytes the
        // neighbouring `QueryDirectory` arm uses for its length.
        assert_eq!(QUERY_SECURITY_LENGTH, crate::measured::IOSL_PARAMS + pointer);
        assert_eq!(SET_SECURITY_DESCRIPTOR, crate::measured::IOSL_PARAMS + pointer);
        // The accessors this replaced read these slots.  If someone reintroduces
        // `security_length()` or `set_security_descriptor()` in a security handler, one of these
        // two equalities holds again and this test still passes -- so the *source* check in
        // `the_security_handlers_ask_the_kernel_before_they_touch_anything` is what catches that.
        assert_ne!(
            QUERY_SECURITY_LENGTH, crate::measured::QD_LENGTH,
            "QuerySecurity.Length is *not* the QueryDirectory length offset: the mask comes first"
        );
        assert_ne!(SET_SECURITY_DESCRIPTOR, crate::measured::CREATE_SECURITY, "nor is the descriptor the first slot");
        assert_ne!(SET_SECURITY_INFORMATION, SET_SECURITY_DESCRIPTOR, "mask and descriptor are different slots");

        // RequestorMode lives inside the IRP, before the current stack location.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(IRP_REQUESTOR_MODE, 64, "measured on x86-64");
        #[cfg(target_pointer_width = "32")]
        assert_eq!(IRP_REQUESTOR_MODE, 32, "measured on i386");
        // Constant folds, and is checked as one: RequestorMode sits inside the IRP, before the
        // stack pointer it hands out.
        const _: () = assert!(IRP_REQUESTOR_MODE < crate::measured::IRP_STACK);
        const _: () = assert!(IRP_REQUESTOR_MODE < crate::measured::IRP_SIZE);

        // SECURITY_SUBJECT_CONTEXT is four pointer-width slots -- two tokens, the impersonation
        // level and the process audit id -- and the driver only ever passes its address.
        assert_eq!(SECURITY_SUBJECT_CONTEXT_SIZE, pointer * 4);
    }

    /// The buffer the security handlers use is large enough for the widest descriptor the driver
    /// can emit -- and the check is against the builder, not against arithmetic.
    #[test]
    fn the_security_buffer_holds_what_the_mapping_writes() {
        use crate::security::Descriptor;

        // Every class set, a two-subauthority SID on each side, inheritance on: the widest thing
        // `from_mode` can produce.
        for (mode, uid, gid, inheritable) in [
            (0o777u16, u32::MAX, u32::MAX, true),
            (0o000, 0, 0, false),
            (0o644, 1000, 1000, true),
            (0o755, 0, 0, true),
        ] {
            let (bytes, _) = Descriptor::from_mode(mode, uid, gid, inheritable).encode();
            assert!(
                bytes.len() <= SECURITY_DESCRIPTOR_MAX,
                "mode {mode:o} encodes to {} bytes, over the {SECURITY_DESCRIPTOR_MAX}-byte buffer",
                bytes.len()
            );
        }
    }

    /// The source-level half: both handlers ask the kernel's access check before they touch a
    /// descriptor, and neither reads the layout slots that were wrong.
    ///
    /// This is a weak oracle and it says so: the handlers are `#[cfg(windows)]`, so no test on this
    /// host can execute one.  What it *can* do is fail when a handler is reverted to a stub (the
    /// call disappears), when the capture/release pair is dropped, or when the measured offsets are
    /// swapped back for the accessors that read the wrong slots -- which is exactly the regression
    /// that shipped, since `perform`'s own tests cannot see the IRP at all.
    #[test]
    fn the_security_handlers_ask_the_kernel_before_they_touch_anything() {
        let source = include_str!("dispatch.rs");

        // The call into `ntoskrnl`, its subject-context capture and release, and the mapping the
        // access check needs.
        assert!(source.contains("ffi::SeAccessCheck("), "the gate must reach the kernel's SeAccessCheck");
        assert!(
            source.contains("ffi::SeCaptureSubjectContext("),
            "a request has no subject context of its own; it must be captured"
        );
        assert!(
            source.contains("ffi::SeReleaseSubjectContext("),
            "every capture is released, or the token is leaked for the thread's lifetime"
        );
        assert!(
            source.contains("ffi::IoGetFileObjectGenericMapping("),
            "generic rights are mapped through the kernel's file-object mapping, not a local copy"
        );

        // Both handlers call the gate, and call it before handing anything to `perform`.
        for handler in ["fn query_security(", "fn set_security("] {
            let after = source
                .split(handler)
                .nth(1)
                .unwrap_or_else(|| panic!("{handler} is gone from dispatch.rs"));
            let body = after.split("unsafe extern \"system\" fn ").next().unwrap_or(after);
            assert!(
                body.contains("authorize_security("),
                "{handler} does not call the access-check gate: a stub would pass this test's \
                 absence, which is why the assertion exists"
            );
        }

        // And the wrong slots stay gone: these accessors read the arm's first member, which is the
        // information mask, not the length or the descriptor.
        for broken in ["security_length()", "set_security_descriptor()", "set_security_information()"] {
            assert!(
                !source.contains(broken),
                "{broken} reads the wrong slot of its Parameters arm; use the measured offset"
            );
        }
        // The *reads*, not merely a mention of the constant: a doc comment names these too, so a
        // bare `contains` would pass while the handler read the wrong slot.
        for read in [
            "stack_u32(stack, majors::QUERY_SECURITY_INFORMATION)",
            "stack_u32(stack, majors::QUERY_SECURITY_LENGTH)",
            "stack_u32(stack, majors::SET_SECURITY_INFORMATION)",
            "stack_pointer(stack, majors::SET_SECURITY_DESCRIPTOR)",
        ] {
            assert!(source.contains(read), "the handler must contain `{read}`");
        }
        // The refusal carries the size the caller has to allocate, or the two-call protocol stalls.
        assert!(
            source.contains("query_security_failure_information(status, checked)"),
            "a refused query must report the required buffer size in the byte count"
        );
    }

    /// **The byte-range lock path is wired to the kernel's package, in both directions.**
    ///
    /// The handlers are `#[cfg(windows)]`, so no host test can execute one.  What a test *can* do is
    /// fail when the wiring disappears or changes shape -- a lock handler that never reaches
    /// `FsRtlProcessFileLock`, a read or a write that never asks the package, or a cleanup that frees
    /// the inode's lock without dropping its ranges first.  Each of those has a plausible-looking
    /// version that does nothing at all, and "does nothing" is exactly what the guest measured before
    /// this round: `LockFileEx` answered win32=1 with no lock behind it.
    ///
    /// The *semantics* -- grant, conflict, owner exemption, shared ranges, the blocking queue -- are the
    /// package's, and the measurement is the guest's `LockFileEx`/`UnlockFileEx` stage with a second
    /// handle and an owner write.
    #[test]
    fn the_lock_control_major_is_wired_to_the_kernel_lock_package() {
        let source = include_str!("dispatch.rs");

        // The handler hands the request to the package, with the package owning the IRP.
        assert!(
            source.contains("ffi::FsRtlProcessFileLock("),
            "IRP_MJ_LOCK_CONTROL must reach FsRtlProcessFileLock, or LockFileEx has no lock behind it"
        );
        // The package object is per inode and lazy.
        assert!(source.contains("ffi::FsRtlAllocateFileLock("), "the inode's FILE_LOCK must be allocated");
        assert!(
            source.contains("state.locks.handle(context.ino)"),
            "a second lock request must find the inode's existing FILE_LOCK, not allocate another"
        );
        // Enforcement, on both paths and with the matching direction.
        for call in ["ffi::FsRtlFastCheckLockForRead(", "ffi::FsRtlFastCheckLockForWrite("] {
            assert!(source.contains(call), "read and write must consult the lock package: {call} missing");
        }
        assert!(
            source.contains("context.ino, offset, length, false)"),
            "the read path must check for read access"
        );
        assert!(
            source.contains("context.ino, offset, length, true)"),
            "the write path must check for write access"
        );
        // Release and free, at the two moments that differ: cleanup drops the closing object's ranges,
        // close frees the inode's lock once the last file object is deleted.
        assert!(
            source.contains("state.locks.release_on_last_object("),
            "cleanup must release through the table, only when it is the last file object"
        );
        assert!(
            source.contains("ffi::FsRtlFastUnlockAll("),
            "cleanup must drop the closing object's ranges"
        );
        assert!(
            source.contains("state.locks.object_closed("),
            "close must count file objects, because the lock outlives a handle whose request is queued"
        );
        assert!(source.contains("state.locks.free("), "the last close must free the inode's FILE_LOCK");
        assert!(source.contains("ffi::FsRtlFreeFileLock("), "the free must reach the package");
        // And the dispatcher must not complete a lock IRP the package already completed.
        assert!(
            source.contains("!crate::irp::completes_itself(major)"),
            "the one completion site must skip the major whose handler completes its own IRP"
        );
    }

    /// **Every created file object publishes a `SECTION_OBJECT_POINTERS`, and the last close frees it.**
    ///
    /// Same shape as the lock test: the handlers are `#[cfg(windows)]`, so the host can only read the
    /// source.  What the assertions protect is the pair that makes mapping possible at all -- the
    /// pointer set on the file object (null means `NtCreateSection` refuses the file) and its block
    /// allocated from **non-paged** pool and zeroed (the memory manager dereferences those words).
    #[test]
    fn every_file_object_publishes_a_section_block() {
        let source = include_str!("dispatch.rs");
        assert!(
            source.contains("(*file).set_section_object_pointer("),
            "create must publish the section pointers; a null one makes the file unmappable"
        );
        assert!(
            source.contains("ffi::ExAllocatePoolWithTag("),
            "the block must come from the kernel's pool"
        );
        assert!(
            source.contains("ffi::NON_PAGED_POOL"),
            "the memory manager writes into the block, so it cannot be pageable"
        );
        assert!(
            source.contains("core::ptr::write_bytes(allocated.cast::<u8>(), 0, crate::inode::BLOCK_SIZE)"),
            "the block must be zeroed: garbage there is a section object pointer Mm would dereference"
        );
        assert!(
            source.contains("state.inodes.object_opened(outcome.ino)"),
            "the block must be counted per file object, so the last close can free it"
        );
        assert!(
            source.contains("state.inodes.free(ino,"),
            "the last close must free the block"
        );
        assert!(
            source.contains("ffi::ExFreePoolWithTag(pointer as Pvoid, crate::inode::TAG)"),
            "the free must use the allocation's own tag"
        );
        // The second half of the block: the FCB header the memory manager reads.  A missing
        // `FsContext` publication is what made a mapped file read as zeros on the guest.
        assert!(
            source.contains("(*file).set_fs_context((pointer + crate::inode::FCB_OFFSET) as Pvoid)"),
            "FsContext must be the FCB header, not the per-handle context"
        );
        assert!(
            source.contains("(*file).set_fs_context2(context.cast())"),
            "the per-handle context belongs in FsContext2"
        );
        assert!(
            source.contains("crate::inode::set_sizes("),
            "the FCB header's sizes must be published at create and refreshed after writes"
        );
        assert!(
            source.contains("ffi::ExInitializeResourceLite("),
            "the FCB header's Resource must be a real ERESOURCE"
        );
        // The cache manager: created per handle and joined to the inode's block, and dropped in
        // cleanup after the flush.  The kernel's `CcNtReferenceFileMap` now revives a Closing map
        // (the old `ASSERT(!NtMap->Closing)` was why the teardown was disabled and every cached
        // file leaked one map and one file-object reference; measured 0x1E/0x80000003 at
        // `CcNtReferenceMap+59`).
        assert!(
            source.contains("ffi::CcInitializeCacheMap("),
            "the cache map must be created, or every cached read has no private cache map"
        );
        assert!(
            source.contains("ffi::CcUninitializeCacheMap("),
            "the cache map must be dropped at cleanup, or every cached file leaks a map"
        );
        assert!(
            source.contains("CcNtReferenceFileMap"),
            "the teardown depends on the kernel reviving a Closing map, and that must be recorded"
        );
        // The I/O manager's fast path: once a handle has a private cache map, ReactOS insists both
        // entries exist (io/iomgr/iofunc.c:2884,3957).
        assert!(
            source.contains("crate::measured::FASTIO_READ, fast_io_read as usize"),
            "the cache manager's read entry must be published"
        );
        assert!(
            source.contains("crate::measured::FASTIO_WRITE, fast_io_write as usize"),
            "and its write entry"
        );
        assert!(
            source.contains("crate::inode::CALLBACKS_OFFSET"),
            "the callback table must live in the block, because Cc keeps the pointer"
        );
    }

    /// **The section-synchronization fast-io entries are published, because the alternative is a bugcheck.**
    ///
    /// `FsRtlAcquireToCreateMappedSection` casts `FileObject->FsContext` to an `FSRTL_COMMON_FCB_HEADER`
    /// and dereferences `FcbHeader->Resource` when the driver has no `AcquireFileForNtCreateSection`
    /// (`ntoskrnl/fsrtl/fastio.c:1629`).  This driver's FsContext is a `FileContext`, not an FCB, and the
    /// guest bugchecked exactly there on the first `CreateFileMapping` -- so the table existing, being
    /// published on the driver object, and naming both callbacks is what keeps the fallback away.
    #[test]
    fn the_section_synchronization_fast_io_entries_are_published() {
        let source = include_str!("dispatch.rs");
        assert!(
            source.contains("unsafe { install_fast_io(driver_object) }"),
            "DriverEntry must publish the fast-io dispatch before anything can open a file"
        );
        assert!(
            source.contains("(*driver_object).FastIoDispatch"),
            "the table must reach the driver object the I/O manager reads"
        );
        for entry in ["FASTIO_ACQUIRE_SECTION", "FASTIO_RELEASE_SECTION"] {
            assert!(
                source.contains(entry),
                "the table must fill the measured offset `{entry}`; a guessed offset points at another callback"
            );
        }
        for callback in ["acquire_for_nt_create_section", "release_for_nt_create_section"] {
            assert!(
                source.contains(callback),
                "the callback `{callback}` must exist and be published; a null entry re-enables the FCB cast"
            );
        }
        assert!(
            source.contains("SizeOfFastIoDispatch") || source.contains("FASTIO_SIZE as u32"),
            "the table's own size goes in its first field"
        );
    }

    /// The volume does not advertise a capability the driver does not honour.
    ///
    /// `FILE_PERSISTENT_ACLS` (0x0000_0008) is Windows' promise that a file system **preserves and
    /// enforces** ACLs.  This driver does neither completely: `IRP_MJ_SET_SECURITY` reduces a DACL
    /// to `i_mode` and the descriptor a query returns is re-derived from those bits, so a DACL is
    /// preserved only as far as a POSIX mode can express it; and no path but the two security majors
    /// consults a descriptor, so an open, a read or a write is never refused by one.  The attribute
    /// is how an application discovers the capability, so claiming it would be worse than omitting
    /// it.  When enforcement and preservation both exist, this test changes with them.
    #[test]
    fn the_volume_does_not_claim_persistent_acls() {
        use f2fs_core::blockdev::VecDevice;

        // `FILE_PERSISTENT_ACLS`, measured against `winnt.h` on both sides: LiberNT's and ReactOS's
        // `setypes.h` and mingw-w64's `winnt.h` all say 0x00000008.
        const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;

        let device = VecDevice::zeroed(16384);
        f2fs_core::format(&device, &f2fs_core::FormatOptions::default()).expect("format");
        let facts = crate::perform::facts_of(&device).expect("the volume's facts");

        assert_eq!(
            facts.attributes & FILE_PERSISTENT_ACLS,
            0,
            "the driver must not advertise persistent ACLs while its only enforcement is in the two \
             security majors and its only storage is the mode"
        );
        // And the flags it does advertise are still the ones the volume has: case-sensitive search,
        // case-preserving names, and open-by-file-id.
        assert_eq!(facts.attributes, 0x00c0_0003, "the volume's attribute word");
    }
}
