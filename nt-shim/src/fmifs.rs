// SPDX-License-Identifier: GPL-2.0-only
//! The `fmifs` provider contract: the command enum, the callback, and the `ActionInfo` shapes.
//!
//! Every type here is a transcription of a source file that was read, and each one names the file
//! and line it came from.  The source tree is a ReactOS checkout at `/var/tmp/reactos`; paths below
//! are relative to it.  Where ReactOS and the Win32 headers disagree the disagreement is written
//! down rather than smoothed over, because it decides which shape a caller will use.
//!
//! # The two shapes of "the same" entry point
//!
//! `fmifs.h` declares two different things and they are easy to conflate:
//!
//! * **`fmifs.dll`'s own exports** — `Chkdsk`, `ChkdskEx`, `Format`, `FormatEx`, taking `PWCHAR`
//!   strings (`sdk/include/reactos/libs/fmifs/fmifs.h:109-168`).  This is what `chkdsk.exe` and
//!   `format.com` call.
//! * **the functions a provider DLL (`u*.dll`, the font of `uf2fs.dll`) provides** — reached through
//!   `GetProcAddress` and called with `PUNICODE_STRING`s and an extra `ExitStatus`/`ClusterSize`
//!   (`fmifs.h:216-240`, "Functions provided by u*.dll"), and *used* by `fmifs.dll` itself at
//!   `dll/win32/fmifs/chkdsk.c:74-84` and `dll/win32/fmifs/format.c:120-126`.  The names looked up
//!   are `"Chkdsk"` and `"Format"` (`dll/win32/fmifs/init.c:51,54`).
//!
//! The two disagree in argument 1 (`PWCHAR` vs `PUNICODE_STRING`) and in the tail of the list, so a
//! DLL can honour one of them or the other, not both under one name.  This crate exports both shapes
//! under different names; `lib.rs` says which set carries the plain names and why, and `README.md`
//! carries the measured argument.

use core::ffi::c_void;

/// `BOOLEAN` — `typedef BYTE BOOLEAN;` with `BYTE` an `unsigned char`, so **one byte**.
///
/// Source: `/usr/i686-w64-mingw32/include/winnt.h:637` (`typedef BYTE BOOLEAN;`), which is the header
/// the host program is compiled against.  The callback's return type and some parameters are this,
/// not `BOOL` (a 4-byte `int`) — mixing the two would silently corrupt every argument after it.
pub type Boolean = u8;

/// `ULONG`/`DWORD`: 32 bits on every Windows ABI this crate builds for.
pub type Ulong = u32;

/// `PCHAR`: a pointer to `char`, i.e. the byte string in [`TextOutput`].
pub type Pchar = *mut i8;

/// `PWCHAR`: a pointer to UTF-16.
pub type Pwchar = *mut u16;

/// `CALLBACKCOMMAND` — **all seventeen members, in declaration order, because the numbers are the
/// ABI**, not the names.
///
/// Source: `sdk/include/reactos/libs/fmifs/fmifs.h:81-100`.  Transcribed in order so the discriminants
/// are the header's: `PROGRESS`=0, `DONEWITHSTRUCTURE`=1, `UNKNOWN2`..`UNKNOWN5`=2..5,
/// `INSUFFICIENTRIGHTS`=6, `FSNOTSUPPORTED`=7, `VOLUMEINUSE`=8, `UNKNOWN9`=9, `UNKNOWNA`=10,
/// `DONE`=11, `UNKNOWNC`=12, `UNKNOWND`=13, `OUTPUT`=14, `STRUCTUREPROGRESS`=15,
/// `CLUSTERSIZETOOSMALL`=16.  `numeric_values_match_the_header` fails if this list is edited.
///
/// `#[repr(u32)]` rather than `#[repr(C)]`: a C enum's underlying type is `int` (4 bytes, measured by
/// the host's `_Static_assert`), every member here is non-negative, so the 32-bit pattern passed in a
/// stack slot is the same either way.
#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CallbackCommand {
    /// 0: the operation is `SubAction` percent done.
    Progress = 0,
    /// 1.
    DoneWithStructure = 1,
    /// 2: not used by this DLL, and its meaning is not defined by the header.
    Unknown2 = 2,
    /// 3.
    Unknown3 = 3,
    /// 4.
    Unknown4 = 4,
    /// 5.
    Unknown5 = 5,
    /// 6: the caller may not do this.  Never sent by this DLL: nothing here checks a right.
    InsufficientRights = 6,
    /// 7: the requested file system is not this one.
    FsNotSupported = 7,
    /// 8.
    VolumeInUse = 8,
    /// 9.
    Unknown9 = 9,
    /// 10.
    UnknownA = 10,
    /// 11: the operation finished; `SubAction` is the exit status, `ActionInfo` a `BOOLEAN*`.
    Done = 11,
    /// 12.
    UnknownC = 12,
    /// 13.
    UnknownD = 13,
    /// 14: `ActionInfo` is a [`TextOutput`].
    Output = 14,
    /// 15.
    StructureProgress = 15,
    /// 16: the requested cluster size cannot be used.
    ClusterSizeTooSmall = 16,
}

