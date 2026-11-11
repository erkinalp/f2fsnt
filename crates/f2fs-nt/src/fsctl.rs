//! The file-system control codes this driver answers, and what it does with each.
//!
//! `winioctl.h` defines every FSCTL through one macro --
//! `CTL_CODE(FILE_DEVICE_FILE_SYSTEM, function, method, access)` -- so the numbers here are *derived*
//! from the definitions rather than transcribed.  A table of hex constants is one typo away from a
//! driver that silently answers a different request, which is the class of bug this file exists to
//! make impossible.
//!
//! The set is deliberately small and the refusals are deliberate too:
//!
//! * `FSCTL_IS_VOLUME_DIRTY` / `FSCTL_MARK_VOLUME_DIRTY` pair with the boot-time repair: what a
//!   check needs to know is whether the last checkpoint said "cleanly unmounted".
//! * `FSCTL_GET_VOLUME_BITMAP` and `FSCTL_MOVE_FILE` are the defragmenter's tools.  A bitmap served at
//!   *segment* granularity is the truth on a log-structured volume and tells a defragmenter there is
//!   nothing to compact; a move, on the other hand, is a rewrite that consumes free segments before
//!   releasing the old ones and adds flash wear, so it is declined by name.
//! * Unknown codes get `STATUS_INVALID_DEVICE_REQUEST`, which is what NT returns for a control the
//!   filesystem does not recognise -- distinct from a recognised one it will not perform.

/// `FILE_DEVICE_FILE_SYSTEM`.
pub const FILE_DEVICE_FILE_SYSTEM: u32 = 0x0009;
/// `METHOD_BUFFERED`.
pub const METHOD_BUFFERED: u32 = 0;
/// `METHOD_NEITHER`.
pub const METHOD_NEITHER: u32 = 3;
/// `FILE_ANY_ACCESS`.
pub const FILE_ANY_ACCESS: u32 = 0;
/// `FILE_WRITE_DATA`, the access bit `FSCTL_FILE_LEVEL_TRIM` requires.
pub const FILE_WRITE_DATA: u32 = 0x0002;

/// `CTL_CODE`, exactly as `winioctl.h` expands it.
#[must_use]
pub const fn ctl_code(device: u32, function: u32, method: u32, access: u32) -> u32 {
    (device << 16) | (access << 14) | (function << 2) | method
}

/// `FSCTL_MARK_VOLUME_DIRTY`.
pub const FSCTL_MARK_VOLUME_DIRTY: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 12, METHOD_BUFFERED, FILE_ANY_ACCESS);
/// `FSCTL_IS_VOLUME_DIRTY`.
pub const FSCTL_IS_VOLUME_DIRTY: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 30, METHOD_BUFFERED, FILE_ANY_ACCESS);
/// `FSCTL_GET_VOLUME_BITMAP`.
pub const FSCTL_GET_VOLUME_BITMAP: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 27, METHOD_NEITHER, FILE_ANY_ACCESS);
/// `FSCTL_MOVE_FILE`.
pub const FSCTL_MOVE_FILE: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 29, METHOD_BUFFERED, FILE_ANY_ACCESS);

/// `FSCTL_FILE_LEVEL_TRIM`: Windows' **Retrim**, the code `defrag.exe /L` and the Optimize button
/// send.  Function 130, `METHOD_BUFFERED`, `FILE_WRITE_DATA`.
///
/// On NTFS it trims the ranges named in a `FILE_LEVEL_TRIM` input.  On a log-structured volume the
/// useful unit is the **segment**, not a file range: discard only pays once a whole segment is free,
/// so the driver answers this by compacting (bounded) and then handing the freed segments to the
/// device.  The input ranges are deliberately ignored rather than misread as file offsets.
pub const FSCTL_FILE_LEVEL_TRIM: u32 =
    ctl_code(FILE_DEVICE_FILE_SYSTEM, 130, METHOD_BUFFERED, FILE_WRITE_DATA);

/// `VOLUME_IS_DIRTY`, the flag `FSCTL_IS_VOLUME_DIRTY` reports.
/// `FSCTL_LOCK_VOLUME`: the caller wants exclusive use of the volume -- the setup's boot-code step takes it
/// before it writes a boot sector, and a file system that refuses it fails that step (measured:
/// `STATUS_INVALID_DEVICE_REQUEST` = `0xc0000010` from the install's next stage).
pub const FSCTL_LOCK_VOLUME: u32 = ctl_code(FILE_DEVICE_FILE_SYSTEM, 6, METHOD_BUFFERED, FILE_ANY_ACCESS);

/// `FSCTL_UNLOCK_VOLUME`: the other half of the lock.
pub const FSCTL_UNLOCK_VOLUME: u32 = ctl_code(FILE_DEVICE_FILE_SYSTEM, 7, METHOD_BUFFERED, FILE_ANY_ACCESS);

