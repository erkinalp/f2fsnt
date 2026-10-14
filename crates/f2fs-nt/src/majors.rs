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
    Major { code: 0x00, name: "IRP_MJ_CREATE", state: Dispatch::Delegating,
        why: "unpacks and validates the disposition and options and turns the name into a path; the lookup and the create/open action need the mount that IRP_MN_MOUNT_VOLUME would establish" },
    Major { code: 0x02, name: "IRP_MJ_CLOSE", state: Dispatch::Scaffold,
        why: "final reference released" },
    Major { code: 0x03, name: "IRP_MJ_READ", state: Dispatch::Scaffold,
        why: "file data, including paging I/O which \\WINDOWS depends on" },
    Major { code: 0x04, name: "IRP_MJ_WRITE", state: Dispatch::Scaffold,
        why: "needs the mutation write path, which does not exist yet" },
    Major { code: 0x05, name: "IRP_MJ_QUERY_INFORMATION", state: Dispatch::Delegating,
        why: "answers from the class dispatch and the query protocol; needs IRP_MJ_CREATE, which does not exist, to set the file context every request reads" },
    Major { code: 0x06, name: "IRP_MJ_SET_INFORMATION", state: Dispatch::Scaffold,
        why: "rename, truncate, delete-on-close" },
    Major { code: 0x09, name: "IRP_MJ_FLUSH_BUFFERS", state: Dispatch::Scaffold,
        why: "flush; a no-op until writes exist, but must not be missing" },
    Major { code: 0x0a, name: "IRP_MJ_QUERY_VOLUME_INFORMATION", state: Dispatch::Delegating,
        why: "answers from the volume-information layer; needs a mount to fill the device extension it reads" },
    Major { code: 0x0c, name: "IRP_MJ_DIRECTORY_CONTROL", state: Dispatch::Scaffold,
        why: "IRP_MN_QUERY_DIRECTORY; '.' and '..' come from the on-disk dentries" },
    Major { code: 0x0d, name: "IRP_MJ_FILE_SYSTEM_CONTROL", state: Dispatch::Scaffold,
        why: "IRP_MN_MOUNT_VOLUME is how a volume is claimed at all" },
    Major { code: 0x0e, name: "IRP_MJ_DEVICE_CONTROL", state: Dispatch::Scaffold,
        why: "FSCTL entry point for f2fsctl.exe" },
    Major { code: 0x10, name: "IRP_MJ_SHUTDOWN", state: Dispatch::Scaffold,
        why: "flush and checkpoint so the volume is cleanly unmounted" },
    Major { code: 0x11, name: "IRP_MJ_LOCK_CONTROL", state: Dispatch::Scaffold,
        why: "FsRtlProcessFileLock; NT byte-range locks" },
    Major { code: 0x12, name: "IRP_MJ_CLEANUP", state: Dispatch::Scaffold,
        why: "release per-handle state; delete-on-close happens here" },
    Major { code: 0x14, name: "IRP_MJ_QUERY_SECURITY", state: Dispatch::Scaffold,
        why: "synthesise a DACL from i_mode, i_uid and i_gid" },
    Major { code: 0x15, name: "IRP_MJ_SET_SECURITY", state: Dispatch::Scaffold,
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

    /// The honesty check: the documented state must match the table.
    #[test]
    fn nothing_claims_to_be_implemented_that_is_not() {
        assert_eq!(
            implemented_count(),
            0,
            "if a handler is implemented, update this test and the crate docs together"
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
    /// This is the honesty mechanism doing its job: the two majors whose handlers exist are
    /// `Delegating`, nothing is `Implemented` because no request can yet succeed -- every handler
    /// needs the context `IRP_MJ_CREATE` would set -- and the volume major, previously recorded as
    /// `Delegated` to the I/O manager, is now one of the two.
    #[test]
    fn the_states_match_what_the_driver_installs() {
        let count = |state: Dispatch| MAJORS.iter().filter(|m| m.state == state).count();
        assert_eq!(count(Dispatch::Delegating), 3, "create, query-information, query-volume");
        assert_eq!(count(Dispatch::Implemented), 0, "nothing is reachable: there is no create path");
        assert_eq!(count(Dispatch::Delegated), 0, "the volume major is no longer delegated");
        // The states partition the table, so a new entry cannot be added without landing in one.
        assert_eq!(
            count(Dispatch::Scaffold)
                + count(Dispatch::Delegating)
                + count(Dispatch::Implemented)
                + count(Dispatch::Delegated),
            MAJORS.len()
        );
        // And the majors the handlers are installed for are the ones the table names.
        for code in [IRP_MJ_CREATE, IRP_MJ_QUERY_INFORMATION, IRP_MJ_QUERY_VOLUME_INFORMATION] {
            let entry = lookup(code).expect("the major is in the table");
            assert_eq!(entry.state, Dispatch::Delegating, "{}", entry.name);
        }
    }

}