impl CallbackCommand {
    /// The header's name for this value, for the transcript.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Progress => "PROGRESS",
            Self::DoneWithStructure => "DONEWITHSTRUCTURE",
            Self::Unknown2 => "UNKNOWN2",
            Self::Unknown3 => "UNKNOWN3",
            Self::Unknown4 => "UNKNOWN4",
            Self::Unknown5 => "UNKNOWN5",
            Self::InsufficientRights => "INSUFFICIENTRIGHTS",
            Self::FsNotSupported => "FSNOTSUPPORTED",
            Self::VolumeInUse => "VOLUMEINUSE",
            Self::Unknown9 => "UNKNOWN9",
            Self::UnknownA => "UNKNOWNA",
            Self::Done => "DONE",
            Self::UnknownC => "UNKNOWNC",
            Self::UnknownD => "UNKNOWND",
            Self::Output => "OUTPUT",
            Self::StructureProgress => "STRUCTUREPROGRESS",
            Self::ClusterSizeTooSmall => "CLUSTERSIZETOOSMALL",
        }
    }
}

/// `PFMIFSCALLBACK` (`fmifs.h:102-107`), including its `NTAPI` — stdcall on i386, which is
/// `extern "system"` in Rust.
///
/// The `BOOLEAN` return is treated as "continue?": `FALSE` from any message stops the operation and
/// makes it report failure.  The header types the return but does not document its meaning; the
/// "continue?" reading is **inferred** and is stated as such in `README.md`.  It is at least
/// falsifiable, twice: `fmifs-host -x` returns `FALSE` on the first message (nothing is written), and
/// `fmifs-host -xN` returns `FALSE` on the Nth, i.e. after the work has started — and the call still
/// answers failure rather than success (`format_cmd.rs`/`chkdsk_cmd.rs` test `stopped()` at the end for
/// exactly that case, because a stop that arrives late cannot undo the work but must not be called a
/// success).
pub type PfmifsCallback =
    unsafe extern "system" fn(CallbackCommand, Ulong, *mut c_void) -> Boolean;

/// `TEXTOUTPUT` — the `ActionInfo` of [`CallbackCommand::Output`].
///
/// Source: `sdk/include/reactos/libs/fmifs/fmifs.h:30-34`:
///
/// ```text
/// typedef struct
/// {
///     ULONG Lines;
///     PCHAR Output;
/// } TEXTOUTPUT, *PTEXTOUTPUT;
/// ```
///
/// The header gives the field types and no more.  The convention this DLL uses — one message per
/// callback, `Lines` = 1, `Output` a NUL-terminated ASCII string valid for the duration of the call —
/// is **ours, not the header's**, and is what the host prints.  It allocates nothing that outlives
/// the call, so no ownership crosses the boundary.
#[repr(C)]
#[derive(Debug)]
pub struct TextOutput {
    /// Number of lines in [`TextOutput::output`].  This DLL always sends 1.
    pub lines: Ulong,
    /// The text itself, NUL-terminated.
    pub output: Pchar,
}