/// `FSCTL_DISMOUNT_VOLUME`: the caller wants the volume taken out of service.
pub const FSCTL_DISMOUNT_VOLUME: u32 = ctl_code(FILE_DEVICE_FILE_SYSTEM, 8, METHOD_BUFFERED, FILE_ANY_ACCESS);

/// The flag `FSCTL_IS_VOLUME_DIRTY` reports in its output.
pub const VOLUME_IS_DIRTY: u32 = 0x0000_0001;

/// What the driver does with a control code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Report whether the last checkpoint was cleanly unmounted.
    IsVolumeDirty,
    /// Record that the volume must be repaired before it is trusted.
    MarkVolumeDirty,
    /// **Retrim**: compact a bounded number of segments, free them, and hand them to the device.
    FileLevelTrim,
    /// Serve the volume bitmap at segment granularity (`FSCTL_GET_VOLUME_BITMAP`).
    GetVolumeBitmap,
    /// A recognised control this filesystem does not perform: `STATUS_NOT_SUPPORTED`.
    Recognised,
    /// Take the volume's lock: it succeeds, because this driver serialises every request through its own gate and
    /// the caller only asks for a promise that nothing else writes while it does.
    LockVolume,
    /// Release the lock.
    UnlockVolume,
    /// Take the volume out of service; the next request that would write is refused by the mount layer.
    DismountVolume,
    /// Not one of ours: `STATUS_INVALID_DEVICE_REQUEST`.
    Unknown,
}

/// Classifies a control code.
#[must_use]
pub fn classify(code: u32) -> Answer {
    if code == FSCTL_IS_VOLUME_DIRTY {
        Answer::IsVolumeDirty
    } else if code == FSCTL_MARK_VOLUME_DIRTY {
        Answer::MarkVolumeDirty
    } else if code == FSCTL_LOCK_VOLUME {
        Answer::LockVolume
    } else if code == FSCTL_UNLOCK_VOLUME {
        Answer::UnlockVolume
    } else if code == FSCTL_DISMOUNT_VOLUME {
        Answer::DismountVolume
    } else if code == FSCTL_FILE_LEVEL_TRIM {
        Answer::FileLevelTrim
    } else if code == FSCTL_GET_VOLUME_BITMAP {
        Answer::GetVolumeBitmap
    } else if code == FSCTL_MOVE_FILE {
        Answer::Recognised
    } else {
        Answer::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The derived values must equal the ones `winioctl.h` produces from the same macro, because a
    /// mismatch here is an FSCTL silently routed somewhere else.  These four numbers are what
    /// `CTL_CODE` yields for `FILE_DEVICE_FILE_SYSTEM` with `FILE_ANY_ACCESS`.
    #[test]
    fn ctl_code_matches_the_macro() {
        assert_eq!(FSCTL_MARK_VOLUME_DIRTY, 0x0009_0030);
        assert_eq!(FSCTL_IS_VOLUME_DIRTY, 0x0009_0078);
        assert_eq!(FSCTL_GET_VOLUME_BITMAP, 0x0009_006f);
        assert_eq!(FSCTL_MOVE_FILE, 0x0009_0074);
        assert_eq!(FSCTL_LOCK_VOLUME, 0x0009_0018);
        assert_eq!(FSCTL_UNLOCK_VOLUME, 0x0009_001c);
        assert_eq!(FSCTL_DISMOUNT_VOLUME, 0x0009_0020);
        // Retrim: function 130 with `FILE_WRITE_DATA`, so the access bits are not zero.
        assert_eq!(FSCTL_FILE_LEVEL_TRIM, 0x0009_8208);
    }

    #[test]
    fn classification_separates_refusal_from_ignorance() {
        assert_eq!(classify(FSCTL_IS_VOLUME_DIRTY), Answer::IsVolumeDirty);
        assert_eq!(classify(FSCTL_MARK_VOLUME_DIRTY), Answer::MarkVolumeDirty);
        assert_eq!(classify(FSCTL_MOVE_FILE), Answer::Recognised);
        assert_eq!(classify(FSCTL_LOCK_VOLUME), Answer::LockVolume);
        assert_eq!(classify(FSCTL_UNLOCK_VOLUME), Answer::UnlockVolume);
        assert_eq!(classify(FSCTL_DISMOUNT_VOLUME), Answer::DismountVolume);
        assert_eq!(classify(FSCTL_GET_VOLUME_BITMAP), Answer::GetVolumeBitmap);
        assert_eq!(classify(FSCTL_FILE_LEVEL_TRIM), Answer::FileLevelTrim);
        // Retrim is a write, so the same function number with `FILE_ANY_ACCESS` is a different code.
        assert_eq!(
            classify(ctl_code(FILE_DEVICE_FILE_SYSTEM, 130, METHOD_BUFFERED, FILE_ANY_ACCESS)),
            Answer::Unknown
        );
        // A near miss must not be treated as a hit: one bit in the function number.
        assert_eq!(classify(FSCTL_IS_VOLUME_DIRTY + 4), Answer::Unknown);
        assert_eq!(classify(0), Answer::Unknown);
    }
}
