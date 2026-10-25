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
pub const INSTALLED_MAJORS: [u8; 15] = [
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
];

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
        why: "IRP_MN_MOUNT_VOLUME creates the volume device, fills its extension and links the VPB; IRP_MN_VERIFY_VOLUME compares the superblock UUID.  Every other minor function is refused" },
    Major { code: 0x0e, name: "IRP_MJ_DEVICE_CONTROL", state: Dispatch::Delegating,
        why: "answers FSCTL_IS_VOLUME_DIRTY from the last checkpoint and accepts FSCTL_MARK_VOLUME_DIRTY; refuses a recognised code it does not perform with STATUS_NOT_SUPPORTED (FSCTL_MOVE_FILE is declined because a move on a log-structured volume is a rewrite) and an unknown one with STATUS_INVALID_DEVICE_REQUEST" },
    Major { code: 0x10, name: "IRP_MJ_SHUTDOWN", state: Dispatch::Implemented,
        why: "writes a checkpoint with CP_UMOUNT_FLAG set, so the next boot does not pay for a repair with nothing to repair; the volume device is registered through IoRegisterShutdownNotification, without which the handler would exist and never run" },
    Major { code: 0x11, name: "IRP_MJ_LOCK_CONTROL", state: Dispatch::Scaffold,
        why: "FsRtlProcessFileLock; NT byte-range locks" },
    Major { code: 0x12, name: "IRP_MJ_CLEANUP", state: Dispatch::Implemented,
        why: "completes without doing anything, and the why matters: a delete is immediate, so nothing is pending, and share access is not tracked, so nothing is released" },
    Major { code: 0x14, name: "IRP_MJ_QUERY_SECURITY", state: Dispatch::Implemented,
        why: "synthesise a DACL from i_mode, i_uid and i_gid" },
    Major { code: 0x15, name: "IRP_MJ_SET_SECURITY", state: Dispatch::Implemented,
        why: "the SD -> POSIX ACL synthesis; see docs/nt-integration.md" },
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
/// `IRP_MN_MOUNT_VOLUME`.
pub const IRP_MN_MOUNT_VOLUME: u8 = 0x01;
/// `IRP_MN_VERIFY_VOLUME`.
pub const IRP_MN_VERIFY_VOLUME: u8 = 0x02;
/// `IRP_MN_LOAD_FILE_SYSTEM`.
pub const IRP_MN_LOAD_FILE_SYSTEM: u8 = 0x03;
/// `IRP_MN_QUERY_DIRECTORY`.
pub const IRP_MN_QUERY_DIRECTORY: u8 = 0x01;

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
            13,
            "everything that reaches the volume -- create, close, read, write, set-information, cleanup, flush, the two query majors, directory control and the two security majors -- plus shutdown, which states the volume cleanly unmounted"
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
            13,
            "and read, write, set-information, cleanup, flush, close and the two security majors"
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

}