/// `UNICODE_STRING` — the string type the *provider* shape of every entry point takes.
///
/// Source: `/usr/i686-w64-mingw32/include/winternl.h:37-41` (`{USHORT Length; USHORT
/// MaximumLength; PWSTR Buffer;}`), identical to ReactOS's `sdk/include/ndk/umtypes.h:143-148`.
/// `Length` is in **bytes**, not code units.
#[repr(C)]
#[derive(Debug)]
pub struct UnicodeString {
    /// Length in bytes, excluding any terminator.
    pub length: u16,
    /// Capacity in bytes.
    pub maximum_length: u16,
    /// The UTF-16 buffer.  Not necessarily NUL-terminated.
    pub buffer: *mut u16,
}

impl UnicodeString {
    /// The text, or `None` for a malformed string (odd `Length`, null buffer with a non-zero length).
    ///
    /// Deliberately not NUL-terminated-dependent: `Length` is authoritative, which is the whole point
    /// of the type.
    ///
    /// # Safety
    /// `self.buffer` must be null or point at `self.length / 2` readable UTF-16 units.  The length is
    /// the caller's promise; nothing here can check it.
    #[must_use]
    pub unsafe fn to_string_lossless(&self) -> Option<String> {
        if self.length == 0 {
            // An empty string needs no buffer, and callers do pass a null `Buffer` for one.
            return Some(String::new());
        }
        if !self.length.is_multiple_of(2) || self.buffer.is_null() {
            return None;
        }
        let units = (self.length / 2) as usize;
        let slice = core::slice::from_raw_parts(self.buffer, units);
        String::from_utf16(slice).ok()
    }
}

/// The `MEDIA_TYPE` a `PULIB_FORMAT` caller passes (`fmifs.h:238`) — a C enum, i.e. 4 bytes
/// (`sdk/include/psdk/winioctl.h:339-366`, `typedef enum _MEDIA_TYPE {...} MEDIA_TYPE;`).
///
/// This DLL does not act on it: an F2FS layout does not depend on the media type, and the reference
/// `mkfs.f2fs` has no such option.  It is reported through the callback so a caller can see it was
/// received rather than dropped on the floor.
pub type MediaType = u32;

/// Which media enumeration a caller's value came from.
///
/// The two are **different enums that overlap numerically** (`FMIFS_REMOVABLE`=11/`FMIFS_HARDDISK`=12
/// at `fmifs.h:65-66` against `RemovableMedia`/`FixedMedia`=11/12 at
/// `sdk/include/psdk/winioctl.h:349-350`), so naming an `MEDIA_TYPE` with the FMIFS table would be
/// right for two values out of twenty-six and would look right, which is worse than looking wrong.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MediaParam {
    /// `Format`/`FormatEx`'s `FMIFS_MEDIA_FLAG` (`fmifs.h:51-78`).
    FmifsFlag(u32),
    /// The provider shape's `MEDIA_TYPE` (`winioctl.h:339-366`).
    NtMediaType(u32),
}

impl MediaParam {
    /// How the transcript names it.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::FmifsFlag(flag) => {
                format!("FMIFS media flag {flag} ({})", media_flag_name(flag))
            }
            Self::NtMediaType(kind) => format!(
                "NT MEDIA_TYPE {kind} (winioctl.h:339-366); this provider does not act on it"
            ),
        }
    }
}

/// The F2FS device granularity, in bytes: `crates/f2fs-core/src/layout.rs:17` (`pub const BLK_SIZE:
/// usize = 4096`).  It is the only "cluster size" F2FS has.
pub const F2FS_BLOCK_SIZE: u32 = 4096;

/// What `FormatEx`'s `ClusterSize` does here.
///
/// `ClusterSize == 0` is the header's "default" (that is what `fmifs.dll` passes from `Format` —
/// `dll/win32/fmifs/format.c:27-33`), so it means "no request".  `4096` is the one value that is
/// already true, and is honoured.  Anything smaller cannot be represented — the format allocates in
/// 4 KiB blocks — so it is refused with [`CallbackCommand::ClusterSizeTooSmall`];
/// anything larger is a granularity F2FS does not have and is refused with
/// [`CallbackCommand::FsNotSupported`].  `docs/roadmap.md` §2: `mkfs.f2fs` has no cluster-size option;
/// the analogous knob is segments-per-section, which is not what this parameter names.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClusterSize {
    /// Proceed: the request is "default", or the granularity F2FS already has.
    Accept,
    /// Refuse: below one F2FS block.
    TooSmall,
    /// Refuse: a granularity F2FS does not have.
    Unsupported(u32),
}

/// Decides [`ClusterSize`] from a requested byte count.
#[must_use]
pub const fn cluster_size_decision(requested: u32) -> ClusterSize {
    match requested {
        0 | F2FS_BLOCK_SIZE => ClusterSize::Accept,
        r if r < F2FS_BLOCK_SIZE => ClusterSize::TooSmall,
        r => ClusterSize::Unsupported(r),
    }
}

/// Which named members [`CallbackCommand`]'s sibling `FMIFS_MEDIA_FLAG` has, for the transcript.
///
/// Source: `sdk/include/reactos/libs/fmifs/fmifs.h:51-78`, transcribed the same way (the enum is
/// indexed by value: `FMIFS_FLOPPY`=8, `FMIFS_REMOVABLE`=11, `FMIFS_HARDDISK`=12, everything else
/// `FMIFS_UNKNOWNn`).  Nothing here acts on the flag; F2FS's layout does not depend on it.
#[must_use]
pub const fn media_flag_name(flag: u32) -> &'static str {
    match flag {
        8 => "FMIFS_FLOPPY",
        11 => "FMIFS_REMOVABLE",
        12 => "FMIFS_HARDDISK",
        _ => "FMIFS_UNKNOWN",
    }
}

/// The callback, wrapped so a caller can pass `None` and so a `FALSE` return can stop everything.
///
/// Every message is emitted through here, and the "continue?" answer is honoured: once the callback
/// says stop, no further message is sent and [`Callback::stopped`] says so.
///
/// A **NULL callback is silence, not a veto**: `send` succeeds, `stopped` stays false, and the work
/// happens with nobody to tell.  (The first version of this made "no callback" indistinguishable from
/// "callback said stop", which made every NULL-callback call return immediately having done nothing —
/// caught by `a_null_callback_is_silence_not_a_veto`, which is why that test exists.)
pub struct Callback {
    f: Option<PfmifsCallback>,
    stopped: core::cell::Cell<bool>,
}

impl Callback {
    /// Wraps the function pointer a caller supplied.
    #[must_use]
    pub fn new(f: Option<PfmifsCallback>) -> Self {
        Self { f, stopped: core::cell::Cell::new(false) }
    }

    /// Whether the callback asked us to stop.  A missing callback is *not* a stop.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stopped.get()
    }

    /// Sends one message.  Returns whether the caller wants us to continue — `true` when there is no
    /// callback, because silence is not a veto.
    ///
    /// # Safety
    /// `info` must be null or point at whatever `command` promises for `ActionInfo`
    /// ([`TextOutput`] for `Output`, a `BOOLEAN` for `Done`), valid for the duration of the call.  The
    /// safe wrappers below ([`Callback::output`], [`Callback::progress`], [`Callback::done`]) build
    /// that structure themselves; this function exists for a caller that has one already.
    pub unsafe fn send(&self, command: CallbackCommand, sub_action: Ulong, info: *mut c_void) -> bool {
        if self.stopped.get() {
            return false;
        }
        let Some(f) = self.f else {
            return true;
        };
        // SAFETY: `f` is the caller's callback, which the entry point documented as a
        // `PFMIFSCALLBACK`; `info` is either null or a pointer to a structure that lives for the
        // duration of this call.
        let keep_going = unsafe { f(command, sub_action, info) } != 0;
        if !keep_going {
            self.stopped.set(true);
        }
        keep_going
    }

    /// Sends one [`CallbackCommand::Output`] line.
    ///
    /// Interior NULs are replaced rather than truncated: a message that is silently cut short is the
    /// kind of lie this crate exists to avoid.
    pub fn output(&self, message: &str) -> bool {
        let text = message.replace('\0', "'");
        let Ok(cstr) = std::ffi::CString::new(text) else {
            // SAFETY: null `ActionInfo` is allowed; there is no structure to read.
            return unsafe { self.send(CallbackCommand::Output, 1, core::ptr::null_mut()) };
        };
        let mut info = TextOutput { lines: 1, output: cstr.as_ptr().cast_mut().cast::<i8>() };
        // SAFETY: `info` lives until the end of this call and is exactly the `TEXTOUTPUT` the
        // `OUTPUT` command promises.
        unsafe {
            self.send(
                CallbackCommand::Output,
                1,
                (&mut info as *mut TextOutput).cast::<c_void>(),
            )
        }
    }

    /// Sends a [`CallbackCommand::Progress`] percentage.
    ///
    /// `ActionInfo` points at the percentage and `SubAction` repeats it.  The header defines no
    /// structure for `PROGRESS` (`fmifs.h:83`), so this was originally sent with a NULL `ActionInfo`
    /// and the percentage in `SubAction` alone -- and that **crashed the ReactOS setup**: its format
    /// callback reads `*(PULONG)Argument` unconditionally (`base/setup/libernt/libernt.c`, "Case A" of
    /// the F2FS install), so a NULL dereference took the installer down at the first progress message,
    /// before the formatter had written a byte.  Both fields now carry the value, which is what every
    /// observed caller reads.
    pub fn progress(&self, percent: u32) -> bool {
        let mut value: u32 = percent.min(100);
        // SAFETY: `value` lives until the end of this call; `PROGRESS` gives the pointer no documented
        // type, and the callers that read it take it as a ULONG percentage.
        unsafe {
            self.send(
                CallbackCommand::Progress,
                value,
                (&mut value as *mut u32).cast::<c_void>(),
            )
        }
    }

    /// Sends [`CallbackCommand::FsNotSupported`] — the requested file system is not F2FS.
    pub fn fs_not_supported(&self) -> bool {
        // `SubAction` carries the same "which file system" hint the header gives no field for; 0 and
        // NULL are the only honest values here.
        // SAFETY: null `ActionInfo`; the command promises none.
        unsafe { self.send(CallbackCommand::FsNotSupported, 0, core::ptr::null_mut()) }
    }

    /// Sends [`CallbackCommand::ClusterSizeTooSmall`].
    pub fn cluster_size_too_small(&self) -> bool {
        // `SubAction` = the smallest granularity that *would* work, in bytes, so the caller can
        // correct itself.  The header gives `CLUSTERSIZETOOSMALL` no `ActionInfo`, hence NULL.
        // SAFETY: null `ActionInfo`; the command promises none.
        unsafe { self.send(CallbackCommand::ClusterSizeTooSmall, F2FS_BLOCK_SIZE, core::ptr::null_mut()) }
    }

    /// Sends [`CallbackCommand::Done`], the message that carries the result.
    ///
    /// `SubAction` is the exit status and `ActionInfo` points at a `BOOLEAN` saying whether the
    /// operation succeeded — measured, not guessed: `fmifs.dll` reports its own provider calls that
    /// way (`dll/win32/fmifs/chkdsk.c:95`, `Callback(DONE, Status, &Success)`; and
    /// `dll/win32/fmifs/format.c:137`, `Callback(DONE, 0, &Success)`).
    pub fn done(&self, status: Ulong, success: bool) -> bool {
        let mut flag: Boolean = if success { 1 } else { 0 };
        // SAFETY: `flag` lives until the end of this call and is exactly the `BOOLEAN` the `DONE`
        // command promises (measured: chkdsk.c:95, format.c:137).
        unsafe { self.send(CallbackCommand::Done, status, (&mut flag as *mut Boolean).cast::<c_void>()) }
    }
}

/// Reads a NUL-terminated UTF-16 string with a hard bound, so a caller's missing terminator cannot
/// walk off the end of anything.
///
/// Returns `None` for a null pointer, a missing terminator within `LIMIT` units, or invalid UTF-16.
///
/// # Safety
/// `p` must be null or point at a readable NUL-terminated UTF-16 string.
pub unsafe fn read_wide_string(p: *const u16) -> Option<String> {
    /// Twice `MAX_PATH_LEN` (4096) — a bound, not a limit anybody should hit.
    const LIMIT: usize = 8192;
    unsafe { read_wide_string_bounded(p, LIMIT) }
}

/// [`read_wide_string`] with an explicit bound, so the "no terminator" path can be tested without
/// reading a byte past a buffer.
///
/// # Safety
/// `p` must be null or point at a readable NUL-terminated UTF-16 string, **or** at least `limit` units.
pub unsafe fn read_wide_string_bounded(p: *const u16, limit: usize) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < limit {
        if unsafe { *p.add(len) } == 0 {
            let slice = unsafe { core::slice::from_raw_parts(p, len) };
            return String::from_utf16(slice).ok();
        }
        len += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// One recorded message: command, `SubAction`, the `OUTPUT` text, the `DONE` success flag.
    type Message = (CallbackCommand, Ulong, Option<String>, Option<u8>);

    thread_local! {
        /// What the recording callback saw, per test thread.
        static SEEN: RefCell<Vec<Message>> = const { RefCell::new(Vec::new()) };
    }

    static STOP_AFTER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    /// A real `PFMIFSCALLBACK`: records command, sub-action, the `OUTPUT` text and the `DONE` flag,
    /// and returns `FALSE` once `STOP_AFTER` messages have been seen (0 = never stop).
    unsafe extern "system" fn recording(
        command: CallbackCommand,
        sub_action: Ulong,
        info: *mut c_void,
    ) -> Boolean {
        let text = if command == CallbackCommand::Output && !info.is_null() {
            let out = unsafe { &*(info.cast::<TextOutput>()) };
            if out.output.is_null() {
                None
            } else {
                Some(unsafe { std::ffi::CStr::from_ptr(out.output) }.to_string_lossy().into_owned())
            }
        } else {
            None
        };
        let flag = if command == CallbackCommand::Done && !info.is_null() {
            Some(unsafe { *(info.cast::<Boolean>()) })
        } else {
            None
        };
        SEEN.with(|s| s.borrow_mut().push((command, sub_action, text, flag)));
        let seen = SEEN.with(|s| s.borrow().len());
        let limit = STOP_AFTER.load(core::sync::atomic::Ordering::Relaxed);
        u8::from(limit == 0 || seen < limit)
    }

    fn reset(limit: usize) {
        SEEN.with(|s| s.borrow_mut().clear());
        STOP_AFTER.store(limit, core::sync::atomic::Ordering::Relaxed);
    }

    /// Silence is not a veto: with no callback the work must still happen, which means `send` reports
    /// "continue" and `stopped` stays false.
    #[test]
    fn a_null_callback_is_silence_not_a_veto() {
        let cb = Callback::new(None);
        assert!(!cb.stopped());
        assert!(cb.output("nobody is listening"));
        assert!(cb.progress(50));
        assert!(cb.done(0, true));
        assert!(!cb.stopped(), "a missing callback must never look like a stop");
    }

    /// The callback's `BOOLEAN` return is honoured as "continue?" and nothing is sent after a `FALSE`.
    #[test]
    fn a_callback_that_returns_false_stops_the_operation() {
        reset(2);
        let cb = Callback::new(Some(recording));
        assert!(cb.output("first"), "the callback said continue");
        // The second message **is delivered** — the veto comes back with it, so `send` reports
        // "do not continue" even though the text arrived.
        assert!(!cb.output("second"), "the callback asked us to stop with that message");
        assert!(cb.stopped(), "the second message asked us to stop");
        assert!(!cb.output("third"), "nothing may be sent after the veto");
        assert!(!cb.done(0, true), "not even DONE");
        let count = SEEN.with(|s| s.borrow().len());
        assert_eq!(count, 2, "exactly the two messages the callback accepted");
        reset(0);
    }

    /// The `ActionInfo` really is the structure the header names: `OUTPUT` carries `TEXTOUTPUT` with
    /// the text and `Lines`=1, `DONE` carries a `BOOLEAN *`.
    #[test]
    fn messages_carry_the_text_and_the_result_through_actioninfo() {
        reset(0);
        let cb = Callback::new(Some(recording));
        assert!(cb.output("hello from the DLL"));
        assert!(cb.progress(42));
        assert!(cb.done(1, false));
        SEEN.with(|s| {
            let seen = s.borrow();
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[0].0, CallbackCommand::Output);
            assert_eq!(seen[0].2.as_deref(), Some("hello from the DLL"));
            assert_eq!(seen[1].0, CallbackCommand::Progress);
            assert_eq!(seen[1].1, 42);
            assert_eq!(seen[1].2, None, "PROGRESS carries no ActionInfo");
            assert_eq!(seen[2].0, CallbackCommand::Done);
            assert_eq!(seen[2].1, 1, "SubAction is the status");
            assert_eq!(seen[2].3, Some(0), "ActionInfo points at the BOOLEAN success flag");
        });
        reset(0);
    }

    /// A message containing a NUL is sent whole (the NUL replaced), not silently truncated at it: a
    /// short message is a lie the reader cannot detect.
    #[test]
    fn an_interior_nul_does_not_truncate_a_message() {
        reset(0);
        let cb = Callback::new(Some(recording));
        assert!(cb.output("before\0after"));
        SEEN.with(|s| {
            let seen = s.borrow();
            assert_eq!(seen[0].2.as_deref(), Some("before'after"));
        });
        reset(0);
    }

    /// The numbers are the ABI.  If anyone reorders the enum, or "tidies" it by dropping the
    /// `UNKNOWNn` members, this fails — and it is the only thing standing between a refactor and a
    /// callback that receives `OUTPUT` where it expected `DONE`.
    #[test]
    fn numeric_values_match_the_header() {
        // fmifs.h:81-100, read member by member.
        let expected = [
            (CallbackCommand::Progress, 0),
            (CallbackCommand::DoneWithStructure, 1),
            (CallbackCommand::Unknown2, 2),
            (CallbackCommand::Unknown3, 3),
            (CallbackCommand::Unknown4, 4),
            (CallbackCommand::Unknown5, 5),
            (CallbackCommand::InsufficientRights, 6),
            (CallbackCommand::FsNotSupported, 7),
            (CallbackCommand::VolumeInUse, 8),
            (CallbackCommand::Unknown9, 9),
            (CallbackCommand::UnknownA, 10),
            (CallbackCommand::Done, 11),
            (CallbackCommand::UnknownC, 12),
            (CallbackCommand::UnknownD, 13),
            (CallbackCommand::Output, 14),
            (CallbackCommand::StructureProgress, 15),
            (CallbackCommand::ClusterSizeTooSmall, 16),
        ];
        for (command, value) in expected {
            assert_eq!(command as u32, value, "{} must be {value}", command.name());
        }
        assert_eq!(size_of::<CallbackCommand>(), 4, "a C enum is int-sized");
        assert_eq!(CallbackCommand::Done.name(), "DONE");
        assert_eq!(CallbackCommand::Output.name(), "OUTPUT");
        assert_eq!(CallbackCommand::ClusterSizeTooSmall.name(), "CLUSTERSIZETOOSMALL");
    }

    /// The host's `sizeof` assertions and these must agree, or one side of the boundary is reading
    /// the other's memory wrongly and every value would still "work" until the layout changed.
    #[test]
    fn structures_are_pointer_sized_pairs() {
        // `ULONG Lines; PCHAR Output;` — the pointer follows the u32 at the pointer's own alignment,
        // so 4 on i386 and 8 on this 64-bit host.  The i386 numbers are pinned by the host program's
        // `_Static_assert`s, which are compiled for the architecture the DLL is (winnt.h:637 and
        // fmifs.h:30-34); the rule is pinned here, where it can also run.
        let pointer = size_of::<Pchar>();
        let at = if pointer == 4 { 4 } else { 8 };
        use core::mem::offset_of;
        assert_eq!(offset_of!(TextOutput, output), at, "ULONG then PCHAR");
        assert_eq!(offset_of!(TextOutput, lines), 0);
        assert_eq!(size_of::<TextOutput>(), at + pointer);
        // `USHORT Length; USHORT MaximumLength; PWSTR Buffer;` — two u16s then a pointer.
        assert_eq!(offset_of!(UnicodeString, length), 0);
        assert_eq!(offset_of!(UnicodeString, maximum_length), 2);
        assert_eq!(offset_of!(UnicodeString, buffer), at);
        assert_eq!(size_of::<UnicodeString>(), at + pointer);
        assert_eq!(size_of::<Boolean>(), 1, "BOOLEAN is a byte, not an int");
    }

    /// F2FS has exactly one granularity.  The three arms are the whole policy, and each one is
    /// reachable — a test that only exercised `Accept` would not show the refusals exist.
    #[test]
    fn the_cluster_size_policy_refuses_what_it_cannot_honour() {
        assert_eq!(cluster_size_decision(0), ClusterSize::Accept);
        assert_eq!(cluster_size_decision(4096), ClusterSize::Accept);
        assert_eq!(cluster_size_decision(512), ClusterSize::TooSmall);
        assert_eq!(cluster_size_decision(1), ClusterSize::TooSmall);
        assert_eq!(cluster_size_decision(4095), ClusterSize::TooSmall);
        assert_eq!(cluster_size_decision(8192), ClusterSize::Unsupported(8192));
        assert_eq!(cluster_size_decision(65536), ClusterSize::Unsupported(65536));
        assert_eq!(F2FS_BLOCK_SIZE, 4096);
    }

    /// The two media enumerations overlap numerically, so the description must depend on which one
    /// the value came from — a single table would be right for 11 and 12 and wrong for the rest.
    #[test]
    fn the_two_media_enumerations_are_not_conflated() {
        assert_eq!(
            MediaParam::FmifsFlag(12).describe(),
            "FMIFS media flag 12 (FMIFS_HARDDISK)"
        );
        assert_eq!(
            MediaParam::NtMediaType(2).describe(),
            "NT MEDIA_TYPE 2 (winioctl.h:339-366); this provider does not act on it"
        );
        assert_ne!(
            MediaParam::FmifsFlag(11).describe(),
            MediaParam::NtMediaType(11).describe(),
            "the same number from the two enumerations must not be described identically"
        );
    }

    #[test]
    fn the_media_flag_names_are_the_headers_values() {
        assert_eq!(media_flag_name(8), "FMIFS_FLOPPY");
        assert_eq!(media_flag_name(11), "FMIFS_REMOVABLE");
        assert_eq!(media_flag_name(12), "FMIFS_HARDDISK");
        assert_eq!(media_flag_name(0), "FMIFS_UNKNOWN");
        assert_eq!(media_flag_name(23), "FMIFS_UNKNOWN");
    }

    /// A wide string with no terminator, or invalid UTF-16, must be refused rather than read past.
    #[test]
    fn reading_a_wide_string_is_bounded_and_fallible() {
        let mut buffer: Vec<u16> = "F2FS".encode_utf16().collect();
        buffer.push(0);
        let text = unsafe { read_wide_string(buffer.as_ptr()) };
        assert_eq!(text.as_deref(), Some("F2FS"));

        assert_eq!(unsafe { read_wide_string(core::ptr::null()) }, None);

        // An unpaired surrogate is not a string.
        let lone = [0xD800u16, 0];
        assert_eq!(unsafe { read_wide_string(lone.as_ptr()) }, None);

        // No terminator within the bound: `None`, not an unbounded walk.  The bound is a parameter
        // precisely so this can be tested without reading past the buffer.
        let unterminated = [b'x' as u16; 8];
        assert_eq!(unsafe { read_wide_string_bounded(unterminated.as_ptr(), 8) }, None);
        // A terminator exactly at the bound is found.
        let mut at_bound = vec![b'y' as u16; 4];
        at_bound.push(0);
        assert_eq!(
            unsafe { read_wide_string_bounded(at_bound.as_ptr(), 5) }.as_deref(),
            Some("yyyy")
        );
    }

    /// `Length` is in bytes and an odd one is malformed; the buffer is not consulted for a terminator.
    #[test]
    fn a_unicode_string_is_read_through_its_length() {
        let mut buffer: Vec<u16> = "\\??\\C:".encode_utf16().collect();
        buffer.push(0);
        let us = UnicodeString {
            length: ((buffer.len() - 1) * 2) as u16,
            maximum_length: (buffer.len() * 2) as u16,
            buffer: buffer.as_mut_ptr(),
        };
        assert_eq!(unsafe { us.to_string_lossless() }.as_deref(), Some("\\??\\C:"));

        let odd = UnicodeString { length: 3, maximum_length: 4, buffer: buffer.as_mut_ptr() };
        assert_eq!(unsafe { odd.to_string_lossless() }, None);
        let null = UnicodeString { length: 2, maximum_length: 2, buffer: core::ptr::null_mut() };
        assert_eq!(unsafe { null.to_string_lossless() }, None);
        let empty = UnicodeString { length: 0, maximum_length: 0, buffer: core::ptr::null_mut() };
        assert_eq!(unsafe { empty.to_string_lossless() }.as_deref(), Some(""));
    }
}
