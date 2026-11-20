// SPDX-License-Identifier: GPL-2.0-only
//! What a handler *does* to a mounted volume: resolve a name, and carry out a create.
//!
//! This is the layer the IRP glue delegates to, and it is deliberately free of IRPs so that it can
//! be run and tested on any host.  A handler's job is to read a request out of an `IRP`; the
//! volume's job is here, and it is the part where being wrong writes a file the caller did not ask
//! for.
//!
//! The device is held as a raw object pointer rather than a borrowed reference, because a volume
//! outlives every request that reaches it: the driver owns the device for the volume's lifetime and
//! a handler only borrows it.  Each operation mounts afresh -- `f2fs-core`'s mount reads the
//! superblock and the checkpoint, so a driver would cache it, and this one deliberately does not:
//! a stale cache is a class of bug that has cost this project several rounds, and the note belongs
//! here rather than in a comment nobody reads.
//!
//! **Replace is not truncate for a directory.**  `FILE_SUPERSEDE` on a directory means "take this
//! name and make a new one", which for a non-empty directory cannot succeed, and the status a caller
//! expects is `STATUS_DIRECTORY_NOT_EMPTY` rather than a silent truncation of something neither a
//! file nor empty.

use alloc::boxed::Box;
use alloc::vec::Vec;
use alloc::format;
use alloc::string::String;
use core::fmt;

use f2fs_core::blockdev::BlockDevice;
use f2fs_core::fs::F2fs;
use f2fs_core::mutate::GcReport;
use f2fs_core::{Error, Writer};

use crate::context::VolumeContext;
use crate::create::{self, Presence, Step};
use crate::status;

/// A mounted volume.
pub struct Mount {
    /// The device, owned by the driver for the volume's lifetime.
    device: *mut (dyn BlockDevice + 'static),
    /// The volume's root inode, so a handler never has to look it up.
    pub root_ino: u32,
    /// The volume's UUID, as the superblock had it when this mount was made.  It is what
    /// `IRP_MN_VERIFY_VOLUME` compares against, because the question that request asks is "is the
    /// volume under this handle still the one I mounted?" -- a media change puts a different
    /// volume under the same device object, and every cached structure then belongs to neither.
    pub uuid: [u8; 16],
}

// SAFETY: the driver owns the device and keeps it alive for the volume's lifetime; every use goes
// through `&dyn BlockDevice`, whose methods take `&self`.  Stating the invariant is what makes the
// claim reviewable, as everywhere else in this crate.
unsafe impl Send for Mount {}
// SAFETY: as above -- shared access is what `BlockDevice` offers.
unsafe impl Sync for Mount {}

// The handle does **not** own the device -- the driver does, for the volume's lifetime -- so
// copying it is a copy of a borrowed pointer, and comparing two is comparing what they point at
// and which root they name.  Deriving these would have said the same thing; writing them says why.
impl Clone for Mount {
    fn clone(&self) -> Self {
        Self { device: self.device, root_ino: self.root_ino, uuid: self.uuid }
    }
}

impl Copy for Mount {}

impl PartialEq for Mount {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self.device, other.device)
            && self.root_ino == other.root_ino
            && self.uuid == other.uuid
    }
}

impl Eq for Mount {}

impl fmt::Debug for Mount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mount")
            .field("root_ino", &self.root_ino)
            .field("device", &(self.device as *const () as usize))
            .finish()
    }
}

impl Mount {
    /// Wraps a device the driver owns.
    ///
    /// # Safety
    /// `device` must stay valid for as long as the mount is used.
    #[must_use]
    pub unsafe fn new(device: *mut (dyn BlockDevice + 'static), root_ino: u32, uuid: [u8; 16]) -> Self {
        Self { device, root_ino, uuid }
    }

    /// The device, as a borrow.
    pub fn device_of(mount: &Self) -> &dyn BlockDevice {
        mount.device()
    }

    /// The device, as a borrow.
    fn device(&self) -> &dyn BlockDevice {
        // SAFETY: the constructor's contract, restated: the pointer is valid for this borrow.
        unsafe { &*self.device }
    }

    /// The device, with the mount's own lifetime.
    ///
    /// `Writer<'static>` needs a `&'static dyn BlockDevice`, and the mount already holds one -- its field is
    /// `*mut (dyn BlockDevice + 'static)` and the constructor's contract is that it stays valid as long as the
    /// mount does.  This is that contract, given a name.
    ///
    /// # Safety
    /// The mount must outlive the returned borrow.
    unsafe fn device_static(&self) -> &'static dyn BlockDevice {
        &*self.device
    }

    /// Mounts the volume, for the duration of one operation.
    fn open(&self) -> core::result::Result<F2fs<'_>, i32> {
        F2fs::mount(self.device()).map_err(map_error)
    }

    /// Mounts the volume with the device's `'static` lifetime, so the mount can be cached.
    ///
    /// # Safety
    /// As [`Mount::device_static`]: the device outlives the mount, and the mount outlives everything
    /// that borrows this view.
    unsafe fn open_static(&self) -> core::result::Result<F2fs<'static>, i32> {
        F2fs::mount(unsafe { self.device_static() }).map_err(map_error)
    }
}

/// The `NTSTATUS` a core error becomes, through the tested mapping.
#[must_use]
pub fn map_error(error: Error) -> i32 {
    crate::volume::ntstatus_for(&error)
}

/// How a name is compared, decided once per request.
///
/// NT spells the flag **positively** -- `SL_CASE_SENSITIVE` set means "exact" -- while
/// [`F2fs::lookup`] takes the negative (`case_insensitive`).  The inversion used to live at each
/// call site, which is how the create path came to fold unconditionally and the wildcard matcher
/// came to be exact: the two disagreed.  It now happens in [`CasePolicy::from_stack_flags`] and
/// nowhere else, and lookup, the create decision and the directory filter all take the same value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CasePolicy {
    case_insensitive: bool,
}

impl CasePolicy {
    /// Fold on a miss.  The default because the driver does **not** advertise
    /// `FILE_CASE_SENSITIVE_SEARCH`: the volume presents case-insensitive search, and most of
    /// `\WINDOWS` assumes it.
    pub const DEFAULT: Self = Self { case_insensitive: true };

    /// Exact bytes only, for a create that carried `SL_CASE_SENSITIVE`.
    pub const SENSITIVE: Self = Self { case_insensitive: false };

    /// The policy an `IRP_MJ_CREATE` asks for, from **either** carrier.
    ///
    /// NT has two ways to say "exact": `SL_CASE_SENSITIVE` in the stack location's `Flags`, and
    /// `FO_OPENED_CASE_SENSITIVE` on the file object.  They do not always travel together -- this
    /// kernel sets the file-object bit (`ntoskrnl/io/iomgr/file.c:1139`) and never touches the
    /// stack flag, while Windows sets `SL_CASE_SENSITIVE` on some paths -- so a driver that read
    /// only one would fold when the caller asked for exact.  Exact wins if either says so.
    #[must_use]
    pub const fn from_request(stack_flags: u8, file_object_case_sensitive: bool) -> Self {
        if stack_flags & crate::irp::SL_CASE_SENSITIVE != 0 || file_object_case_sensitive {
            Self::SENSITIVE
        } else {
            Self::DEFAULT
        }
    }

    /// [`Self::from_request`] with only the stack flag, for callers that have no file object.
    #[must_use]
    pub const fn from_stack_flags(flags: u8) -> Self {
        Self::from_request(flags, false)
    }

    /// The policy a handle recorded at create, for a later request on the same handle.
    #[must_use]
    pub const fn from_insensitive(case_insensitive: bool) -> Self {
        Self { case_insensitive }
    }

    /// Whether a miss folds, and whether a wildcard ignores ASCII case.
    #[must_use]
    pub const fn folds(self) -> bool {
        self.case_insensitive
    }
}

/// A path lookup under the request's case policy.
///
/// One function rather than an `if` at each call site, so `resolve`, `create` and the writer's
/// uncommitted view cannot answer under different policies for the same request.
///
/// # Errors
/// As [`F2fs::lookup_path`] / [`F2fs::lookup_path_ci`].
fn lookup_path_with(
    fs: &F2fs<'_>,
    path: &str,
    case: CasePolicy,
) -> core::result::Result<f2fs_core::fs::Inode, Error> {
    if case.folds() { fs.lookup_path_ci(path) } else { fs.lookup_path(path) }
}

/// What a path resolves to, and the inode when something is there.
///
/// A missing name is **not** an error here: it is one of the three states a create decision needs,
/// and turning it into a status would make `FILE_OPEN_IF` unable to tell "nothing there" from "the
/// volume is unreadable".
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] if the volume has no mount yet, and the mapped status for a
/// volume that cannot be read.
pub fn resolve(volume: &VolumeContext, path: &str) -> core::result::Result<(Presence, u32), i32> {
    resolve_with(volume, path, CasePolicy::DEFAULT)
}

/// [`resolve`] under an explicit case policy -- the create handler passes the request's.
///
/// # Errors
/// As [`resolve`].
pub fn resolve_with(
    volume: &VolumeContext,
    path: &str,
    case: CasePolicy,
) -> core::result::Result<(Presence, u32), i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();

    let Some(mount) = volume.mount.as_ref() else {
        warn_num("sec: no-mount", 0);
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    let fs = mount.open()?;
    match lookup_path_with(&fs, path, case) {
        Ok(inode) => Ok((
            if inode.is_dir() { Presence::Directory } else { Presence::File },
            inode.ino,
        )),
        // A name that is not there is a state, not a failure.
        Err(Error::NotFound) => Ok((Presence::Missing, 0)),
        Err(error) => Err(map_error(error)),
    }
}

/// The parent path and the last component of an F2FS path.
///
/// `"/a/b"` is `("/a", "b")`; `"/b"` and `"b"` are both `("/", "b")`.  The volume root has no last
/// component and no parent, which is why it returns `None`.
#[must_use]
pub fn split(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        // The root itself: nothing to create under a name.
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some(("/", &trimmed[1..])),
        Some(at) => Some((&trimmed[..at], &trimmed[at + 1..])),
        None => Some(("/", trimmed)),
    }
}

/// Resolves one path component written as a runtime 8.3 name to its long name.
///
/// The name is never on disk; it is derived from the parent's listing with
/// [`crate::shortname::assign`], so a caller that opens `LONGFI~1.TXT` is handed the real dentry
/// `longfilename.txt`.  Only a name containing `~` is considered, and only the **last** component:
/// intermediate directories must be opened by their long names, which is also how a short-name
/// path is resolved by NT.
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount, and the mapped status for an unreadable
/// volume; an unmatched or non-short name is `Ok(None)`.
pub fn resolve_short_name(
    volume: &VolumeContext,
    path: &str,
    case: CasePolicy,
) -> core::result::Result<Option<String>, i32> {
    let Some((parent, name)) = split(path) else {
        return Ok(None);
    };
    if !name.contains('~') {
        return Ok(None);
    }
    let _held = crate::gate::enter();
    let Some(mount) = volume.mount.as_ref() else {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    let fs = mount.open()?;
    let parent_inode = match lookup_path_with(&fs, parent, case) {
        Ok(inode) if inode.is_dir() => inode,
        Ok(_) => return Ok(None),
        Err(Error::NotFound) => return Ok(None),
        Err(error) => return Err(map_error(error)),
    };
    let mut names: Vec<(Vec<u8>, u32)> = Vec::new();
    fs.readdir(&parent_inode, |entry| {
        names.push((entry.name.clone(), entry.ino));
        Ok(())
    })
    .map_err(map_error)?;
    let entries: Vec<(&[u8], u32)> = names.iter().map(|(n, i)| (n.as_slice(), *i)).collect();
    let shorts = crate::shortname::assign(&entries);
    let wanted = name.to_ascii_uppercase();
    for (index, (entry_name, _)) in names.iter().enumerate() {
        let Some(units) = shorts[index] else {
            continue;
        };
        let length = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let short: String = units[..length].iter().map(|&u| char::from(u as u8)).collect();
        if short.eq_ignore_ascii_case(&wanted) {
            let long = String::from_utf8_lossy(entry_name);
            return Ok(Some(if parent == "/" {
                format!("/{long}")
            } else {
                format!("{parent}/{long}")
            }));
        }
    }
    Ok(None)
}

/// Whether a name matches an NT wildcard pattern.
///
/// `*` matches any run and `?` any single character.  The comparison follows the **same
/// [`CasePolicy`] as lookup**, and that is the point: the volume does not advertise
/// `FILE_CASE_SENSITIVE_SEARCH`, so a create without `SL_CASE_SENSITIVE` folds, and a filter that
/// did not fold would return fewer names than the caller can open -- `dir *.TXT` would miss
/// `readme.txt`.  The previous version was exact and justified itself by a flag this driver does
/// **not** set, so the two halves disagreed; the comment was wrong, not the volume.
///
/// Only ASCII is folded, for the same reason [`F2fs::lookup`] folds only ASCII: full Unicode
/// casefolding needs the volume's casefold table, and a volume that carries it is refused at mount
/// until that table exists.
///
/// The three legacy wildcard codes NT uses instead of the characters above are translated first:
/// `<` is `*`, `>` is `?` and `"` is `.`.  They are **not** an 8.3 curiosity that can be skipped --
/// an earlier version of this comment said they were, and called matching them literally a
/// deliberate gap.  Measured on ReactOS: its `find.c` rewrites *every* pattern into this form
/// (`*.*` becomes `*`, `*` before a dot becomes `<`, `?` becomes `>`, a dot becomes `"`), so a
/// `dir` arrives as `<` and matched nothing at all -- zero records, `STATUS_NO_SUCH_FILE`, while a
/// direct enumeration of the same directory was correct.  Translating them is what makes `dir` list
/// the volume.
#[must_use]
pub fn matches(pattern: &str, name: &str, case: CasePolicy) -> bool {
    let fold = |c: char| if case.folds() { c.to_ascii_lowercase() } else { c };
    // Iterative backtracking rather than recursion: a pattern of many `*`s against a long name is
    // a stack the caller controls, and this is a kernel-resident path.
    let pattern: Vec<char> = pattern
        .chars()
        .map(|c| {
            fold(match c {
                '<' => '*',
                '>' => '?',
                '"' => '.',
                other => other,
            })
        })
        .collect();
    let name: Vec<char> = name.chars().map(fold).collect();
    let (mut p, mut n) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((star_p, star_n)) = star {
            // Back up to the last `*` and let it swallow one more character.
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// What a directory enumeration produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listing {
    /// The status, which is `STATUS_SUCCESS` or the *warning* `STATUS_BUFFER_OVERFLOW` when the
    /// buffer filled with records still to come.
    pub status: i32,
    /// The byte count the caller is told was written.
    pub information: usize,
    /// Where the next enumeration on this handle resumes.
    pub next_cursor: u32,
}

/// Enumerates a directory into an NT directory-information buffer.
///
/// `from` is the handle's cursor: the entries before it are skipped, which is what makes a second
/// query on the same handle continue rather than restart.  `pattern` of `None` means "every entry",
/// which is what a caller resending a null file name gets here -- a real filesystem remembers the
/// previous pattern per handle, and that is noted rather than faked.
///
/// # Errors
/// `STATUS_NOT_A_DIRECTORY` for an inode that is not one, and the mapped status for a volume that
/// cannot be read.
pub fn read_directory(
    volume: &VolumeContext,
    ino: u32,
    from: u32,
    pattern: Option<&str>,
    buffer: &mut [u8],
    single: bool,
    case: CasePolicy,
) -> core::result::Result<Listing, i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();

    let Some(mount) = volume.mount.as_ref() else {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    let fs = mount.open()?;
    trace("rd: mounted");
    let directory = fs.inode(ino).map_err(map_error)?;
    trace("rd: inode");
    if !directory.is_dir() {
        // A directory query on something that is not a directory is the caller asking the wrong
        // question, and fastfat answers it the same way.
        return Err(status::STATUS_NOT_A_DIRECTORY);
    }
    // Collect the entries, keeping the walk simple: a callback that must stop early would have to
    // signal through an error, which is a worse interface than a list for a directory.
    let mut names: Vec<(Vec<u8>, u32)> = Vec::new();
    fs.readdir(&directory, |entry| {
        names.push((entry.name.clone(), entry.ino));
        Ok(())
    })
    .map_err(map_error)?;
    trace("rd: readdir");
    trace_num("rd: entries", names.len() as u32);

    // **Filter first, then index.**  `from` is a position in the sequence the caller has been shown, so
    // it has to count *matching* entries: advancing it by the number of records written while comparing
    // it against the number of entries iterated desynchronised the two as soon as the filter skipped
    // anything -- `dir D:\*.txt` returned seven records with a duplicate, because the first match sat at
    // entry 2 while the cursor said 1.
    // **Short names are assigned over the whole directory, not per record.**  Collisions are a
    // property of the set of names, and assigning them while placing records would make the name
    // a file gets depend on which record the buffer could fit.
    let shorts = {
        let entries: Vec<(&[u8], u32)> = names.iter().map(|(name, ino)| (name.as_slice(), *ino)).collect();
        crate::shortname::assign(&entries)
    };
    let mut matching: Vec<(usize, &Vec<u8>, u32)> = Vec::new();
    for (index, (name, entry_ino)) in names.iter().enumerate() {
        if let Some(pattern) = pattern {
            let text = String::from_utf16_lossy(&crate::dirquery::name_utf16(name));
            if !matches(pattern, &text, case) {
                continue;
            }
        }
        matching.push((index, name, *entry_ino));
    }
    let mut records = Vec::new();
    for (index, name, entry_ino) in matching.iter().skip(usize::try_from(from).unwrap_or(usize::MAX)) {
        let inode = fs.inode(*entry_ino).map_err(map_error)?;
        let short = shorts[*index].as_ref().map(|units| &units[..]);
        records.push(
            crate::info::BothDirInformation::from_inode(&inode, *entry_ino, name)
                .with_short_name(short),
        );
        // `ReturnSingleEntry` -- what `FindFirstFile` sets, and the caller gets one record and a chain
        // that terminates on it (`dirquery::place` zeroes the last offset).  Answering with the whole
        // directory anyway is not a wrong list, it is a protocol violation: ReactOS asserts
        // `DirInfo.FullDirInfo->NextEntryOffset == 0` and kills the caller, which is exactly what `dir`
        // did on this volume while a direct enumeration returned correct records.
        if single {
            break;
        }
    }
    trace("rd: placing");
    let placed = crate::dirquery::place(&records, buffer);
    trace("rd: placed");
    Ok(Listing {
        // **An empty candidate list is a status, not an overflow.**  `status_of` sees only how many records
        // were written, so it cannot tell "the buffer is too small" from "there is nothing left" -- but this
        // function can, because it holds the candidates.  Answering success with a zero byte count leaves
        // the caller asking forever, which is exactly what `dir D:\` did.
        //
        // The two empty cases are different answers, and the reference splits them on whether this is the
        // *initial* query (`fastfat/dirctrl.c:797-815`): nothing to return on the first call is
        // `STATUS_NO_SUCH_FILE` ("no such file"), and nothing after it is `STATUS_NO_MORE_FILES` ("the
        // enumeration ended").  One status collapsed into the other made `FindFirstFile("D:\*.nomatch")`
        // report `ERROR_NO_MORE_FILES` where Win32 wants `ERROR_FILE_NOT_FOUND` -- measured on the guest,
        // where the user-visible `dir` line was right and the error code was not.
        status: if records.is_empty() {
            if from == 0 {
                status::STATUS_NO_SUCH_FILE
            } else {
                status::STATUS_NO_MORE_FILES
            }
        } else {
            crate::dirquery::status_of(&placed)
        },
        information: placed.written,
        // The cursor advances by what was *written*, not by what was considered: a record that did
        // not fit is one the next call must return.
        next_cursor: from + placed.records as u32,
    })
}

/// `OWNER_SECURITY_INFORMATION`.
pub const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
/// `GROUP_SECURITY_INFORMATION`.
pub const GROUP_SECURITY_INFORMATION: u32 = 0x0000_0002;
/// `DACL_SECURITY_INFORMATION`.
pub const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

/// Renames an entry inside one directory to a name inside another.
///
/// **The target's directory is passed in, not re-derived from a path.**  The I/O manager resolves the
/// target's parent and hands the filesystem its file object
/// (`ntoskrnl/io/iomgr/iofunc.c:1101`), so the only thing left to interpret is the entry's own name.
/// Deriving it here was measured wrong on the guest: the name still carried the `\??\D:` device prefix,
/// this resolved `/??/D:/rw`, and every `MoveFileExW` failed with `STATUS_OBJECT_PATH_NOT_FOUND`.
pub fn rename(
    state: &mut crate::context::DeviceState,
    old_parent: u32,
    old_name: &[u8],
    new_parent: u32,
    new_name: &[u8],
    replace_if_exists: bool,
) -> core::result::Result<(), i32> {
    rename_with(
        state,
        old_parent,
        old_name,
        new_parent,
        new_name,
        replace_if_exists,
        CasePolicy::DEFAULT,
    )
}

/// [`rename`] under the handle's case policy, against the **stored** spellings.
///
/// Both the source and the replaced target are resolved to the bytes the volume stores before the
/// writer is asked to act: the writer's `rename`/`unlink` are exact, and a handle opened as `FOO`
/// on `foo` would otherwise try to rename a name that does not exist.  The entry's *new* name keeps
/// the caller's spelling, which is what NT means by preserving the case it was given.
///
/// A rename whose two names fold to the same stored entry (a case-only change) is a no-op rather
/// than an unlink-then-rename: the latter would delete the very dentry it is about to look for.
///
/// # Errors
/// As [`rename`].
pub fn rename_with(
    state: &mut crate::context::DeviceState,
    old_parent: u32,
    old_name: &[u8],
    new_parent: u32,
    new_name: &[u8],
    replace_if_exists: bool,
    case: CasePolicy,
) -> core::result::Result<(), i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    if new_name.is_empty() {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    // Stream syntax is not a name on this volume; see `path::contains_stream_separator`.
    if crate::path::contains_stream_separator(new_name) {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    // **Renaming a name onto itself is a no-op, and it has to be handled before the replace logic.**  The
    // target then *is* the source: with `ReplaceIfExists` clear it would look like a collision, and with it
    // set the unlink below would delete the very entry the rename is about to look for.
    if new_parent == old_parent && new_name == old_name {
        return Ok(());
    }
    if new_name.len() > f2fs_core::layout::F2FS_NAME_LEN {
        return Err(status::STATUS_NAME_TOO_LONG);
    }
    // The new parent must exist and must be a directory -- the same two checks `create` makes, read through
    // the session so a directory this session made counts.
    let parent_is_dir = with_view(state, |fs| {
        let parent = fs.inode(new_parent).map_err(map_error)?;
        Ok(parent.is_dir())
    })?;
    if !parent_is_dir {
        warn_num("rename: new-parent-not-dir", new_parent);
        return Err(status::STATUS_NOT_A_DIRECTORY);
    }
    // **Replace is the caller's decision, not a default.**  `MoveFile` without `MOVEFILE_REPLACE_EXISTING`
    // clears the flag, and overwriting anyway would destroy a file the caller never named.
    //
    // Both names are resolved here, under the handle's policy, to the bytes the volume stores: the
    // writer is exact, and a handle opened as `FOO` on an entry stored `foo` must rename `foo`.
    let (old_stored, target_stored) = with_view(state, |fs| {
        let target = {
            let parent = fs.inode(new_parent).map_err(map_error)?;
            fs.lookup_name(&parent, new_name, case.folds()).map_err(map_error)?
        };
        let source = {
            let parent = fs.inode(old_parent).map_err(map_error)?;
            match fs.lookup_name(&parent, old_name, case.folds()).map_err(map_error)? {
                Some((_, stored)) => stored,
                // The source is the interesting name when a rename fails; report it the same way
                // the writer would, before the target's collision has a chance to mask it.
                None => return Err(map_error(Error::NotFound)),
            }
        };
        Ok((source, target.map(|(_, stored)| stored)))
    })?;
    let target_exists = target_stored.is_some();
    // A rename whose target is the same stored entry -- a case-only change, or another name for the
    // same inode -- has nothing to move, and unlinking the target first would remove the source.
    // The stored case is left as it is: f2fs has no in-place dentry rename, and churning one to
    // change only the spelling would cost a data-block rewrite for no semantic gain.
    if new_parent == old_parent && target_stored.as_deref() == Some(old_stored.as_slice()) {
        return Ok(());
    }
    trace_num("rename: target_exists", u32::from(target_exists));
    // **The names themselves.**  A rename that answers `STATUS_OBJECT_NAME_NOT_FOUND` says nothing about
    // *which* name was not found, and the setup's copy renames a staged file onto its final name in the same
    // directory -- so the old name is the interesting one.  Built in a fixed buffer because there is no
    // allocator here.
    {
        let mut buffer = [0u8; 512];
        let mut len = 0usize;
        let parts: [&[u8]; 5] =
            [b"f2fs.sys: rename: old='", old_name, b"' new='", new_name, b"'\n"];
        for part in parts {
            for byte in part {
                if len + 1 < buffer.len() {
                    buffer[len] = *byte;
                    len += 1;
                }
            }
        }
        buffer[len] = 0;
        // The bytes are ASCII by construction (names are byte strings, and the literal parts are
        // ASCII), so the NUL at `len` is the only terminator that matters.
        if let Ok(text) = core::ffi::CStr::from_bytes_until_nul(&buffer[..=len]) {
            trace_text(text);
        }
    }
    if target_exists && !replace_if_exists {
        warn_num("rename: collision", old_parent);
        return Err(status::STATUS_OBJECT_NAME_COLLISION);
    }
    with_writer(state, Durability::Now, |writer| {
        if let Some(target) = &target_stored {
            // The core refuses to overwrite ("the new name is already in use") rather than guessing, so a
            // replacing rename is an **unlink and a rename in one writer session**.  That pair is atomic from
            // a reader's point of view because there is exactly one commit at the end: if the rename fails,
            // this returns before committing and the unlink is never published.
            writer.unlink(new_parent, target).map_err(map_error)?;
        }
        writer
            .rename(old_parent, &old_stored, new_parent, new_name)
            .map_err(map_error)
    })
}

/// Adds a second name for an inode, in the directory the I/O manager resolved.
///
/// The same contract as [`rename`]: the target's parent arrives as a file object, so this takes its inode
/// rather than a path.
pub fn link(
    state: &mut crate::context::DeviceState,
    ino: u32,
    new_parent: u32,
    new_name: &[u8],
) -> core::result::Result<(), i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    if new_name.is_empty() {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    // Stream syntax is not a name on this volume; see `path::contains_stream_separator`.
    if crate::path::contains_stream_separator(new_name) {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    if new_name.len() > f2fs_core::layout::F2FS_NAME_LEN {
        return Err(status::STATUS_NAME_TOO_LONG);
    }
    let parent_is_dir = with_view(state, |fs| {
        let parent = fs.inode(new_parent).map_err(map_error)?;
        Ok(parent.is_dir())
    })?;
    if !parent_is_dir {
        return Err(status::STATUS_NOT_A_DIRECTORY);
    }
    // **A taken name is a collision, not an unsupported request.**  The core refuses an existing name with
    // `Error::unsupported`, which mapped to `STATUS_NOT_IMPLEMENTED` -- measured on a guest as 0xc0000002 to
    // a perfectly ordinary `link` onto a name that exists.  The check belongs here, where the target's
    // existence is knowable, and it is the same one `rename` makes before deciding whether to replace.
    let exists = with_view(state, |fs| {
        let parent = fs.inode(new_parent).map_err(map_error)?;
        Ok(fs.lookup_inode_ci(&parent, new_name).map_err(map_error)?.is_some())
    })?;
    if exists {
        return Err(status::STATUS_OBJECT_NAME_COLLISION);
    }
    with_writer(state, Durability::Now, |writer| writer.link(ino, new_parent, new_name).map_err(map_error))
}

/// Applies a security descriptor to an inode.
///
/// `information` is the request's `SECURITY_INFORMATION` mask, and **only the parts it names are written**:
/// a `SET_SECURITY` that carries a DACL and no owner must not change the owner, because that would grant a
/// permission the caller never asked for.
///
/// The descriptor is parsed by [`crate::security::parse`], which refuses anything a POSIX mode cannot
/// represent rather than approximating it -- so a deny ACE reaches the caller as
/// `STATUS_INVALID_SECURITY_DESCR` instead of being silently dropped.
///
/// # Errors
/// `STATUS_INVALID_SECURITY_DESCR` for a descriptor that cannot be applied, and the mapped status for a
/// volume that cannot be written.
pub fn set_security(
    state: &mut crate::context::DeviceState,
    ino: u32,
    information: u32,
    descriptor: &[u8],
) -> core::result::Result<(), i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();
    // A read-only mount answers like a write-protected volume rather than pretending to write.
    require_writable(&state.volume)?;
    // Publish whatever write-back has left uncommitted before taking private writers below: two live
    // writers would each checkpoint a state that omits the other's entries.
    commit_pending(state)?;
    let volume = &state.volume;
    let parsed = match crate::security::parse(descriptor) {
        Ok(parsed) => parsed,
        Err(_) => {
            warn_num("sec: parse-failed", descriptor.len() as u32);
            return Err(status::STATUS_INVALID_SECURITY_DESCR);
        }
    };
    trace_num("sec: parsed-len", descriptor.len() as u32);
    let Some(mount) = volume.mount.as_ref() else {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    // The parts to write, each only when the mask names it -- and the **mode only when some ACE could
    // decide it**.  Measured: the DACL `NtCreatePagingFile` attaches names only SYSTEM and
    // Administrators, so nothing maps; writing `mode = 0` from it turned `pagefile.sys` into
    // `----------` and the next open was denied (`NtCreatePagingFile ... failed with C0000022`,
    // STATUS_ACCESS_DENIED) instead of proceeding.
    let mode = (information & DACL_SECURITY_INFORMATION != 0 && parsed.mapped > 0)
        .then_some(parsed.mode);
    if parsed.ignored > 0 {
        trace_num("sec: ignored-aces", u32::from(parsed.ignored));
    }
    let owner = if information & (OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION) != 0 {
        // A mask that names only one of the two leaves the other as it is, so the current value is read
        // first rather than invented.
        let fs = mount.open()?;
        let inode = fs.inode(ino).map_err(map_error)?;
        let uid = if information & OWNER_SECURITY_INFORMATION != 0 {
            parsed.uid.unwrap_or_else(|| inode.uid())
        } else {
            inode.uid()
        };
        let gid = if information & GROUP_SECURITY_INFORMATION != 0 {
            parsed.gid.unwrap_or_else(|| inode.gid())
        } else {
            inode.gid()
        };
        Some((uid, gid))
    } else {
        None
    };
    if mode.is_none() && owner.is_none() {
        // Nothing named, nothing written -- and saying so is better than an empty commit.
        return Ok(());
    }
    let mut writer = open_writer(mount.device()).map_err(map_error)?;
    writer.set_attributes(ino, mode, owner).map_err(map_error)?;
    writer.commit().map_err(map_error)?;

    // **Two representations, because two kinds of consumer read this volume.**
    //
    // Win32 tools ask for the descriptor back and must receive what they set, so the caller's bytes are
    // stored **verbatim** -- re-encoding through our own encoder would lose whatever it is narrow about,
    // and the round trip would pass while the fidelity claim was hollow.  Linux -- and a WSL1-style
    // consumer reading POSIX permissions through an NT interface -- sees `system.posix_acl_access`, in
    // F2FS's own format, derived from the same DACL.
    //
    // One object cannot be both: a POSIX ACL has no ACE flags (inherit-only, no-propagate), no SACL, no
    // audit ACEs and no SIDs beyond a uid/gid map, so a descriptor stored only as a POSIX ACL comes back
    // changed.  Storing both is the only way "the descriptor round-trips" and "Linux sees a coherent ACL"
    // are both true.
    //
    // Two sessions rather than one because `set_xattr` refuses a second attribute in one session when the
    // inode keeps its xattrs in a node block: the node's new address is buffered until `commit`, so the
    // second call would read the old stream and write out an attribute list missing the first.
    // The mode after the update: the one just written when the mask named a DACL, the stored one otherwise.
    // The POSIX half, and only when the mask named a DACL: writing an ACL for a mask that named the owner
    // would be a write the caller did not ask for, and the mode bits already carry that information.
    if information & DACL_SECURITY_INFORMATION != 0 {
        let effective_mode = match mode {
            Some(m) => u32::from(m),
            None => {
                let fs = mount.open()?;
                u32::from(fs.inode(ino).map_err(map_error)?.mode())
            }
        };
        let acl = f2fs_core::acl::PosixAcl::from_mode(effective_mode);
        let mut writer = open_writer(mount.device()).map_err(map_error)?;
        writer
            .set_xattr(ino, f2fs_core::xattr::INDEX_POSIX_ACL_ACCESS, b"", &acl.encode())
            .map_err(map_error)?;
        writer.commit().map_err(map_error)?;
    }

    // **The NT half: the caller's descriptor, with the owner and group renamed to the inode's.**
    //
    // Ownership lives in `i_uid`/`i_gid`, so the stored descriptor's owner and group become their RFC 2307
    // form (`S-1-22-1-<uid>`, `S-1-22-2-<gid>`) -- the only identity a POSIX filesystem can carry, and the
    // one WSL1/Interix/Samba present.  Everything else the caller sent is preserved: ACE order, types,
    // masks, flags and *other* trustees go through `ntsec::SecurityDescriptor` untouched.
    //
    // **The rename has to be global, not just the header.**  An ACE that names the old owner is a reference
    // to the header's owner; substituting the header alone leaves an ACE naming a trustee the descriptor no
    // longer declares, and the NT-side parser refuses exactly that as unrepresentable.  Measured: it came
    // back as `UnrepresentableAce` with the ACE bytes identical and only the two SID subauthorities changed.
    // So the substitution is applied to every ACE whose SID equals the old owner or group.
    //
    // A consumer that reads only the DACL sees no change; one that compares an ACE's trustee to the owner
    // sees them agree, which is the invariant the descriptor is supposed to keep.
    let caller = f2fs_core::ntsec::SecurityDescriptor::parse(descriptor)
        .map_err(|_| status::STATUS_INVALID_SECURITY_DESCR)?;
    let stored = {
        let fs = mount.open()?;
        let inode = fs.inode(ino).map_err(map_error)?;
        fs.xattr(&inode, SECURITY_DESCRIPTOR_XATTR).map_err(map_error)?
    };
    let base = stored
        .as_deref()
        .and_then(|bytes| f2fs_core::ntsec::SecurityDescriptor::parse(bytes).ok());
    let (uid_now, gid_now) = {
        let fs = mount.open()?;
        let inode = fs.inode(ino).map_err(map_error)?;
        (inode.uid(), inode.gid())
    };
    let new_owner = f2fs_core::ntsec::Sid::unix_uid(uid_now);
    let new_group = f2fs_core::ntsec::Sid::unix_gid(gid_now);
    // The DACL: the caller's when the mask names one, otherwise whatever is stored (and the caller's as the
    // last resort, when nothing is).
    let dacl = if information & DACL_SECURITY_INFORMATION != 0 {
        caller.dacl.clone()
    } else {
        base.as_ref().and_then(|b| b.dacl.clone()).or(caller.dacl.clone())
    };
    // Rename the trustee everywhere it is referenced, using the descriptor the ACEs came from.
    let source = if information & DACL_SECURITY_INFORMATION != 0 {
        &caller
    } else {
        base.as_ref().unwrap_or(&caller)
    };
    let remap = |sid: &f2fs_core::ntsec::Sid| -> f2fs_core::ntsec::Sid {
        if source.owner.as_ref() == Some(sid) {
            new_owner.clone()
        } else if source.group.as_ref() == Some(sid) {
            new_group.clone()
        } else {
            sid.clone()
        }
    };
    let dacl = dacl.map(|aces| {
        aces.into_iter()
            .map(|mut ace| {
                ace.sid = remap(&ace.sid);
                ace
            })
            .collect::<Vec<_>>()
    });
    let merged = f2fs_core::ntsec::SecurityDescriptor {
        owner: Some(new_owner),
        group: Some(new_group),
        dacl,
    };
    let bytes = merged.encode().map_err(map_error)?;
    let mut writer = open_writer(mount.device()).map_err(map_error)?;
    writer
        .set_xattr(ino, f2fs_core::xattr::INDEX_TRUSTED, SECURITY_DESCRIPTOR_SUFFIX, &bytes)
        .map_err(map_error)?;
    writer.commit().map_err(map_error)?;
    Ok(())
}

/// Where the caller's security descriptor is stored, verbatim: `trusted.f2fsnt.security_descriptor`.
///
/// `trusted.` rather than `user.` because a descriptor the owner of a file may rewrite from Linux is not
/// a security record; `trusted.` needs `CAP_SYS_ADMIN`, and our own driver reads the medium directly.
/// It is a private name on purpose -- the only documented cross-OS convention, Samba's `security.NTACL`,
/// stores a *wrapper* with its own magic and version, and a bare descriptor under that name would be
/// something Samba misreads.
pub const SECURITY_DESCRIPTOR_XATTR: &[u8] = b"trusted.f2fsnt.security_descriptor";
/// The suffix half of [`SECURITY_DESCRIPTOR_XATTR`], which `set_xattr` takes with the index.
const SECURITY_DESCRIPTOR_SUFFIX: &[u8] = b"f2fsnt.security_descriptor";

/// Builds the security descriptor an `IRP_MJ_QUERY_SECURITY` asks for.
///
/// The descriptor comes from the inode's own `i_mode`/`i_uid`/`i_gid` through the mapping in
/// [`crate::security`], so what a caller reads back is what the filesystem actually stores rather than
/// a default invented here.
///
/// # Errors
/// [`status::STATUS_BUFFER_TOO_SMALL`] when the descriptor does not fit -- the caller learns the size it
/// needed from the byte count, as NT expects -- and the mapped status for an inode that cannot be read.
pub fn query_security(
    volume: &VolumeContext,
    ino: u32,
    buffer: &mut [u8],
) -> core::result::Result<usize, i32> {
    let bytes = describe(volume, ino)?;
    if bytes.len() > buffer.len() {
        // The needed size travels in the byte count, which is how NT reports this.
        return Err(status::STATUS_BUFFER_TOO_SMALL);
    }
    buffer[..bytes.len()].copy_from_slice(&bytes);
    Ok(bytes.len())
}

/// The security descriptor itself, independent of any caller's buffer.
///
/// Split out of [`query_security`] because **the size a caller must allocate is a property of the
/// descriptor, not of the call that failed**: `IRP_MJ_QUERY_SECURITY` reports it in the byte count, and
/// a handler that reuses another call's measurement can tell the caller a size that does not fit.
pub fn describe(
    volume: &VolumeContext,
    ino: u32,
) -> core::result::Result<alloc::vec::Vec<u8>, i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();

    let Some(mount) = volume.mount.as_ref() else {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    let fs = mount.open()?;
    let inode = fs.inode(ino).map_err(map_error)?;
    // **What was set is what comes back.**  The verbatim descriptor is preferred when it is there; the
    // mode projection is the fallback, and it has to stay, because a volume written by Linux has an ACL
    // and a mode but no NT descriptor, and a Win32 caller still deserves a coherent answer for it.
    let stored = fs
        .xattr(&inode, SECURITY_DESCRIPTOR_XATTR)
        .map_err(map_error)?
        // A stored descriptor that does not parse is not served: answering with its length hands the
        // caller a byte count for bytes that are not a security descriptor (measured: a 10-byte xattr
        // reported as the required size, then a 128-byte descriptor on the retry, which the object
        // manager refuses).  The ACL and the mode projection below are the fallbacks.
        .filter(|raw| f2fs_core::ntsec::SecurityDescriptor::parse(raw).is_ok());
    let bytes = match stored {
        Some(stored) => stored,
        None => {
            // **The POSIX ACL is the second source.**  A volume whose ACL was written by Linux has a DACL
            // that the mode bits only approximate -- named users and a mask do not fit in nine bits -- so
            // the ACL is read first and projected into a descriptor.  Only when there is no ACL either does
            // the answer fall back to the mode projection, which is the weakest of the three but always
            // available.
            let acl = fs
                .xattr(&inode, b"system.posix_acl_access")
                .map_err(map_error)?;
            let from_acl = acl.and_then(|raw| {
                let acl = f2fs_core::acl::PosixAcl::parse(&raw).ok()?;
                let owner = f2fs_core::ntsec::Sid::unix_uid(inode.uid());
                let group = f2fs_core::ntsec::Sid::unix_gid(inode.gid());
                f2fs_core::ntsec::acl_to_sd(&acl, &owner, &group)
                    .ok()
                    .and_then(|sd| sd.encode().ok())
            });
            match from_acl {
                Some(bytes) => bytes,
                None => {
                    let descriptor = crate::security::Descriptor::from_mode(
                        inode.mode(),
                        inode.uid(),
                        inode.gid(),
                        inode.is_dir(),
                    );
                    descriptor.encode().0
                }
            }
        }
    };
    Ok(bytes)
}

/// The byte length a query for `ino` needs, for the failure byte count.
pub fn security_descriptor_length(volume: &VolumeContext, ino: u32) -> core::result::Result<usize, i32> {
    describe(volume, ino).map(|bytes| bytes.len())
}

/// Runs `body` against **the filesystem this request may see**: the session's live view when a writer is
/// open, the checkpoint otherwise.
///
/// One rule, one home.  A fresh `F2fs::mount` sees only committed state, so in write-back a read, a size
/// query and an allocation check would all be answering from a checkpoint the session has moved past -- and
/// two of those, measured, did: `SetEndOfFile` decided a file's length from a fresh mount and zero-filled
/// every file, and `GetFileSizeEx` answered the create-time size on every handle.
fn with_view<T>(
    state: &crate::context::DeviceState,
    body: impl FnOnce(&F2fs<'_>) -> core::result::Result<T, i32>,
) -> core::result::Result<T, i32> {
    let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
    match state.writer.as_ref() {
        Some(writer) => {
            // A live writer is the authority: it sees entries the checkpoint does not have yet.
            let view = writer.view().map_err(map_error)?;
            body(&view)
        }
        None => {
            // **A mount is ten block reads, so keep the one we have until something invalidates it.**
            // The cache is cleared on every commit (see `invalidate_view`), so what a request sees after
            // a write is a mount of the checkpoint that write published, not the one before it.
            //
            // The view is **moved out** for the duration of the callback rather than borrowed: a read
            // path can nest (a write looks the inode up, and the write's own work looks it up again),
            // and a `RefCell` made that nesting a panic while the gate was held.  A nested call sees
            // an empty cache, mounts its own, and this one puts its own back afterwards.
            let view = match state.view.take() {
                Some(view) => view,
                // SAFETY: the device lives as long as the volume; `open_static` restates that.
                None => unsafe { mount.open_static() }?,
            };
            let out = body(&view);
            state.view.set(Some(view));
            out
        }
    }
}

/// Drops the cached mount, so the next read mounts what the latest commit published.
fn invalidate_view(state: &crate::context::DeviceState) {
    // A `Cell`, so this cannot panic even if a commit is reached from inside a read callback; it can only
    // drop a view that is about to describe a replaced checkpoint.
    state.view.set(None);
}

/// Reads from a file, at the byte offset a request carries.
///
/// The offset is a byte offset into the file rather than a block number, because that is what a read
/// request holds, and `f2fs-core`'s read takes the same thing -- so nothing here has to translate
/// between two notions of position.
///
/// A read at or past the end of the file is **`Ok(0)`**, not an error: that is what NT's read path
/// reports for the end of a file, and a caller distinguishes "nothing left" from "something failed"
/// by exactly that.  A read of a **directory** is refused, and the status is a choice rather than a
/// claim about NT: a directory's bytes are not a byte stream, its contents are reached through
/// `IRP_MN_QUERY_DIRECTORY`, and returning dentry bytes to a caller that asked for a file read would
/// be worse than refusing.
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount, the mapped status of an inode that cannot be
/// read, and [`status::STATUS_INVALID_DEVICE_REQUEST`] for a directory.
pub fn read(
    state: &crate::context::DeviceState,
    ino: u32,
    offset: u64,
    buffer: &mut [u8],
) -> core::result::Result<usize, i32> {
    let volume = &state.volume;
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();

    if volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    trace_num("read: ino", ino);
    trace_num("read: length", u32::try_from(buffer.len()).unwrap_or(u32::MAX));
    with_view(state, |fs| {
        trace("read: mounted");
        let inode = fs.inode(ino).map_err(map_error)?;
        trace("read: inode");
        if inode.is_dir() {
            return Err(status::STATUS_INVALID_DEVICE_REQUEST);
        }
        let result = fs.read(&inode, offset, buffer).map_err(map_error);
        trace("read: done");
        result
    })
}

/// Writes into a file at the byte offset a request carries.
///
/// `Parameters.Write` and `Parameters.Read` are the **same shape** -- `Length`, `Key`, `ByteOffset` --
/// and `tools/nt-offsets` measures both, so the accessors the read path uses read this one too; that
/// is a measurement rather than an assumption about the DDK.
///
/// **The commit is the durability point, not a part of every write.**  A deferred write lives in the
/// session's buffers and in the log, visible to this session's reads through [`with_view`] (it replays the
/// writer's buffered NAT entries) and published by `Writer::commit` on flush, on the last close, on shutdown,
/// or when the session budget fills -- the cache manager's own lazy-writer model.  `write_through` is the
/// caller's promise (`FILE_WRITE_THROUGH`, or a write-through volume) that the write must be on the device
/// before the request returns, and only that promise or a full session budget commits on this path.
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount, and the mapped status of whatever the write
/// path refuses -- a directory, or a position past what this driver's write path reaches.
pub fn write(
    state: &mut crate::context::DeviceState,
    ino: u32,
    offset: u64,
    buffer: &[u8],
    write_through: bool,
) -> core::result::Result<usize, i32> {
    // TEMPORARY DIAGNOSTIC: where a paging write stops.
    // Serialised against every other request on this volume, like the read path.
    let _held = crate::gate::enter();
    // A read-only mount answers like a write-protected volume rather than pretending to write.
    require_writable(&state.volume)?;
    let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
    // A directory is refused here, as the read path refuses it, rather than left to the core's
    // "unsupported": both handlers should agree on what a directory is not.
    {
        let inode = with_view(state, |fs| fs.inode(ino).map_err(map_error))?;
        refuse_if_readonly(&inode)?;
        let fs = mount.open()?;
        if fs.inode(ino).map_err(map_error)?.is_dir() {
            return Err(status::STATUS_INVALID_DEVICE_REQUEST);
        }
    }
    // **Write-through: a writer per request, never cached.**  Each write commits, so a cached writer saves
    // nothing -- and it costs correctness.  Every other mutating path here (`create`, `set_end_of_file`,
    // `remove`, `set_attributes`, `set_security`) opens its *own* writer, and a writer reads the checkpoint
    // when it opens: with two live at once, whichever commits second publishes a checkpoint that omits the
    // other's log entries.  Measured on ReactOS 2026-10-28, and it is the worst kind of bug because the
    // corrupting commit *succeeds*: the file's bytes survived a clean shutdown and reboot, while the
    // checkpoint dropped the inodes the create path had just made, and a second session took the root inode
    // with it so the volume would not open.  `docs/vm-evidence.md` has the trace; the rule is one writer
    // at a time, which a per-request writer gives for free.
    // **The one place write-back defers.**  A plain data write's addresses and NAT entries are buffered until
    // the commit, so a crash loses the data and leaves a consistent volume -- nothing the format cannot
    // recover is published early.  Everything else in this file asks for `Durability::Now`, because a dentry
    // is written in place and a crash between that and the commit is unreconciled here.
    // **`FILE_WRITE_THROUGH` outranks the volume's mode.**  An application that opened the handle with it is
    // saying "a write that returns cannot be lost", and answering with write-back's deferral would break that
    // silently -- the write succeeds and the data is in a log.  Measured on a guest: a probe that opened with
    // `NO_BUFFERING|WRITE_THROUGH` still ran at commit-per-write speed, which is what prompted this.
    let durability = if write_through { Durability::Now } else { Durability::Deferred };
    with_writer(state, durability, |writer| {
        make_room(writer)?;
        writer.write_at(ino, offset, buffer).map_err(map_error)
    })
}

/// Sets a file's end of file, extending it with zeros or shrinking it.
///
/// This is `FileEndOfFileInformation`'s operation, and the core's `truncate` is exactly it -- except
/// that `truncate` refuses to *extend*, because extension belongs to the write path.  Extending here
/// is done the way NT does it: write zeros, which allocates the blocks a caller asked to be reserved.
/// A write of zeros is not free, and it is what "allocate this much" means on a filesystem with no
/// reservation concept.
///
/// **The comparison that decides which of those happens reads through the session's writer, not
/// through `mount.open()`**, and that is the whole of this function's correctness.  It used to open a
/// fresh mount, which sees only committed state: in write-back mode a file's deferred payload is not
/// committed, so the fresh inode still reported the create-time length of 0, the caller's 4096 became
/// an *extension*, and the extension zeroed every file the probe had just written.  Measured on
/// ReactOS 2026-10-28: 25 of 26 files came back the right length and all zeros, payloads intact at the
/// previous addresses, and this call was the only one between the write and the damage.  The empty
/// file was the only survivor, because its requested length equalled what the fresh mount reported.
///
/// The general rule the bug broke is stated at [`crate::perform::write`]'s durability comment: in
/// write-back a session reads its own uncommitted state, so any decision that depends on an inode's
/// current contents has to be made inside `with_writer`.
///
/// # Errors
/// As [`read`] and [`write`].
pub fn set_end_of_file(
    state: &mut crate::context::DeviceState,
    ino: u32,
    size: u64,
) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    // A read-only mount answers like a write-protected volume rather than pretending to write.
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    {
        let inode = with_view(state, |fs| fs.inode(ino).map_err(map_error))?;
        refuse_if_readonly(&inode)?;
    }
    // Traced because a refusal here is invisible in Win32's error code alone: `SetEndOfFile` answers
    // `win32=87` whether the length was refused by the core, by the writer, or by a read of the inode.
    // The serial log carries these (`serial-*.log`), and each marker names the branch.
    trace_num("eof: ino", ino);
    trace_num("eof: want_lo", size as u32);
    let changed = with_writer(state, Durability::Deferred, |writer| {
        // The inode is read *here*, in the session, so a deferred write is visible and a request for the
        // length the file already has stays a no-op instead of becoming a zero-filling "extension".
        let inode = match writer.read_inode(ino) {
            Ok(inode) => inode,
            Err(error) => {
                warn_num("eof: read-inode-failed", ino);
                return Err(map_error(error));
            }
        };
        trace_num("eof: current_lo", inode.size() as u32);
        if inode.is_dir() {
            trace_num("eof: refused-dir", ino);
            return Err(status::STATUS_INVALID_DEVICE_REQUEST);
        }
        if size == inode.size() {
            trace_num("eof: noop", ino);
            return Ok(false);
        }
        if let Err(error) = writer.end_of_file(ino, size) {
            warn_num("eof: resize-failed", ino);
            return Err(map_error(error));
        }
        trace_num("eof: resized", ino);
        Ok(true)
    })?;
    // **A resize is deferred with the data that caused it.**  In write-back, an extension's blocks and the
    // inode's new size live in the session, the cache's section is already grown (`CcSetFileSizes`), and the
    // next write -- the reason a file is extended -- is itself deferred; committing here made every extending
    // chunk a checkpoint, which is the stall the benchmark measured (a 16 MB cached write that never
    // finished).  What a crash before the next commit loses is the extension and the data in it, and the
    // volume stays consistent: the old checkpoint still describes the old length and blocks.
    //
    // A write-through volume still commits here, because `with_writer` sees the mode; and a no-op resize
    // deliberately publishes nothing, so a caller cannot turn it into a flush of the session's deferred data.
    let _ = changed;
    Ok(())
}

/// Applies a `FILE_BASIC_INFORMATION` request: timestamps and attributes.
///
/// **This arm did not exist**, so `SetFileTime` and `SetFileAttributes` answered `STATUS_INVALID_INFO_CLASS`
/// -- measured as `win32=87` from both, and as `CopyFileW` failing outright, because copying a file preserves
/// its timestamps and therefore sets them on the destination.
///
/// What is stored is what F2FS can hold.  The three times are inode fields, and `READONLY` is the mode's
/// write bits, which this driver's own readers turn back into the attribute -- so those round-trip.  The
/// other DOS attributes (HIDDEN, SYSTEM, ARCHIVE) have no field in an F2FS inode: they are **accepted and
/// not persisted**, which is a real deviation from NT, is what a caller that sets them loses, and is what an
/// extended attribute would fix (NTFS-3g does exactly that).
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount or on a read-only volume, the mapped status of a bad
/// inode, and `STATUS_INVALID_PARAMETER` for a buffer too short to hold the structure.
pub fn set_basic(
    state: &mut crate::context::DeviceState,
    ino: u32,
    buffer: &[u8],
) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    if buffer.len() < crate::measured::BASIC_SIZE {
        return Err(status::STATUS_INVALID_PARAMETER);
    }
    let at = |offset: usize| -> i64 {
        i64::from_le_bytes(buffer[offset..offset + 8].try_into().expect("eight bytes"))
    };
    let attributes = u32::from_le_bytes(
        buffer[crate::measured::BASIC_ATTRIBUTES..crate::measured::BASIC_ATTRIBUTES + 4]
            .try_into()
            .expect("four bytes"),
    );
    trace_num("basic: ino", ino);
    trace_num("basic: attributes", attributes);
    let access = crate::info::unix_from_nt_time(at(crate::measured::BASIC_ACCESS));
    let write = crate::info::unix_from_nt_time(at(crate::measured::BASIC_WRITE));
    let change = crate::info::unix_from_nt_time(at(crate::measured::BASIC_CHANGE));
    let change = f2fs_core::mutate::BasicChange {
        atime: access.map(|(seconds, _)| seconds),
        mtime: write.map(|(seconds, _)| seconds),
        ctime: change.map(|(seconds, _)| seconds),
        atime_nsec: access.map(|(_, nanos)| nanos),
        mtime_nsec: write.map(|(_, nanos)| nanos),
        ctime_nsec: change.map(|(_, nanos)| nanos),
        // Zero attributes means "leave them alone", which is the same convention as the times.
        read_only: if attributes == 0 {
            None
        } else {
            Some(attributes & crate::info::attribute::READONLY != 0)
        },
        // The rest of the word -- HIDDEN, SYSTEM, ARCHIVE, TEMPORARY -- is presentation data, and F2FS has no
        // field for it.  It goes in a user xattr: a per-file store that Linux carries and ignores, rather than a
        // mode bit, which Linux would enforce.  `DIRECTORY` is derived from the inode, so it is not stored.
        dos_attributes: if attributes == 0 { None } else { Some(attributes) },
    };
    with_writer(state, Durability::Now, |writer| writer.set_basic(ino, &change).map_err(map_error))
}

/// Acknowledges `FileAllocationInformation`: a request to reserve space, which this driver cannot reserve.
///
/// **This arm exists because `SetEndOfFile` sends it.**  ReactOS's `SetEndOfFile` is three requests -- query
/// the position, set the end of file, then set the *allocation* size
/// (`dll/win32/kernel32/client/file/fileinfo.c:943-1005`) -- and refusing the third made *every* `SetEndOfFile`
/// fail with `win32=87` even though the first two had succeeded.  Traced on the guest: the end-of-file handler
/// logged `eof: noop` (its success path) on both of the calls that arrive per file, while Win32 still answered
/// FALSE.  That is the probe's `seteof_refused=26`, in both write modes, and it threw away the result of the
/// request that had already done the work.
///
/// **The promise this makes is deliberately weaker than NT's, and it is the honest one here**: blocks are
/// allocated when they are written, and F2FS has no reservation concept this could bind, so answering success
/// means "the file may grow to this size, allocated as it is written" rather than "this space is set aside".  The
/// alternative was measured and is worse: refusing takes `SetEndOfFile` away from every application.  A caller
/// that relies on the reservation to avoid a later `ERROR_DISK_FULL` is not served by this driver yet, and the
/// comment says so rather than pretending.
///
/// # Errors
/// A directory, an unreadable inode, or a volume that is not writable.
pub fn acknowledge_allocation(
    state: &mut crate::context::DeviceState,
    ino: u32,
    size: u64,
) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    // Read the inode through the session: a request for a file this session created must not be refused, and a
    // directory must be refused the way every other mutating request refuses one.
    let inode = with_view(state, |fs| fs.inode(ino).map_err(map_error))?;
    if inode.is_dir() {
        return Err(status::STATUS_INVALID_DEVICE_REQUEST);
    }
    trace_num("alloc: ino", ino);
    trace_num("alloc: size_lo", size as u32);
    Ok(())
}

/// Removes a name from a directory and releases what it referred to.
///
/// `FileDispositionInformation` with `DeleteFile` set is this.  NT lets a caller delete a name while
/// its own handle stays open, and deleting immediately does exactly that: the *name* is gone and the
/// open handle keeps working, because it holds the inode rather than the dentry.
///
/// # Errors
/// As [`create`].
pub fn remove(
    state: &mut crate::context::DeviceState,
    parent_ino: u32,
    name: &[u8],
) -> core::result::Result<(), i32> {
    remove_with(state, parent_ino, name, CasePolicy::DEFAULT)
}

/// [`remove`] under the handle's case policy, and against the **stored** spelling.
///
/// The writer's `unlink`/`rmdir` take exact bytes, while the handle may name the entry in another
/// case (`del FOO` on an entry stored `foo`).  So the lookup returns the stored name and the removal
/// uses *that*: passing the caller's spelling on would fail with `STATUS_OBJECT_NAME_NOT_FOUND` on
/// the very file the handle is holding.  The policy comes from the create that opened the handle,
/// not from this request, because `SET_INFORMATION` carries no case flag of its own.
///
/// # Errors
/// As [`remove`].
pub fn remove_with(
    state: &mut crate::context::DeviceState,
    parent_ino: u32,
    name: &[u8],
    case: CasePolicy,
) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    // A read-only **file** cannot be deleted either, and NT says so with ACCESS_DENIED.  Directories are
    // decided by the core (emptiness), so only a regular file is checked here.  The lookup yields the
    // inode (which carries the mode) **and the stored name**, and both are needed below.
    let found = with_view(state, |fs| {
        let parent = fs.inode(parent_ino).map_err(map_error)?;
        match fs.lookup_name(&parent, name, case.folds()).map_err(map_error)? {
            Some((ino, stored)) => Ok(Some((fs.inode(ino).map_err(map_error)?, stored))),
            None => Ok(None),
        }
    })?;
    let stored = match &found {
        Some((inode, stored)) => {
            if !inode.is_dir() {
                refuse_if_readonly(inode)?;
            }
            stored.clone()
        }
        // Absent: there is no stored name to use, and the writer's own `NotFound` is the answer.
        None => name.to_vec(),
    };
    // **`RemoveDirectoryW` arrives here too, and this used to refuse it unconditionally.**  The core has
    // had `Writer::rmdir` all along -- it checks emptiness, drops the parent's link and frees the
    // directory's blocks -- but nothing in the driver ever called it, so every `RemoveDirectory` failed
    // with `win32=1` (the core's "removing a directory needs rmdir", mapped as unsupported).  Measured by
    // the read-write probe: `rmdir rw` failed while the file it held was still there, and again after.
    //
    // The entry's type decides, read through the session so a directory this session made counts.  A name
    // that is absent is not a directory, so it takes the file path and reports `NotFound` as before.
    let is_directory = found.as_ref().is_some_and(|(inode, _)| inode.is_dir());
    if is_directory {
        return with_writer(state, Durability::Now, |writer| {
            writer.rmdir(parent_ino, &stored).map_err(map_error)
        });
    }
    // **A delete defers the inode, because NT does not promise the handle is closed.**  `FileDispositionInformation`
    // can be set on an open handle, and reads through that handle must keep working after the name goes.  The
    // core's `unlink_open` clears the dentry and records the inode on the checkpoint's orphan list; the next
    // writer open (or the next mount, after a crash) frees it.  `unlink` would free the blocks under the open
    // handle, which is the hole this closes.  The cost is one request's worth of deferred space.
    with_writer(state, Durability::Now, |writer| {
        writer.unlink_open(parent_ino, &stored).map(|_| ()).map_err(map_error)
    })
}

/// Flushes the volume's device.
///
/// This is `IRP_MJ_FLUSH_BUFFERS`, and it is a *real* flush even though this driver caches nothing:
/// every operation mounts afresh and commits before returning, so there is no dirty state above the
/// device -- but the device itself may hold its own write cache, and a flush that stops at the
/// filesystem would be a durability claim the filesystem cannot make.  So it goes down to
/// `BlockDevice::flush`, which `IrpBlockDevice` answers with `IRP_MJ_FLUSH_BUFFERS` to the disk.
///
/// # Errors
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount, and the mapped status of a device that fails.
/// Publishes what write-back left in the log, for `IRP_MJ_CLEANUP`.
///
/// NT closes a handle and then expects the data to be there: a write acknowledged without a flush is durable
/// once the file is closed.  This commits the writer and does **not** flush the device -- the checkpoint is
/// what makes the data reachable, and `flush` is for the caller that asks for the cache to be pushed too.
///
/// # Errors
/// Whatever the commit reports.
/// The `VOLUME_BITMAP_BUFFER` body for `FSCTL_GET_VOLUME_BITMAP`, written into `out`.
///
/// One bit per 4 KiB cluster, **MSB-first** within each byte, which is the bitmap layout the FSCTL
/// defines.  A cluster is marked **allocated** when its segment holds a live block or is one of the
/// six current segments: on a log-structured volume the free clusters inside a live segment are not
/// available to a defragmenter, so segment granularity is the truthful answer and lets the bitmap be
/// built in one pass over the SIT.
///
/// `out` receives the full `VOLUME_BITMAP_BUFFER`: `StartingLcn`, `BitmapSize` (bytes), then the
/// bits.  On a short buffer the size is written to the first eight bytes and
/// `STATUS_BUFFER_TOO_SMALL` is returned, because the caller allocates once from that number and
/// never retries.
///
/// # Errors
/// `STATUS_BUFFER_TOO_SMALL` as above, `STATUS_NOT_IMPLEMENTED` without a mount, and the mapped
/// status of a volume that cannot be read.
pub fn volume_bitmap(
    volume: &VolumeContext,
    start_lcn: u64,
    out: &mut [u8],
) -> core::result::Result<usize, i32> {
    let _held = crate::gate::enter();
    let mount = volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
    let dev = Mount::device_of(mount);
    let sb = f2fs_core::Superblock::read(dev).map_err(map_error)?;
    let ck = f2fs_core::Checkpoint::read(dev, &sb).map_err(map_error)?;
    let sit = f2fs_core::Sit::load(dev, &sb.geometry, &ck).map_err(map_error)?;
    let geo = &sb.geometry;
    let blocks = u64::from(geo.segment_count_main) * u64::from(geo.blocks_per_seg);
    let start = start_lcn.min(blocks);
    let count = blocks - start;
    let bitmap_bytes = usize::try_from(count.div_ceil(8)).unwrap_or(usize::MAX);
    let needed = 16usize.saturating_add(bitmap_bytes);
    if out.len() < needed {
        if out.len() >= 8 {
            out[..8].copy_from_slice(&(bitmap_bytes as u64).to_le_bytes());
        }
        return Err(status::STATUS_BUFFER_TOO_SMALL);
    }
    out[..16].fill(0);
    out[..8].copy_from_slice(&start.to_le_bytes());
    out[8..16].copy_from_slice(&(bitmap_bytes as u64).to_le_bytes());
    let bitmap = &mut out[16..needed];
    bitmap.fill(0);
    for (i, byte) in bitmap.iter_mut().enumerate() {
        for bit in 0..8u64 {
            let cluster = start + (i as u64) * 8 + bit;
            if cluster >= blocks {
                break;
            }
            let segno = u32::try_from(cluster / u64::from(geo.blocks_per_seg)).unwrap_or(u32::MAX);
            let current = [
                ck.cur_data_segno(0),
                ck.cur_data_segno(1),
                ck.cur_data_segno(2),
                ck.cur_node_segno(0),
                ck.cur_node_segno(1),
                ck.cur_node_segno(2),
            ];
            let live = sit.get(segno).is_some_and(|e| e.valid_blocks() > 0)
                || current.contains(&segno);
            if live {
                *byte |= 0x80 >> bit;
            }
        }
    }
    Ok(needed)
}

/// The segment budget one `FSCTL_FILE_LEVEL_TRIM` may spend.
///
/// A clicked Optimize button must not rewrite the volume: eight segments is 16 MiB at the format's
/// 2 MiB segment, enough to repay a churny install's worst segment and bounded enough to return.
pub const GC_SEGMENTS_PER_REQUEST: u32 = 8;

/// The free-segment watermark at which a mutating request compacts before it allocates.
pub const GC_LOW_WATER_SEGMENTS: u32 = 2;

/// Compacts before an operation allocates, when the volume is close to full.
///
/// This runs **before** the request has changed anything, which is what makes it safe: compaction's
/// own commits publish a consistent volume, while compacting after a failed allocation would have to
/// publish a half-applied operation. The per-request cap keeps one write from turning into a
/// volume-wide rewrite; with no free segment left compaction cannot help, which is why the watermark
/// fires while one remains.
fn make_room(writer: &mut Writer<'_>) -> core::result::Result<(), i32> {
    if writer.free_segments() <= GC_LOW_WATER_SEGMENTS {
        writer.compact(GC_SEGMENTS_PER_REQUEST).map_err(map_error)?;
    }
    Ok(())
}

/// Compacts a bounded number of segments -- the body of Windows' **Retrim**.
///
/// The FSCTL's input names file ranges, but a log-structured volume does not free space by file
/// range: discard only pays once a whole segment is empty. So the driver compacts a bounded number
/// of the emptiest segments and lets the commit publish them; the caller gets success and a segment
/// count rather than a range count it never asked for.
///
/// # Errors
/// `STATUS_MEDIA_WRITE_PROTECTED` on a read-only volume, `STATUS_NOT_IMPLEMENTED` without a mount,
/// and the mapped status of a volume that cannot be written.
pub fn compact_volume(
    state: &mut crate::context::DeviceState,
    max_segments: u32,
) -> core::result::Result<GcReport, i32> {
    let _held = crate::gate::enter();
    require_writable(&state.volume)?;
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    with_writer(state, Durability::Now, |writer| {
        writer.compact(max_segments).map_err(map_error)
    })
}

/// Publishes what write-back left in the log, for `IRP_MJ_CLEANUP`.
pub fn cleanup(state: &mut crate::context::DeviceState) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    if let Some(writer) = state.writer.as_mut() {
        writer.commit().map_err(map_error)?;
    }
    Ok(())
}

/// Make what has been written durable: commit the writer, **then** push the device's cache out.
///
/// The order is the whole contract.  Committing publishes the checkpoint, which is what makes the data
/// reachable; flushing the device first would acknowledge blocks that no checkpoint references, and a power
/// cut between the two would leave a volume whose cache said "durable" and whose checkpoint disagreed.
///
/// # Errors
/// Whatever the commit or the device flush reports.
pub fn flush(state: &mut crate::context::DeviceState) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    let Some(mount) = state.volume.mount.as_ref() else {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    };
    // **The checkpoint first, then the device cache.**  Reversing these acknowledges blocks no checkpoint
    // references -- the one ordering bug in a write-back design that loses data while reporting success.
    if let Some(writer) = state.writer.as_mut() {
        writer.commit().map_err(map_error)?;
    }
    invalidate_view(state);
    // `BlockDevice::flush` reports `IoError`, and the crate's error type wraps it -- so it goes
    // through the same tested NTSTATUS mapping as every other device failure rather than getting a
    // status invented for this one call.
    Mount::device_of(mount)
        .flush()
        .map_err(|error| map_error(f2fs_core::Error::Io(error)))?;
    refresh_volume_facts(state);
    Ok(())
}

/// What a create did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The inode the caller's handle names.
    pub ino: u32,
    /// The action for `IoStatus.Information`, decided by [`crate::create::decide`].
    pub action: u32,
}

/// Prints a labelled point to the kernel debugger, when the `request-trace` feature is on.
///
/// Per-request tracing is **not** in a shipping driver: measured on the LiberNT install it put 4.8 MB
/// on COM1 by t=725 s and cost more than half the run's wall clock in the debugger path.  The feature
/// exists so a diagnostic build can have it back without editing a call site.
///
/// `ffi` is `#[cfg(windows)]`, and this module compiles on the host for its tests, so the guarded pair
/// is what lets one call site be traced in both builds.
#[cfg(all(windows, feature = "request-trace"))]
fn trace(label: &str) {
    use core::fmt::Write;
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = write!(line, "f2fs.sys: {label}\n");
    // SAFETY: the buffer is NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
    unsafe { crate::ffi::DbgPrint(line.as_c_str()) };
}

/// Prints a label and a number, for placing a fault in a loop.  `request-trace` only.
#[cfg(all(windows, feature = "request-trace"))]
pub(crate) fn trace_num(label: &str, value: u32) {
    use core::fmt::Write;
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = write!(line, "f2fs.sys: {label}={value}\n");
    // SAFETY: the buffer is NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
    unsafe { crate::ffi::DbgPrint(line.as_c_str()) };
}

/// Prints one already-formatted line, for a trace that is not a single number.
///
/// Same guarded pair as [`trace_num`]: the host build has no kernel to print to.
#[cfg(windows)]
fn trace_text(line: &core::ffi::CStr) {
    // SAFETY: a `CStr` is NUL-terminated by construction, which is what `DbgPrint` reads.
    unsafe { crate::ffi::DbgPrint(line.as_ptr().cast()) };
}

/// The host build has no kernel to print to.
#[cfg(not(windows))]
fn trace_text(_line: &core::ffi::CStr) {}

/// Without the feature, or on the host build, a trace costs nothing.
#[cfg(not(all(windows, feature = "request-trace")))]
pub(crate) fn trace_num(_label: &str, _value: u32) {}

#[cfg(not(all(windows, feature = "request-trace")))]
fn trace(_label: &str) {}

/// Prints a label and a number for something that went **wrong**, whatever the build.
///
/// The distinction is the point: a fault the operator has to see must not need a rebuild, and it is
/// rare by construction, so it cannot cost the run its wall clock the way per-request tracing did.
#[cfg(windows)]
pub(crate) fn warn_num(label: &str, value: u32) {
    use core::fmt::Write;
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = write!(line, "f2fs.sys: {label}={value}\n");
    // SAFETY: the buffer is NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
    unsafe { crate::ffi::DbgPrint(line.as_c_str()) };
}

#[cfg(not(windows))]
pub(crate) fn warn_num(_label: &str, _value: u32) {}

/// Carries out a create decision against the mounted volume.
///
/// `action` and `step` come from [`crate::create::decide`], which is the authority on what the
/// disposition means; this function is the authority on how to do it.
///
/// # Errors
/// `STATUS_OBJECT_PATH_NOT_FOUND` when the parent is missing, `STATUS_NOT_A_DIRECTORY` when a
/// component of the parent is not one, `STATUS_NAME_TOO_LONG` for a name F2FS cannot hold,
/// `STATUS_DIRECTORY_NOT_EMPTY` when a replace targets a non-empty directory, and the mapped status
/// of whatever the volume reports.
pub fn create(
    state: &mut crate::context::DeviceState,
    path: &str,
    action: u32,
    step: Step,
    options: u32,
) -> core::result::Result<Outcome, i32> {
    create_with(state, path, action, step, options, CasePolicy::DEFAULT)
}

/// [`create`] under an explicit case policy.
///
/// The policy is the request's `SL_CASE_SENSITIVE`, inverted once by [`CasePolicy`]: a
/// case-sensitive create must not open, replace or collide with an entry whose bytes differ only in
/// case, and a folding one must.  Both the parent walk and the final lookup take the same value, so
/// one name cannot be resolved two ways inside one request.
///
/// # Errors
/// As [`create`].
pub fn create_with(
    state: &mut crate::context::DeviceState,
    path: &str,
    action: u32,
    step: Step,
    options: u32,
    case: CasePolicy,
) -> core::result::Result<Outcome, i32> {
    // Serialised against every other request on this volume; released on return.
    let _held = crate::gate::enter();
    // Opening an existing file is a read; anything that would create or replace is a write.
    if step != Step::Open {
        require_writable(&state.volume)?;
    }

    let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
    // **The volume root is not created -- it exists.**  `split` has no parent and leaf for `/` and
    // refuses, but opening the root is the most ordinary request there is: `dir D:\` starts with it,
    // and every later request on the handle depends on that create having succeeded.
    if path == "/" {
        trace("root open: entering");
        let fs = mount.open()?;
        trace("root open: mounted");
        return match step {
            Step::Open => Ok(Outcome { ino: fs.root_ino(), action }),
            // It is already there, which is what a create-without-overwrite should be told.
            Step::Create => Err(status::STATUS_OBJECT_NAME_COLLISION),
            // Replacing a volume's root is not a request this driver will honour.
            Step::Replace => Err(status::STATUS_ACCESS_DENIED),
        };
    }
    let (parent_path, name) = split(path).ok_or(status::STATUS_OBJECT_NAME_INVALID)?;
    let name = name.as_bytes();
    if name.is_empty() {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    // **A colon is literal on the way in, refused on the way out — and here "out" is a new dentry.**
    // A Linux-created `foo:bar` must stay readable and deletable through NT (the round trip is the
    // requirement), so `Step::Open` and `Step::Replace` accept the name.  `Step::Create` would mint
    // a dentry that every other NT component reads as a stream request, and fastfat refuses that
    // (`FsRtlIsFatDbcsLegal` / `FsRtlIsAnsiCharacterLegalHpfs` both exclude `:`).  The handler has
    // already applied the same rule to the caller's name; this is the check a direct caller of
    // `create` (the tests, and any future one) still needs.
    if step == Step::Create && crate::path::contains_stream_separator(name) {
        return Err(status::STATUS_OBJECT_NAME_INVALID);
    }
    if name.len() > f2fs_core::layout::F2FS_NAME_LEN {
        return Err(status::STATUS_NAME_TOO_LONG);
    }
    let directory_requested = (options & create::FILE_DIRECTORY_FILE) != 0;

    // The parent, which must be a directory and must exist.
    let parent = {
        let fs = mount.open()?;
        let parent = match lookup_path_with(&fs, parent_path, case) {
            Ok(inode) => inode,
            Err(Error::NotFound) => return Err(status::STATUS_OBJECT_PATH_NOT_FOUND),
            Err(error) => return Err(map_error(error)),
        };
        if !parent.is_dir() {
            return Err(status::STATUS_NOT_A_DIRECTORY);
        }
        parent.ino
    };

    // Opening needs no write at all, and must not take the write path.
    if step == Step::Open {
        let ino = {
            let fs = mount.open()?;
            lookup_path_with(&fs, path, case).map_err(map_error)?.ino
        };
        return Ok(Outcome { ino, action });
    }

    with_writer(state, Durability::Now, |writer| {
    make_room(writer)?;
    let ino = match step {
        // True because `Step::Open` returned above -- but a kernel driver returns an error rather than
        // panicking on an invariant it would like to hold.  `unreachable!` here was a bugcheck waiting
        // for a reordering, and the guest has already been killed once by a panic in this crate.
        Step::Open => return Err(status::STATUS_INVALID_PARAMETER),
        Step::Create => {
            if directory_requested {
                writer.mkdir(parent, name)
            } else {
                writer.create_file(parent, name, &[])
            }
        }
        Step::Replace => {
            // Through the session's own view: a replace of something created earlier in this session must
            // find it, and a fresh mount would answer from the last checkpoint.
            let existing = {
                let view = writer.view().map_err(map_error)?;
                lookup_path_with(&view, path, case).map_err(map_error)?.ino
            };
            if directory_requested {
                // **Unreachable through `create::decide`, and that is the point.**  The I/O
                // manager's rule -- `FILE_DIRECTORY_FILE` only with CREATE, OPEN or OPEN_IF -- means
                // no *replace* disposition can carry it, which is another way of saying NT never
                // replaces a directory: it creates one or opens one.  A caller that skipped the
                // decision layer is refused rather than served a truncation of something that is
                // not a file.
                return Err(status::STATUS_INVALID_PARAMETER);
            } else {
                // A file is replaced by becoming empty, which is what overwrite means.
                writer.truncate(existing, 0).map(|()| existing)
            }
        }
    }
    .map_err(map_error)?;
    Ok(Outcome { ino, action })
    })
}

/// The volume facts a mount reads once, from the superblock, the checkpoint and the SIT.
///
/// The same three reads the oracle suite checks against a real image, so the numbers a driver
/// publishes are the ones the reference tools agree with.
///
/// # Errors
/// The mapped status for a volume that cannot be read.
pub fn facts_of(device: &dyn BlockDevice) -> core::result::Result<crate::serve::VolumeFacts, i32> {
    use f2fs_core::checkpoint::Checkpoint;
    use f2fs_core::sit::Sit;
    use f2fs_core::superblock::Superblock;

    let sb = Superblock::read(device).map_err(map_error)?;
    let ck = Checkpoint::read(device, &sb).map_err(map_error)?;
    let sit = Sit::load(device, &sb.geometry, &ck).map_err(map_error)?;
    let label: Vec<u16> = sb
        .raw
        .volume_name
        .iter()
        .copied()
        .take_while(|unit| *unit != 0)
        .collect();
    Ok(crate::serve::VolumeFacts {
        // F2FS has no volume creation time of its own; the mount manager supplies one, and zero is
        // the honest value until it does.
        creation_time: 0,
        // The serial is the mount manager's to assign, not the volume's.
        serial: 0,
        label,
        file_system_name: "F2FS".encode_utf16().collect(),
        // Case-sensitive, case-preserving, carries extended attributes (which this project writes and
        // verifies), and **does not claim `FILE_PERSISTENT_ACLS`**.
        //
        // `FILE_PERSISTENT_ACLS` (0x0000_0008) is Windows' promise that a file system *preserves and
        // enforces* ACLs -- that is the wording Windows' own `fsutil fsinfo` prints for the bit
        // (`base/applications/cmdutils/fsutil/fsinfo.c`), and the SDK's.  This driver now does the
        // second half *for the two security majors only*: `IRP_MJ_QUERY_SECURITY` and
        // `IRP_MJ_SET_SECURITY` ask the kernel's `SeAccessCheck` for `READ_CONTROL`, `WRITE_DAC`,
        // `WRITE_OWNER` or `ACCESS_SYSTEM_SECURITY` before they read or change anything (see
        // `dispatch::authorize_security`).  It still does not do either half in full:
        //
        //   * **enforcement** -- no other path consults a descriptor.  `IRP_MJ_CREATE` performs no
        //     access check, so a caller can open any file for any access, and then read or write it.
        //     That is the path an application's ACLs are *for*, and it is the one that would have to
        //     work before this attribute means anything;
        //   * **preservation** -- `SET_SECURITY` reduces a DACL to `i_mode` (and refuses anything a
        //     POSIX mode cannot express, rather than approximating), and `QUERY_SECURITY` re-derives
        //     the descriptor from those bits.  A DACL that is not exactly the mode's three-class
        //     form therefore does not survive, and neither do its ACE order, its SIDs or its flags.
        //
        // The attribute is how an application *discovers* the capability, so advertising it while
        // those two gaps exist would be worse than omitting it: an application would show a security
        // editor for ACLs the driver cannot keep.  It was claimed once, in 63d11cb, on the argument
        // that a written descriptor reads back -- which is a round-trip test, not the promise.  The
        // claim was withdrawn here, and `majors`' `the_volume_does_not_claim_persistent_acls` holds it
        // withdrawn until the create path enforces a descriptor and a descriptor survives a write.
        //
        // `FILE_NAMED_STREAMS` stays absent for the same reason: F2FS has no alternate data streams,
        // and a driver that claimed it would be handing callers a surface it cannot serve.
        // FILE_CASE_SENSITIVE_SEARCH | FILE_CASE_PRESERVED_NAMES | FILE_SUPPORTS_HARD_LINKS |
        // FILE_SUPPORTS_EXTENDED_ATTRIBUTES -- the same word `serve.rs` answers, and it has to be
        // the same one: this is what `FileFsAttributeInformation` reports and what the policy tests
        // read, so a bit added in one place and not the other is a claim that half the driver keeps.
        attributes: 0x0000_0001 | 0x0000_0002 | 0x0040_0000 | 0x0080_0000,
        component_name_limit: f2fs_core::layout::F2FS_NAME_LEN as u32,
        total_units: sb.geometry.block_count,
        available_units: u64::from(sit.free_segment_count())
            * u64::from(sb.geometry.blocks_per_seg),
        units_per_segment: sb.geometry.blocks_per_seg,
        // **The allocation unit comes from the superblock, not from a constant.**  F2FS validates
        // `log_sectorsize` (9..=12) and `log_sectors_per_block` against the block size, so a volume whose
        // sectors are 4096 bytes completes one sector to a block and one whose sectors are 512 completes
        // eight.  Both products are 4096, which is why a hardcoded `8 * 512` still produced the right
        // *byte* count -- and the wrong `BytesPerSector` and `SectorsPerAllocationUnit` in the two
        // structures a caller reads (the same defect shape as the free-space bit: a number that is right
        // on the volumes we happened to test and wrong on one we did not).
        sectors_per_unit: 1u32 << sb.raw.log_sectors_per_block,
        bytes_per_sector: 1u32 << sb.raw.log_sectorsize,
        // A disk device type, supplied by the driver rather than read from a header -- the one
        // constant in this module that no test asserts a value for, because none is grounded.
        device_type: 7,
        characteristics: 0,
    })
}

/// Keeps a mounted volume's free-space answer current.
///
/// **The facts are read once, at mount, and a volume's free space is not.**  Every segment the allocator
/// retires changes it, and a mount-time number is wrong the moment a caller writes -- measured: `dir C:\\`
/// on a volume that had just been used still printed the figure from mount, because nothing re-read it.
/// A caller that sizes a copy, a log, or a quota decision from that number decides on a volume that no
/// longer exists, and the error grows with the session.
///
/// The live writer is the authority while one exists: its counter is the same `free_segment_count` the next
/// checkpoint publishes, so the answer changes exactly when the volume does.  With no writer every mutation
/// has already committed and refreshed the figure, so there is nothing to re-read -- and deliberately no
/// SIT read here, because a volume query can arrive above `PASSIVE_LEVEL` where this driver's device I/O is
/// refused.  This function touches memory only, which is what makes it safe to call from the query path.
pub(crate) fn refresh_volume_facts(state: &mut crate::context::DeviceState) {
    let Some(free_segments) = state.writer.as_ref().map(f2fs_core::Writer::free_segments) else {
        return;
    };
    set_available_units(state, free_segments);
}

/// The free figure a volume reports when the SIT says `free_segments` main-area segments are allocatable.
///
/// One function for the three places that answer it -- a write-through commit, a deferred commit, and a
/// volume query -- so the figure a caller reads cannot disagree with the checkpoint it sits on.
#[must_use]
pub(crate) fn free_units(free_segments: u32, units_per_segment: u32) -> u64 {
    u64::from(free_segments) * u64::from(units_per_segment)
}

/// Writes [`free_units`] into a mounted volume's facts.
fn set_available_units(state: &mut crate::context::DeviceState, free_segments: u32) {
    state.volume.facts.available_units =
        free_units(free_segments, state.volume.facts.units_per_segment);
}

/// **READONLY is a permission, so it must be enforced and not merely reported.**  `SetFileAttributes` writes it
/// into the mode's write bits, and a reader derives the attribute back from them -- but a mode bit nothing checks
/// is a round trip, not a rule.  NT answers `ACCESS_DENIED` when a write, a truncation or a delete targets a
/// read-only file, and a driver that accepts them instead turns a caller's protection into a success that is not
/// true (the shape the guest's probe caught: `a READONLY file accepted a write`).
/// The same rule, for a caller that has the inode's number rather than its data: a cached write never
/// enters [`write`], so it has to consult the permission itself.
///
/// # Errors
/// `STATUS_ACCESS_DENIED` for a read-only file, the mapped status when the inode cannot be read, and
/// `STATUS_NOT_IMPLEMENTED` without a mount.
pub(crate) fn refuse_write_to_readonly(
    state: &crate::context::DeviceState,
    ino: u32,
) -> core::result::Result<(), i32> {
    with_view(state, |fs| {
        let inode = fs.inode(ino).map_err(map_error)?;
        refuse_if_readonly(&inode)
    })
}

fn refuse_if_readonly(inode: &f2fs_core::Inode) -> core::result::Result<(), i32> {
    const WRITE_BITS: u16 = 0o222;
    if inode.i.i_mode & WRITE_BITS == 0 {
        return Err(status::STATUS_ACCESS_DENIED);
    }
    Ok(())
}

/// The facts a file context answers from, for the inode a create resolved.
///
/// # Errors
/// The mapped status for an inode that cannot be read, or
/// [`status::STATUS_NOT_IMPLEMENTED`] without a mount.
pub fn file_facts(
    state: &crate::context::DeviceState,
    ino: u32,
) -> core::result::Result<crate::serve::FileFacts, i32> {
    let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
    // **The rule the read path follows, applied to a query**: the live view, because a snapshot kept in the
    // file context is still a snapshot -- which is why `query_information` re-asks this function for the
    // classes that carry a size.
    let (inode, ea_size, stored_dos) = with_view(state, |fs| {
        let inode = fs.inode(ino).map_err(map_error)?;
        let ea_size = match fs.xattr_stream(&inode) {
            Ok(Some(stream)) => stream.entries().map(|e| e.len()).unwrap_or(0) as u32,
            _ => 0,
        };
        // The presentation bits live in a user xattr; a volume that carries none shows only what the inode
        // derives, which is what a file created by another operating system looks like.
        let stored_dos = fs.dos_attributes(&inode).unwrap_or(None);
        Ok((inode, ea_size, stored_dos))
    })?;
    // **The short name is optional, so a failure to derive it must not fail the query.**
    // The root inode's parent is not a readable directory (its `i_pino` is 0 on a formatted
    // volume), and treating that as an error made `C:\` itself unopenable: `dir C:\` and
    // `GetVolumeInformation` failed with STATUS_OBJECT_NAME_NOT_FOUND while every file under the
    // root still opened.  The same applies to an inode whose dentry cannot be read; the caller
    // gets its other facts and an empty alternate name.
    let short_name = with_view(state, |fs| {
        if inode.ino == mount.root_ino {
            return Ok(Vec::new());
        }
        let parent = match fs.inode(inode.i.i_pino) {
            Ok(parent) if parent.is_dir() => parent,
            _ => return Ok(Vec::new()),
        };
        let mut names: Vec<(Vec<u8>, u32)> = Vec::new();
        fs.readdir(&parent, |entry| {
            names.push((entry.name.clone(), entry.ino));
            Ok(())
        })
        .map_err(map_error)?;
        let entries: Vec<(&[u8], u32)> = names.iter().map(|(name, ino)| (name.as_slice(), *ino)).collect();
        let shorts = crate::shortname::assign(&entries);
        let own = &inode.i.i_name[..inode.i.i_namelen as usize];
        for (index, (name, entry_ino)) in names.iter().enumerate() {
            if *entry_ino == inode.ino && name.as_slice() == own {
                if let Some(units) = shorts[index] {
                    return Ok(units.iter().copied().take_while(|&unit| unit != 0).collect());
                }
                break;
            }
        }
        Ok(Vec::new())
    })?;
    let name = {
        let mut bytes = Vec::new();
        if inode.ino != mount.root_ino {
            // **The name starts with a separator**: the I/O manager's name query refuses an answer
            // whose first character is not one (`STATUS_OBJECT_PATH_INVALID`, `IopQueryNameInternal`),
            // and the audit path (`SeInitializeProcessAuditName`) turns that status into a kernel
            // assertion -- measured on the guest when smss.exe was created from this volume.  A handle
            // opened by something other than `IRP_MJ_CREATE` still answers a path-shaped name.
            bytes.push(b'/');
            // The name the inode carries, which F2FS stores with the inode.
            bytes.extend_from_slice(&inode.i.i_name[..inode.i.i_namelen as usize]);
        }
        crate::serve::path_name(&bytes)
    };
    Ok(crate::serve::FileFacts {
        basic: crate::query::basic(&inode, stored_dos),
        standard: crate::query::standard(&inode),
        index: u64::from(inode.ino),
        ea_size: crate::query::ea(Some(ea_size as usize)).ea_size,
        access: 0,
        mode: 0,
        alignment: 0,
        position: 0,
        name,
        short_name,
    })
}

/// A `VolumeContext` with a mount, for tests and for the mount path itself.
#[must_use]
pub fn with_mount(facts: crate::serve::VolumeFacts, mount: Mount) -> VolumeContext {
    VolumeContext { facts, mount: Some(mount), ..Default::default() }
}

/// How a volume ends up mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Repaired if it needed it; fully usable.
    ReadWrite,
    /// Too damaged to repair losslessly: readable, and writes refused.
    ReadOnly,
}

/// Decides how to mount a volume: **repair if that is enough, otherwise read-only, never nothing.**
///
/// A power cut can leave damage that no loss-free repair can fix.  Refusing to mount then turns a
/// filesystem problem into a machine that will not boot, which is the worst available outcome; mounting
/// read-only keeps the system usable and the data readable, and lets a tool run later with the volume
/// quiescent.
pub fn mount_and_repair(
    device: &dyn BlockDevice,
) -> (Access, Option<f2fs_core::RepairReport>) {
    match repair_at_mount(device) {
        Ok(report) => (Access::ReadWrite, report),
        // Nothing was written on this path: `open_repairing` refuses before committing.
        Err(_status) => (Access::ReadOnly, None),
    }
}

/// The decision alone, for callers that do not need the report.
#[must_use]
pub fn mount_access(device: &dyn BlockDevice) -> Access {
    mount_and_repair(device).0
}

/// Refuses a write on a read-only mount, the way a write-protected volume answers.
fn require_writable(volume: &VolumeContext) -> core::result::Result<(), i32> {
    if volume.read_only {
        Err(status::STATUS_MEDIA_WRITE_PROTECTED)
    } else {
        Ok(())
    }
}

/// Opens the volume's writer for a request that mutates it.
///
/// **It opens the way the mount did, and that is the whole point.**  [`repair_at_mount`] marks the
/// volume in use with `checkpoint(false)` on *every* mount, so by the time a write arrives the
/// checkpoint honestly says "not cleanly unmounted".  `Writer::open` refuses exactly that state, and
/// `Error::Unsupported` maps to `STATUS_NOT_IMPLEMENTED` -- which is what every write answered before
/// this existed: a volume the driver had just dirtied, refused by the driver's own write path.  The
/// guest saw it as `0xC0000002` on `CreateFile`, `WriteFile` and `CreateDirectory` alike, so no user
/// file could be written at all.
///
/// `open_repairing` is the entry point that accepts the state the mount created.  The mount has
/// already done whatever replay was needed, so the second call finds nothing to do -- and the refusal
/// that matters is kept, because a structurally wrong volume is still refused by this same call,
/// before anything is written.
/// The wall clock, as `(seconds, nanoseconds)` since the Unix epoch.
///
/// **The driver's writer stamps this**, and the host build keeps [`f2fs_core::mutate::CREATE_TIMESTAMP`] so a test
/// assertion stays stable.  A volume is not stable: every inode used to record one fixed instant, and an ordinary
/// write overwrote a time the caller had set.
#[cfg(windows)]
fn clock_now() -> (u64, u32) {
    let mut ticks: i64 = 0;
    // SAFETY: `KeQuerySystemTime` writes one LARGE_INTEGER through the pointer, which is a live local.
    unsafe { crate::ffi::KeQuerySystemTime(&mut ticks) };
    crate::info::unix_from_nt_time(ticks).unwrap_or((0, 0))
}

/// The host build has no clock: the deterministic default is what its tests assert.
#[cfg(not(windows))]
fn clock_now() -> (u64, u32) {
    (f2fs_core::mutate::CREATE_TIMESTAMP, 0)
}

fn open_writer<'d>(device: &'d dyn BlockDevice) -> f2fs_core::Result<Writer<'d>> {
    let (mut writer, _report) = Writer::open_repairing(device)?;
    let (seconds, nanoseconds) = clock_now();
    writer.set_now(seconds, nanoseconds);
    Ok(writer)
}

/// Runs `body` against a writer and makes the result durable according to the volume's write mode.
///
/// The single place the two modes differ, and only in two things: **which writer the request gets**, and
/// **whether the checkpoint is written now**.
///
/// * [`WriteMode::WriteThrough`] -- a fresh writer, committed before returning.  Every production mount has
///   always used this (it is the default), so routing the mutating paths through here cannot change what
///   they do; that neutrality is what phase 1 of write-back is for.
/// * [`WriteMode::WriteBack`] -- the mount's writer, **left dirty**; `flush`, the last handle closing and
///   shutdown commit it.  Safe only once *every* mutating path shares it, because two live writers each
///   publish a checkpoint that omits the other's log entries -- the corruption recorded in
///   `docs/vm-evidence.md`, where the committing writer succeeded while dropping the other's inodes.
/// Commits and drops the shared writer, so a path that needs its own cannot leave two live at once.
///
/// `set_security` is the case: it writes **two** xattrs (the POSIX ACL and the descriptor) and the core
/// refuses a second attribute in one session when the inode keeps its xattrs in a node block, because the
/// node's new address is buffered until commit.  Under write-back that refusal would be hit, so this path
/// publishes the dirty interval first and then works exactly as it always has.  The cost is that ACL writes
/// do not benefit from write-back -- rare, and correctness is not negotiable for the alternative.
pub(crate) fn commit_pending(state: &mut crate::context::DeviceState) -> core::result::Result<(), i32> {
    if let Some(mut writer) = state.writer.take() {
        // Read the counter before the commit consumes the writer: it is the same number the checkpoint
        // this commit writes carries, and the volume's facts must agree with the checkpoint a caller's
        // next query sits on top of.
        let free_segments = writer.free_segments();
        writer.commit().map_err(map_error)?;
        set_available_units(state, free_segments);
        invalidate_view(state);
    }
    Ok(())
}

/// **A dismount is the volume's last acknowledged request, so it writes the clean claim.**
///
/// `FSCTL_DISMOUNT_VOLUME` asks the file system to take the volume out of service.  What makes that
/// request meaningful is what happens to a machine that dies afterwards: the next mount reads the
/// checkpoint's `CP_UMOUNT_FLAG`, and a driver that acknowledged the dismount without setting it turns
/// a clean bye into a crash.  Measured on an installed volume: the setup dismounts the F2FS volume
/// before staging the boot chain, the machine then bugchecks in `fastfat` on the way down, and the
/// volume was left dirty -- so the first boot ran a consistency check that a clean dismount would
/// have skipped.
///
/// The order is the same as [`flush`]'s: publish the session, then the checkpoint, then the device.
/// The mount is kept, because the mount manager may hand the volume back; a later write simply makes
/// it dirty again, which is what a written-to volume is.
///
/// # Errors
/// The mapped status when the volume is not mounted or the commit fails.
pub(crate) fn dismount(state: &mut crate::context::DeviceState) -> core::result::Result<(), i32> {
    let _held = crate::gate::enter();
    if state.volume.mount.is_none() {
        return Err(status::STATUS_NOT_IMPLEMENTED);
    }
    // One writer at a time: the shared writer must go before `clean_shutdown` opens its own.
    commit_pending(state)?;
    let dev = {
        let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
        Mount::device_of(mount)
    };
    clean_shutdown(dev)?;
    invalidate_view(state);
    Ok(())
}

/// Whether an operation's effect has to reach a checkpoint before the request returns.
///
/// This is the write-back design decision, made explicit per call site rather than left to the mode:
///
/// * [`Durability::Now`] -- **every dentry-changing operation.**  F2FS writes a dentry *in place*, so a
///   crash between that write and the next commit leaves an entry naming a node id the surviving checkpoint
///   does not map, and roll-forward recovery -- which exists for exactly that -- is not implemented here.
///   Committing these keeps the crash window exactly as wide as it is today, so enabling write-back cannot
///   make a metadatacrash worse than it already is.
/// * [`Durability::Deferred`] -- **plain data writes only.**  Their inode addresses and NAT entries are
///   buffered until the commit, so a crash loses the data and leaves a consistent volume; nothing that the
///   format cannot recover is published early.  This is where write-back's benefit lives, and it is the
///   case a bulk copy spends its time in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Durability {
    /// Commit before the request returns.
    Now,
    /// Leave it in the log; `flush`, the last close and shutdown publish it.
    Deferred,
}

fn with_writer<T>(
    state: &mut crate::context::DeviceState,
    durability: Durability,
    body: impl FnOnce(&mut Writer<'static>) -> core::result::Result<T, i32>,
) -> core::result::Result<T, i32> {
    // **One writer, whether the mode commits per request or defers.**  Opening a writer reads the
    // checkpoint, the NAT journal and the SIT: measured at `53` block reads for the first write and
    // `~2` for each additional one, so a per-request open is where the installer's registry phase went.
    // Write-through keeps its promise -- the commit below still happens before this function returns --
    // but it no longer pays for a mount it throws away.
    if state.writer.is_none() {
        let device = {
            let mount = state.volume.mount.as_ref().ok_or(status::STATUS_NOT_IMPLEMENTED)?;
            // SAFETY: the writer is dropped with the device extension, which owns the mount.
            unsafe { Mount::device_static(mount) }
        };
        state.writer = Some(open_writer(device).map_err(map_error)?);
    }
    let writer = state.writer.as_mut().expect("installed above");
    // **The clock moves between requests.**  A write-back writer lives for the whole mount, so the time set
    // when it opened would be stamped on every mutation of the session -- two files written minutes apart
    // would claim the same moment, which is the same defect as the fixed constant in a new disguise.  The
    // probe's "two writes 1.5 s apart must have two times" check is what caught this.
    let (seconds, nanoseconds) = clock_now();
    writer.set_now(seconds, nanoseconds);
    // **DISCARD_ON_FAILURE: a request that fails must not leave its half-applied mutations in the session.**
    //
    // The writer mutates its in-memory structures as it goes, and a `?` here used to return with those mutations
    // still in `state.writer` -- so a request that failed halfway would be published by the *next* successful
    // request's commit.  Dropping the session throws the partial work away; the next request reopens the writer
    // from what the device holds (the last commit), which is the transactional unit this driver promises: a
    // request either happens completely at the next commit, or not at all.
    let out = match body(writer) {
        Ok(out) => out,
        Err(status) => {
            state.writer = None;
            trace_num("session: discarded after a failed request", status as u32);
            return Err(status);
        }
    };
    // **GRANULARITY: a write-back session must not hold the whole mount in memory.**
    //
    // NT file systems publish through the cache manager, whose lazy writer flushes dirty pages within a few
    // seconds whatever the application does.  This driver's session is one commit wide instead, so a machine
    // that goes down (or a setup that aborts) loses *everything since the last commit* -- measured: an
    // aborted install left an empty root after 1,227 files had been created.  Publishing after a bounded
    // number of appended blocks makes the window the size of that bound instead of the size of the mount.
    // The budget itself lives on the writer, because it is the smaller of a fixed allowance and **half of the
    // main area**: the session must flip before it has affected half of all segments, or the allocator is left
    // without a free pool.  See `Writer::session_budget`.
    // A write-through mount commits every request, exactly as before; a write-back mount commits when
    // the operation says so or when the session budget says the log is getting large.
    let due = state.volume.write_mode == crate::context::WriteMode::WriteThrough
        || durability == Durability::Now
        || state.writer.as_ref().is_some_and(f2fs_core::Writer::session_should_publish);
    if due {
        // The same writer, published immediately: one writer at a time, which is the invariant.
        let writer = state.writer.as_mut().expect("installed above");
        writer.commit().map_err(map_error)?;
        invalidate_view(state);
    }
    refresh_volume_facts(state);
    Ok(out)
}

/// Reconciles a volume left dirty by a crash, before it is mounted.
///
/// This is the boot path's decision, kept out of `leak` so it is testable on the host: a crash leaves
/// the checkpoint dirty, and refusing to write such a volume makes a root filesystem unmountable.  What
/// is reconciliable *without touching data* is replayed and reconciled -- the checkpoint journals, and
/// the counters against what the SIT holds.  A structural disagreement is refused, and the mount then
/// fails with `STATUS_FILE_CORRUPT_ERROR` rather than writing to a volume we do not understand.
///
/// Returns the report when anything was replayed or reconciled, so the caller can log it.
///
/// # Errors
/// The mapped status: [`Error::Corrupt`] for a structural disagreement, plus I/O errors.
pub fn repair_at_mount(
    device: &dyn BlockDevice,
) -> core::result::Result<Option<f2fs_core::RepairReport>, i32> {
    let (mut writer, report) = f2fs_core::Writer::open_repairing(device).map_err(map_error)?;
    // `was_dirty` alone is *not* a repair: a volume mounted read-write is dirty by design, and every
    // mount of one would otherwise report that something was fixed.  Only replaying journals or
    // reconciling counters is a repair.
    let touched = report.changed() || report.journal_segments > 0;
    if touched {
        writer.commit().map_err(map_error)?;
    }
    // **The volume is now in use, so it must say so.**  Without this every checkpoint would keep
    // claiming "cleanly unmounted", a crash would look clean, and the repair that just ran would never
    // have been reachable -- the dirty/clean pair is only meaningful if mounting is what dirties.
    writer.checkpoint(false).map_err(map_error)?;
    Ok(if touched { Some(report) } else { None })
}

/// Marks the volume cleanly unmounted, which is what a clean shutdown owes the next boot.
///
/// Every commit is already a complete checkpoint, so this adds no recovery information -- what it adds
/// is the *claim*, and the claim is what a boot-time check reads.  Without it the next mount pays for a
/// repair that has nothing to repair, and `FSCTL_IS_VOLUME_DIRTY` reports a volume as dirty forever.
///
/// # Errors
/// The mapped status: a volume that cannot be opened for repair is not one we should claim is clean.
pub fn clean_shutdown(device: &dyn BlockDevice) -> core::result::Result<(), i32> {
    let (mut writer, _report) = f2fs_core::Writer::open_repairing(device).map_err(map_error)?;
    writer.checkpoint(true).map_err(map_error)
}

/// Leaks a device into a mount, which is what a driver does with the device it owns.
///
/// # Errors
/// The mapped status if the volume's superblock cannot be read -- a mount that cannot say what it
/// mounted is not a mount.
pub fn leak(device: Box<dyn BlockDevice>, root_ino: u32) -> core::result::Result<Mount, i32> {
    let uuid = {
        let device: &dyn BlockDevice = &*device;
        f2fs_core::superblock::Superblock::read(device).map_err(map_error)?.raw.uuid
    };
    // SAFETY: the box is leaked on purpose, so the pointer is valid for the process's lifetime --
    // which is what "the driver owns the device for the volume's lifetime" means here.
    Ok(unsafe { Mount::new(Box::into_raw(device), root_ino, uuid) })
}

/// Verifies that the volume under a mount is still the one that was mounted.
///
/// `IRP_MN_VERIFY_VOLUME` asks a filesystem exactly this, and the reason is media: the device
/// object is the same, the volume behind it may not be, and every structure a mount cached then
/// describes a volume that is not there.  The comparison is the superblock's UUID.
///
/// # Errors
/// `STATUS_WRONG_VOLUME` when the volume differs, and the mapped status when the device cannot be
/// read at all.
pub fn verify(mount: &Mount) -> core::result::Result<(), i32> {
    let device = mount.device();
    let now = f2fs_core::superblock::Superblock::read(device).map_err(map_error)?.raw.uuid;
    if now == mount.uuid {
        Ok(())
    } else {
        Err(status::STATUS_WRONG_VOLUME)
    }
}

#[cfg(test)]
mod tests {
    /// **No black screen after a power cut.**  Damage that no loss-free repair can fix must not stop the
    /// volume mounting: it mounts read-only, the user gets their files, and writes answer
    /// `STATUS_MEDIA_WRITE_PROTECTED` instead of making it worse.
    #[test]
    fn a_structurally_corrupt_volume_mounts_read_only() {
        use f2fs_core::blockdev::VecDevice;

        let dev = VecDevice::zeroed(16384);
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).unwrap();
        assert_eq!(mount_access(&dev), Access::ReadWrite, "a healthy volume is writable");

        // Corrupt a SIT entry's `valid_map` so its popcount disagrees with its own count.  That is a
        // structural contradiction: there is no loss-free way to decide which half is right.
        let sb = f2fs_core::Superblock::read(&dev).expect("superblock");
        let sit_at = u64::from(sb.geometry.sit_blkaddr);
        let mut block = alloc::vec![0u8; f2fs_core::BLK_SIZE];
        dev.read_block(sit_at, &mut block).expect("read the SIT");
        block[2] ^= 0x0f; // first entry: vblocks is 2 bytes, valid_map starts at +2
        dev.write_block(sit_at, &block).expect("write the SIT");

        assert!(repair_at_mount(&dev).is_err(), "the repair must refuse it, not guess");
        assert_eq!(
            mount_access(&dev),
            Access::ReadOnly,
            "but it must still mount, read-only"
        );
        // And the attempt wrote nothing: the corruption is still exactly where it was.
        let mut after = alloc::vec![0u8; f2fs_core::BLK_SIZE];
        dev.read_block(sit_at, &mut after).expect("re-read");
        assert_eq!(after[2], block[2], "a read-only mount does not touch the volume");
    }

    /// A read-only mount must **answer like a write-protected volume**, not fail oddly and not write.
    #[test]
    fn a_read_only_mount_refuses_writes() {
        use f2fs_core::blockdev::VecDevice;

        let dev = VecDevice::zeroed(16384);
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).unwrap();
        let boxed: alloc::boxed::Box<dyn BlockDevice> = alloc::boxed::Box::new(dev);
        let mount = leak(boxed, 3).expect("mount");
        let mut state = crate::context::DeviceState {
            volume: with_mount(crate::serve::VolumeFacts::default(), mount),
            writer: None,
            open_counts: Default::default(),
            locks: Default::default(),
            inodes: Default::default(),
            notify: Default::default(),
            view: Default::default(),
        };
        state.volume.read_only = true;

        let status = write(&mut state, 3, 0, b"x", false).expect_err("a read-only mount refuses writes");
        assert_eq!(status, crate::status::STATUS_MEDIA_WRITE_PROTECTED);
        let status = set_end_of_file(&mut state, 3, 0).expect_err("truncate too");
        assert_eq!(status, crate::status::STATUS_MEDIA_WRITE_PROTECTED);
        // Reading is what the volume is still for, so it must not be gated with the writes.
        let _ = read(&state, 3, 0, &mut [0u8; 1]);
    }

    /// **The boot path, on the host.**  A torn commit leaves the checkpoint counters disagreeing with
    /// the areas; the strict entry point refuses such a volume, which on a root filesystem means it
    /// cannot boot.  The mount-time repair reconciles the counters *from* the SIT -- it touches no
    /// data -- after which the volume opens normally and a second pass finds nothing to do.
    #[test]
    fn a_miscounted_volume_is_reconciled_before_mount() {
        use f2fs_core::blockdev::VecDevice;
        use f2fs_core::layout::CP_CHKSUM_OFFSET;
        use f2fs_core::layout::F2fsCheckpoint;

        let dev = VecDevice::zeroed(16384); // 64 MiB
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");

        // Over-count by one, with a valid checksum: the shape a torn commit leaves, and something the
        // writer can never produce, so it has to be fabricated to test the repair at all.
        let sb = f2fs_core::Superblock::read(&dev).expect("superblock");
        let pack = u64::from(sb.geometry.cp_blkaddr);
        let mut block = alloc::vec![0u8; f2fs_core::BLK_SIZE];
        dev.read_block(pack, &mut block).expect("read the checkpoint");
        let before = u64::from_le_bytes(block[0x10..0x18].try_into().expect("valid_block_count"));
        let bumped = before + 1;
        block[0x10..0x18].copy_from_slice(&bumped.to_le_bytes());
        let crc = F2fsCheckpoint::checksum(&block).expect("checksum");
        block[CP_CHKSUM_OFFSET..CP_CHKSUM_OFFSET + 4].copy_from_slice(&crc.to_le_bytes());
        dev.write_block(pack, &block).expect("write the checkpoint");

        assert!(
            Writer::open(&dev).is_err(),
            "the strict entry point must refuse an inconsistent volume"
        );
        let report = repair_at_mount(&dev).expect("repair").expect("it had something to do");
        assert!(report.changed());
        assert_eq!(report.valid_blocks_before, bumped, "the counter as the checkpoint held it");
        assert_eq!(
            report.valid_blocks_after + 1,
            bumped,
            "and the SIT total it was reconciled to"
        );
        // The repair leaves the volume **dirty on purpose**: it is about to be mounted, and a
        // mounted volume must not claim to be cleanly unmounted.
        assert!(Writer::open(&dev).is_err(), "mounting marks the volume dirty");
        assert!(
            repair_at_mount(&dev).expect("second pass").is_none(),
            "the *repair* is idempotent even though the dirty marking is not"
        );
        // A clean shutdown is what makes it openable strictly again -- the pair that gives "dirty"
        // its meaning.
        clean_shutdown(&dev).expect("clean shutdown");
        assert!(
            Writer::open(&dev).is_ok(),
            "after a clean shutdown the volume opens strictly"
        );
    }

    /// The two halves above are both pinned and, until this test, were never **joined**.
    ///
    /// One test proves the mount dirties the volume; the write paths prove they can write to a clean
    /// one.  Nobody wrote the test that says the driver's own write path must work on the volume its
    /// own mount just dirtied, and that is the state every real request is in.  Measured on ReactOS:
    /// every write-intent operation answered `0xC0000002 STATUS_NOT_IMPLEMENTED`, because
    /// `Writer::open` refused the in-use checkpoint that `repair_at_mount` had just written, and
    /// `Error::Unsupported` maps to exactly that status.  No user file could be created or written.
    ///
    /// So this asserts the whole chain the driver actually walks: mount (dirty by design), write, commit,
    /// clean shutdown, remount, read back.  Reverting the write paths to `Writer::open` fails it at
    /// `open_writer`, which is the point.
    #[test]
    fn a_write_works_on_the_volume_the_drivers_own_mount_dirtied() {
        let dev = VecDevice::zeroed(16384); // 64 MiB
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).expect("format");
        // A fresh volume opens strictly, so the refusal below is caused by the mount and not by the
        // format.
        assert!(Writer::open(&dev).is_ok(), "a freshly formatted volume opens");

        // The driver's mount, exactly as `IRP_MN_MOUNT_VOLUME` does it.
        let _ = repair_at_mount(&dev).expect("mount");
        assert!(
            Writer::open(&dev).is_err(),
            "the mount marked the volume in use, so the strict entry now refuses -- this is the \
             half that was already pinned"
        );

        // ... and the write path must nonetheless open it.  This is the half that was missing.
        let mut writer = open_writer(&dev).expect("a mounted volume's writer must open");
        writer.create_file(3, b"joined.txt", b"JOINED\n").expect("create");
        writer.commit().expect("commit");

        clean_shutdown(&dev).expect("clean shutdown");
        let fs = F2fs::mount(&dev).expect("remount");
        let inode = fs.lookup_path("joined.txt").expect("the file the writer created is there");
        assert_eq!(inode.size(), 7, "and it has the seven bytes that were written");
    }

    use super::*;
    use crate::create::{FILE_DIRECTORY_FILE, FILE_OPEN_IF, FILE_OVERWRITE_IF};
    use f2fs_core::blockdev::VecDevice;
    use f2fs_core::{format, FormatOptions};

    /// **ACLs round-trip both ways**, through the same two functions the handlers call.
    ///
    /// This is the objective's requirement stated as a test: read a descriptor, change it, write it back,
    /// read it again -- and the second read must report what the write said.  It goes through
    /// `query_security`/`set_security`, which is exactly what `IRP_MJ_QUERY_SECURITY` and
    /// `IRP_MJ_SET_SECURITY` wrap, so a bug in the mapping, the writer or the parse fails here.
    #[test]
    fn security_round_trips_through_the_nt_layer() {
        let mut state = state();
        let mut before = [0u8; 512];
        let n = query_security(&state, 3, &mut before).expect("the root has a descriptor");
        let parsed = crate::security::parse(&before[..n]).expect("it parses");
        assert_eq!(parsed.mode, 0o755, "as `format` made it");

        // Change every part, the way an NT caller with a DACL and owner change would.
        let (bytes, _) = crate::security::Descriptor::from_mode(0o640, 4242, 4343, true).encode();
        set_security(
            &mut state,
            3,
            DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION,
            &bytes,
        )
        .expect("the descriptor applies");

        let mut after = [0u8; 512];
        let n = query_security(&state, 3, &mut after).expect("read back");
        let back = crate::security::parse(&after[..n]).expect("it parses");
        assert_eq!(back.mode, 0o640, "the DACL round-tripped");
        assert_eq!(back.uid, Some(4242), "the owner round-tripped");
        assert_eq!(back.gid, Some(4343), "the group round-tripped");
    }

    /// The whole descriptor comes back byte-identically, and the POSIX half is written beside it.
    ///
    /// Two representations, because two kinds of consumer read the volume: Win32 asks for the descriptor and
    /// must receive what it set, and Linux (or a WSL1-style consumer reading POSIX permissions through an NT
    /// interface) reads `system.posix_acl_access`.  A POSIX ACL cannot hold an NT descriptor -- no ACE
    /// flags, no SACL, no SIDs beyond a uid/gid map -- so storing only one of them makes one of the two
    /// claims false.
    #[test]
    fn a_full_security_set_round_trips_byte_identically_and_writes_both_representations() {
        let mut state = state();
        let (bytes, _) = crate::security::Descriptor::from_mode(0o640, 7, 8, false).encode();
        let full = DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION;
        set_security(&mut state, 3, full, &bytes).expect("applies");
        let mut after = [0u8; 512];
        let n = query_security(&state, 3, &mut after).expect("read back");
        assert_eq!(
            &after[..n],
            &bytes[..],
            "what was set is what comes back, byte for byte -- not a projection of it"
        );

        // And the POSIX side exists, in F2FS's own format, carrying the same rwx bits.
        let mount = state.volume.mount.as_ref().expect("the volume stays mounted");
        let fs = mount.open().expect("a fresh view of the volume");
        let inode = fs.inode(3).expect("inode");
        let stored = fs
            .xattr(&inode, b"system.posix_acl_access")
            .expect("read the acl")
            .expect("a DACL set writes the POSIX ACL beside the descriptor");
        let acl = f2fs_core::acl::PosixAcl::parse(&stored).expect("it parses as an F2FS ACL");
        assert_eq!(acl.entry(f2fs_core::acl::ACL_USER_OBJ).map(|e| e.perm), Some(0o6));
        assert_eq!(acl.entry(f2fs_core::acl::ACL_GROUP_OBJ).map(|e| e.perm), Some(0o4));
        assert_eq!(acl.entry(f2fs_core::acl::ACL_OTHER).map(|e| e.perm), Some(0o0));
    }

    /// A partial set stores a **self-consistent** descriptor: the owner is renamed everywhere it is named.
    ///
    /// Measured while building this: substituting only the header's owner left ACEs naming a trustee the
    /// descriptor no longer declared, and the NT-side parser refused the result as `UnrepresentableAce` --
    /// with the ACE bytes byte-identical and only the two SID subauthorities changed.  The stored descriptor
    /// therefore has to rename the owner and group in every ACE that references them, or it describes a
    /// file whose own DACL refers to somebody else.
    #[test]
    fn a_partial_set_renames_the_owner_everywhere_it_is_named() {
        use f2fs_core::ntsec::{SecurityDescriptor as CoreSd, Sid as CoreSid};
        let mut state = state();
        // The caller's descriptor names uid 7 and gid 8; the inode's owner is whatever format gave the root.
        let (bytes, _) = crate::security::Descriptor::from_mode(0o600, 7, 8, false).encode();
        set_security(&mut state, 3, DACL_SECURITY_INFORMATION, &bytes).expect("applies");

        let mount = state.volume.mount.as_ref().expect("still mounted");
        let fs = mount.open().expect("fresh view");
        let inode = fs.inode(3).expect("inode");
        let stored = fs
            .xattr(&inode, SECURITY_DESCRIPTOR_XATTR)
            .expect("read")
            .expect("a DACL set stores a descriptor");
        let sd = CoreSd::parse(&stored).expect("the stored descriptor parses");

        // The header names the inode's owner, not the caller's.
        assert_eq!(sd.owner, Some(CoreSid::unix_uid(u32::from(inode.uid()))), "owner from the inode");
        // And no ACE still names the caller's uid -- that is the invariant whose absence made the
        // descriptor unrepresentable.
        let caller_owner = CoreSid::unix_uid(7);
        if let Some(aces) = &sd.dacl {
            assert!(
                aces.iter().all(|ace| ace.sid != caller_owner),
                "an ACE still names the owner the header no longer declares"
            );
        }
    }

    /// A query reads the POSIX ACL before it falls back to the mode projection.
    ///
    /// The discriminator is a **named user**: no arrangement of nine mode bits can produce an ACE for a
    /// second identity, so if the ACL is read the ACE is there and if it is not, it cannot be.  This is the
    /// "read both" half of the design -- a volume whose ACL was written by Linux answers with that ACL
    /// rather than with an approximation of it.
    #[test]
    fn a_query_reads_the_posix_acl_before_falling_back_to_the_mode() {
        use f2fs_core::acl::{
            AclEntry, PosixAcl, ACL_GROUP_OBJ, ACL_MASK, ACL_OTHER, ACL_READ, ACL_UNDEFINED_ID, ACL_USER,
            ACL_USER_OBJ, ACL_WRITE,
        };
        let mut state = state();
        let acl = PosixAcl {
            entries: alloc::vec![
                AclEntry::named(ACL_USER_OBJ, ACL_READ | ACL_WRITE, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_USER, ACL_READ, 1000),
                AclEntry::named(ACL_GROUP_OBJ, ACL_READ, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_MASK, ACL_READ, ACL_UNDEFINED_ID),
                AclEntry::named(ACL_OTHER, 0, ACL_UNDEFINED_ID),
            ],
        };
        {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let mut writer = open_writer(mount.device()).expect("writer");
            writer
                .set_xattr(
                    3,
                    f2fs_core::xattr::INDEX_POSIX_ACL_ACCESS,
                    b"",
                    &acl.encode(),
                )
                .expect("write the acl");
            writer.commit().expect("commit");
        }

        let mut buffer = [0u8; 1024];
        let n = query_security(&state, 3, &mut buffer).expect("the query answers");
        let sd = f2fs_core::ntsec::SecurityDescriptor::parse(&buffer[..n])
            .expect("the answer is a descriptor");
        let named = f2fs_core::ntsec::Sid::unix_uid(1000);
        assert!(
            sd.dacl
                .as_ref()
                .is_some_and(|aces| aces.iter().any(|ace| ace.sid == named)),
            "the named user from the ACL is in the descriptor; nine mode bits could not produce it"
        );
    }

    /// The size a failed query must report is the descriptor's own length, not another call's.
    ///
    /// The object manager allocates once from that number and never retries a second
    /// `STATUS_BUFFER_TOO_SMALL` (`ObGetObjectSecurity`), so a size that is too small ends in
    /// `NtSaveKeyEx` failing with `0xC000000D` — measured as the intermittent `ERROR_CREATE_HIVE`.
    #[test]
    fn the_failure_size_is_the_descriptors_own_length() {
        let state = state();
        let needed = security_descriptor_length(&state.volume, 3).expect("a length");
        let mut small = [0u8; 8];
        assert_eq!(
            query_security(&state, 3, &mut small),
            Err(crate::status::STATUS_BUFFER_TOO_SMALL),
            "an 8-byte buffer cannot hold the descriptor"
        );
        assert!(needed > 8, "the reported size is the real one");
        let mut exact = alloc::vec![0u8; needed];
        assert_eq!(query_security(&state, 3, &mut exact), Ok(needed), "the exact size fits");
    }

    /// A stored blob that is not a descriptor is not served as one.
    ///
    /// Measured as the intermittent `ERROR_CREATE_HIVE`: the object manager asked for the size, was
    /// told a stored 10-byte xattr was the descriptor, allocated that, and then the descriptor the
    /// driver built on the retry was 128 bytes -- so the save failed with `STATUS_BUFFER_TOO_SMALL`
    /// every time that xattr happened to be the one read.
    #[test]
    fn an_unparseable_stored_descriptor_falls_back_to_the_mode_projection() {
        use f2fs_core::ntsec::SecurityDescriptor as CoreSd;

        let mut state = state();
        {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let mut writer = open_writer(mount.device()).expect("writer");
            writer
                .set_xattr(
                    3,
                    f2fs_core::xattr::INDEX_TRUSTED,
                    SECURITY_DESCRIPTOR_SUFFIX,
                    &[0xA5u8; 10],
                )
                .expect("write the junk xattr");
            writer.commit().expect("commit");
        }

        let mut buffer = [0u8; 512];
        let n = query_security(&state, 3, &mut buffer).expect("the query still answers");
        let sd = CoreSd::parse(&buffer[..n]).expect("the answer is a real descriptor, not the blob");
        assert!(sd.dacl.is_some(), "the mode projection carries a DACL");
        assert_ne!(n, 10, "the junk blob's length is not reported");
    }

    /// A mask that does not name a part does not touch it.
    #[test]
    fn set_security_writes_only_what_the_mask_names() {
        let mut state = state();
        let (bytes, _) = crate::security::Descriptor::from_mode(0o600, 7, 8, false).encode();
        // DACL only: the owner and group must keep the values `format` gave them.
        set_security(&mut state, 3, DACL_SECURITY_INFORMATION, &bytes).expect("applies");
        let mut after = [0u8; 512];
        let n = query_security(&state, 3, &mut after).expect("read back");
        let back = crate::security::parse(&after[..n]).expect("it parses");
        assert_eq!(back.mode, 0o600, "the DACL was applied");
        assert_ne!(back.uid, Some(7), "but the owner was not");
        assert_ne!(back.gid, Some(8), "and neither was the group");
    }

    /// Every record carries its entry's name, inode and type.
    ///
    /// `dir D:\` on ReactOS printed an entry with no name, a 1601 timestamp and "1 File" for a directory, so
    /// this walks the whole listing on a volume made by this project's own `format` -- where the truth is
    /// known by construction -- and finds the child by name rather than assuming which record is which.
    #[test]
    fn the_listing_records_carry_name_inode_and_type() {
        let mut state = state();
        let mut buffer = alloc::vec![0u8; 16384];
        let listing =
            read_directory(&state, 3, 0, None, &mut buffer, false, CasePolicy::DEFAULT).expect("list the root");
        assert!(listing.information > 0, "the root has entries");
        let record = &buffer[..listing.information];
        let at = |i: usize, r: &[u8]| u32::from_le_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);
        let mut found: Option<(alloc::string::String, u32, u32)> = None;
        let mut offset = 0usize;
        while offset + 94 <= record.len() {
            let rest = &record[offset..];
            let name_len = at(60, rest) as usize;
            let name: alloc::vec::Vec<u16> = (0..name_len / 2)
                .map(|i| u16::from_le_bytes([rest[94 + 2 * i], rest[94 + 2 * i + 1]]))
                .collect();
            let text = alloc::string::String::from_utf16(&name).unwrap_or_default();
            if text == "dir" {
                found = Some((text, at(4, rest), at(56, rest)));
            }
            let next = at(0, rest) as usize;
            if next == 0 {
                break;
            }
            offset += next;
        }
        let (name, ino, attributes) =
            found.expect("the root's `dir` entry is listed, and by its own name");
        assert_eq!(name, "dir");
        assert_ne!(ino, 3, "the child, not the root");
        assert_eq!(attributes & 0x10, 0x10, "FILE_ATTRIBUTE_DIRECTORY");
    }

    /// `ReturnSingleEntry` gets exactly one record, and its chain terminates there.
    ///
    /// `FindFirstFile` sets the flag, and a driver that returns the whole directory anyway is not
    /// returning a wrong list -- it is breaking the protocol: ReactOS asserts
    /// `DirInfo.FullDirInfo->NextEntryOffset == 0` on the buffer it got and kills the caller.  That is
    /// what `dir D:\` did on this volume, while a direct enumeration of the same directory returned five
    /// correct records.
    #[test]
    fn a_single_entry_query_gets_one_record_and_a_terminated_chain() {
        let mut state = state();
        let at = |i: usize, r: &[u8]| u32::from_le_bytes([r[i], r[i + 1], r[i + 2], r[i + 3]]);

        // The whole directory first, so the comparison below is against a real listing.
        let mut all = alloc::vec![0u8; 16384];
        let listed = read_directory(&state, 3, 0, None, &mut all, false, CasePolicy::DEFAULT).expect("list everything");
        assert_ne!(at(0, &all), 0, "a multi-record chain continues past its first record");

        // And now one record.
        let mut one = alloc::vec![0u8; 16384];
        let single = read_directory(&state, 3, 0, None, &mut one, true, CasePolicy::DEFAULT).expect("list one");
        assert!(single.information > 0, "one entry is returned, not none");
        assert_eq!(
            at(0, &one),
            0,
            "a single-entry answer is one record with a zero terminator, which is what the caller asserts"
        );
        // One record's bytes, and no second record beyond it: the terminator is at offset 0, so anything
        // past this record is not part of the chain.
        assert!(
            single.information < listed.information,
            "the single answer is smaller than the full listing ({} vs {})",
            single.information,
            listed.information
        );
        assert_eq!(single.next_cursor, 1, "and the cursor moves by the one record written");
    }

    /// The cursor continues an enumeration; the pattern only starts one.
    ///
    /// NT callers hand back the *name of the last entry* as `FileName` on a continuation, with
    /// `RestartScan = FALSE`, and expect the next entries.  This handle tracks the position in
    /// `directory_cursor`, so the handler passes no filter once it has one -- a name used as a wildcard
    /// would match nothing after the first entry and end the enumeration.  (Measured on ReactOS: a
    /// `dir`-style `FindFirstFile`/`FindNextFile` loop is the case that would have shown it.)
    #[test]
    fn a_continuation_returns_the_next_entries_rather_than_matching_the_marker() {
        let mut state = state();
        let mut first = alloc::vec![0u8; 16384];
        let one = read_directory(&state, 3, 0, None, &mut first, true, CasePolicy::DEFAULT).expect("the first entry");
        assert!(one.information > 0);
        assert_eq!(one.next_cursor, 1, "one record, one step");

        // What a continuation looks like if the marker *were* used as a filter: nothing matches it.
        let mut filtered = alloc::vec![0u8; 16384];
        let none = read_directory(&state, 3, 1, Some("no-such-name-anywhere"), &mut filtered, true, CasePolicy::DEFAULT)
            .expect("the marker as a filter");
        assert_eq!(none.information, 0, "a filter that matches nothing returns nothing");

        // And what the handler does instead: no filter on a continuation, so the next entry comes back.
        let mut next = alloc::vec![0u8; 16384];
        let second = read_directory(&state, 3, 1, None, &mut next, true, CasePolicy::DEFAULT).expect("the next entry");
        assert!(second.information > 0, "the enumeration continues past the first entry");
        assert_eq!(second.next_cursor, 2);
    }

    /// The descriptor a query returns is built from the inode, not from a default.
    #[test]
    fn the_security_descriptor_comes_from_the_inode() {
        let mut state = state();
        let mut buffer = [0u8; 512];
        let written = query_security(&state, 3, &mut buffer).expect("the root has a descriptor");
        let parsed =
            crate::security::parse(&buffer[..written]).expect("a descriptor this driver wrote");
        // `format` makes the root a directory with 0755, and the descriptor must say so.
        assert_eq!(parsed.mode, 0o755, "the root's mode");
        // The owner is the Unix-user SID for the uid the volume was formatted with.
        assert!(parsed.uid.is_some(), "a Unix-user SID, not a bare Everyone");
        // A buffer too small is refused with the status that says so, not silently truncated.
        let mut tiny = [0u8; 8];
        assert_eq!(
            query_security(&state, 3, &mut tiny),
            Err(status::STATUS_BUFFER_TOO_SMALL)
        );
    }

    /// The writable view of `volume()`: the same volume with an empty writer slot.
    fn state() -> crate::context::DeviceState {
        crate::context::DeviceState {
            volume: volume(),
            writer: None,
            open_counts: Default::default(),
            locks: Default::default(),
            inodes: Default::default(),
            notify: Default::default(),
            view: Default::default(),
        }
    }

    /// A formatted volume, mounted, with a directory to create in.
    fn volume() -> VolumeContext {
        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        let mut writer = Writer::open(&device).expect("open");
        writer.mkdir(3, b"dir").expect("mkdir");
        writer.commit().expect("commit");
        with_mount(
            crate::serve::VolumeFacts::default(),
            leak(Box::new(device), 3).expect("a mount with a UUID"),
        )
    }

    /// A formatted volume carrying one dentry whose name NT would read as stream syntax.
    ///
    /// It is made through the **core writer**, the way Linux would make it: the driver must be able
    /// to consume such a name even though it refuses to mint one.
    fn volume_with_colon_name(name: &[u8]) -> crate::context::DeviceState {
        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        {
            let mut writer = Writer::open(&device).expect("open");
            writer.create_file(3, name, b"payload").expect("create");
            writer.commit().expect("commit");
        }
        crate::context::DeviceState {
            volume: with_mount(
                crate::serve::VolumeFacts::default(),
                leak(Box::new(device), 3).expect("a mount with a UUID"),
            ),
            writer: None,
            open_counts: Default::default(),
            locks: Default::default(),
            inodes: Default::default(),
            notify: Default::default(),
            view: Default::default(),
        }
    }

    /// A formatted volume with one empty file, mounted read-write.
    ///
    /// Returns the context and the inode, and deliberately keeps the device reachable through the mount
    /// (`Mount::device_of`) so a test can *remount* it -- which is the only way to ask "is this durable?"
    /// without pretending that a `Writer` still open is the same thing as a volume on disk.
    fn rw_volume_with_file() -> (crate::context::DeviceState, u32) {
        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        let ino = {
            let mut writer = Writer::open(&device).expect("open");
            let ino = writer.create_file(3, b"f", b"").expect("create");
            writer.commit().expect("commit");
            ino
        };
        let mount = leak(Box::new(device), 3).expect("a mount with a UUID");
        let volume = with_mount(crate::serve::VolumeFacts::default(), mount);
        (
            crate::context::DeviceState {
                volume,
                writer: None,
                open_counts: Default::default(),
                locks: Default::default(),
                inodes: Default::default(),
                notify: Default::default(),
            view: Default::default(),
            },
            ino,
        )
    }

    /// **A READONLY attribute that nothing enforces is a claim, not a protection.**  The guest's probe caught
    /// exactly that: `SetFileAttributes(READONLY)` succeeded, `GetFileAttributes` reported it, and a write to the
    /// file went through.  NT answers `ACCESS_DENIED` for a write, a truncation and a delete on a read-only file,
    /// and clearing the attribute has to restore all three.
    #[test]
    fn a_readonly_file_refuses_writes_truncation_and_delete() {
        use crate::info::attribute;
        let (mut state, ino) = rw_volume_with_file();
        let set = |state: &mut crate::context::DeviceState, word: u32| {
            let mut buffer = [0u8; crate::measured::BASIC_SIZE];
            buffer[crate::measured::BASIC_ATTRIBUTES..crate::measured::BASIC_ATTRIBUTES + 4]
                .copy_from_slice(&word.to_le_bytes());
            set_basic(state, ino, &buffer).expect("SetFileAttributes");
        };

        set(&mut state, attribute::READONLY | attribute::ARCHIVE);
        assert_eq!(
            write(&mut state, ino, 0, b"x", false),
            Err(status::STATUS_ACCESS_DENIED),
            "a write to a read-only file"
        );
        assert_eq!(
            set_end_of_file(&mut state, ino, 8),
            Err(status::STATUS_ACCESS_DENIED),
            "a truncation of a read-only file"
        );
        // The file was created by `rw_volume_with_file` as `f` in the root.
        assert_eq!(
            remove(&mut state, 3, b"f"),
            Err(status::STATUS_ACCESS_DENIED),
            "deleting a read-only file"
        );
        // Reading is still allowed: READONLY is not a lock.
        let mut buffer = [0u8; 1];
        assert!(read(&state, ino, 0, &mut buffer).is_ok(), "reading a read-only file");

        // Clearing the attribute restores the write, the truncation and the delete.
        set(&mut state, attribute::ARCHIVE);
        write(&mut state, ino, 0, b"y", false).expect("a write once READONLY is cleared");
        set_end_of_file(&mut state, ino, 4).expect("a truncation once READONLY is cleared");
        remove(&mut state, 3, b"f").expect("a delete once READONLY is cleared");
    }

    /// **`SetFileAttributes` is no longer a lie.**  The driver used to answer success for HIDDEN and SYSTEM and
    /// store nothing, so a caller that set one and read it back saw it gone -- the silent-mismatch shape this
    /// project has been chasing all night.  The word now round-trips through a user xattr; `READONLY` still goes
    /// to the mode as well, because it is a permission and not a presentation flag.
    #[test]
    fn setting_hidden_and_archive_round_trips() {
        use crate::info::attribute;
        let (mut state, ino) = rw_volume_with_file();
        let word = attribute::HIDDEN | attribute::SYSTEM | attribute::ARCHIVE | attribute::READONLY;
        let mut buffer = [0u8; crate::measured::BASIC_SIZE];
        buffer[crate::measured::BASIC_ATTRIBUTES..crate::measured::BASIC_ATTRIBUTES + 4]
            .copy_from_slice(&word.to_le_bytes());
        set_basic(&mut state, ino, &buffer).expect("SetFileAttributes");

        let facts = file_facts(&state, ino).expect("a query after the set");
        assert_eq!(
            facts.basic.file_attributes,
            word,
            "every bit the caller set must come back: {:#010x} vs {:#010x}",
            facts.basic.file_attributes,
            word
        );

        // READONLY also reached the mode, which is what makes a POSIX-side reader agree, and it is the one bit
        // here that is a permission rather than presentation data.
        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("inode");
        assert_eq!(inode.i.i_mode & 0o222, 0, "READONLY cleared the write bits");
        drop(fresh);

        // Clearing them again is also a round trip, and it must not leave HIDDEN behind.
        let mut buffer = [0u8; crate::measured::BASIC_SIZE];
        buffer[crate::measured::BASIC_ATTRIBUTES..crate::measured::BASIC_ATTRIBUTES + 4]
            .copy_from_slice(&attribute::ARCHIVE.to_le_bytes());
        set_basic(&mut state, ino, &buffer).expect("clear the attributes");
        let facts = file_facts(&state, ino).expect("a query after the clear");
        assert_eq!(
            facts.basic.file_attributes,
            attribute::ARCHIVE,
            "HIDDEN and SYSTEM must be gone, ARCHIVE kept"
        );
    }

    /// The same volume and file, **in write-back mode**.
    ///
    /// The tests about deferred reads were written on the default volume, which is write-through -- so every
    /// write in them was committed before the next call and the deferred path they name was never exercised.
    /// A write-back test that runs in write-through mode proves nothing about the mode.
    fn rw_write_back_volume_with_file() -> (crate::context::DeviceState, u32) {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        (state, ino)
    }

    fn read_back(volume: &crate::context::DeviceState, ino: u32, expect: &[u8], what: &str) {
        let mut buffer = alloc::vec![0u8; expect.len()];
        let read = read(volume, ino, 0, &mut buffer).expect("read back");
        assert_eq!(read, expect.len(), "{what}: short read");
        assert_eq!(buffer, expect, "{what}: the bytes did not survive");
    }

    /// **Durability means "after a flush", and this is what that has to guarantee.**  Write, flush, then
    /// mount the volume again from its bytes: a checkpoint that did not include the write would mount a tree
    /// without it, so this is the test that fails if the commit and the device flush get reversed.
    #[test]
    fn a_write_survives_a_flush_and_a_remount() {
        let (mut state, ino) = rw_volume_with_file();
        write(&mut state, ino, 0, b"after a flush", false).expect("write");
        flush(&mut state).expect("flush");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        assert!(
            fresh.inode(ino).is_ok(),
            "the inode must exist in the checkpoint after a flush, or the write was never committed"
        );
        read_back(&state, ino, b"after a flush", "flush");
    }

    /// A later write must not publish a checkpoint that predates another path's commit.
    ///
    /// Measured on ReactOS 2026-10-28: `perform::write` cached one writer on the state while every
    /// other mutating path (`create`, `remove`, `set_end_of_file`, `set_attributes`, `set_security`)
    /// opened its own.  A writer reads the checkpoint when it opens, so the cached one's next commit
    /// published a state that omitted everything those other paths had done -- and it **succeeded**,
    /// which is what made it silent.  The file's bytes stayed on disk in log blocks the checkpoint no
    /// longer referenced, so the content survived while the inode did not; the volume audit failed, and
    /// a second session took the root inode with it.
    ///
    /// This is the guest's own order with the driver stripped off: write, create, write again.
    #[test]
    fn a_later_write_does_not_publish_a_checkpoint_that_omits_an_earlier_create() {
        let (mut state, ino) = rw_volume_with_file();
        write(&mut state, ino, 0, b"A", false).expect("first write");

        let (action, step) =
            create::decide(FILE_OPEN_IF, 0, resolve(&state, "/later.txt").expect("resolve").0)
                .expect("a decision");
        create(&mut state, "/later.txt", action, step, 0).expect("create");

        write(&mut state, ino, 1, b"B", false).expect("second write");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        assert!(
            fresh.lookup_path("later.txt").is_ok(),
            "the file created between the two writes must still be in the checkpoint; a cached \
             writer commits a state that predates it"
        );
    }

    /// A clean shutdown must commit too: it is what `IRP_MJ_CLEANUP` ends in, and a write acknowledged before
    /// it is what a user closes an editor for.
    #[test]
    fn a_write_survives_a_clean_shutdown() {
        let (mut state, ino) = rw_volume_with_file();
        write(&mut state, ino, 0, b"after cleanup", false).expect("write");
        let mount = state.volume.mount.as_ref().expect("mounted");
        clean_shutdown(Mount::device_of(mount)).expect("clean shutdown");
        read_back(&state, ino, b"after cleanup", "clean shutdown");
    }

    /// The invariant that matters when nothing was flushed: the volume must still **mount**.  The data may be
    /// absent -- that is what write-back means -- but a mount that fails is corruption, and a user who never
    /// called flush must not lose the volume, only the unsaved write.
    #[test]
    fn an_unflushed_write_leaves_the_volume_mountable() {
        let (mut state, ino) = rw_volume_with_file();
        write(&mut state, ino, 0, b"never flushed", false).expect("write");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount))
            .expect("an unflushed write must not make the volume unmountable");
        // Whatever the checkpoint says about the inode, the volume reads consistently.
        let _ = fresh.inode(ino);
    }

    /// The path splitter, which every create depends on for its parent.
    #[test]
    fn a_path_splits_into_a_parent_and_a_name() {
        assert_eq!(split("/a/b"), Some(("/a", "b")));
        assert_eq!(split("/b"), Some(("/", "b")));
        assert_eq!(split("b"), Some(("/", "b")));
        assert_eq!(split("/a/b/"), Some(("/a", "b")), "a trailing separator is not a component");
        assert_eq!(split("/"), None, "the root has no name of its own");
        assert_eq!(split(""), None);
    }

    /// Resolving reports the three states a create decision needs, and a missing name is not an
    /// error.
    #[test]
    fn resolving_reports_the_three_states() {
        let mut state = state();
        assert_eq!(resolve(&state, "/").expect("the root"), (Presence::Directory, 3));
        assert_eq!(resolve(&state, "/dir").expect("a directory"), (Presence::Directory, resolve(&state, "/dir").unwrap().1));
        assert_eq!(resolve(&state, "/nope").expect("missing"), (Presence::Missing, 0));
        assert!(matches!(resolve(&state, "/dir").unwrap().0, Presence::Directory));
    }

    /// Creating a file, a directory, and opening what is there.
    #[test]
    fn a_create_carries_out_what_the_decision_said() {
        let mut state = state();
        // `FILE_OPEN_IF` with nothing there: create.
        let (action, step) = create::decide(FILE_OPEN_IF, 0, resolve(&state, "/new.txt").unwrap().0)
            .expect("a decision");
        assert_eq!(action, create::FILE_CREATED);
        let outcome = create(&mut state, "/new.txt", action, step, 0).expect("create");
        assert_eq!(outcome.action, create::FILE_CREATED);
        assert_eq!(
            resolve(&state, "/new.txt").expect("resolve").0,
            Presence::File,
            "and it is really there"
        );

        // A directory.
        let (action, step) = create::decide(FILE_OPEN_IF, FILE_DIRECTORY_FILE, resolve(&state, "/sub").unwrap().0)
            .expect("a decision");
        create(&mut state, "/sub", action, step, FILE_DIRECTORY_FILE).expect("mkdir");
        assert_eq!(resolve(&state, "/sub").unwrap().0, Presence::Directory);

        // `FILE_OPEN_IF` with something there: open, and nothing is written.
        let (action, step) = create::decide(FILE_OPEN_IF, 0, resolve(&state, "/new.txt").unwrap().0)
            .expect("a decision");
        assert_eq!(action, create::FILE_OPENED);
        let opened = create(&mut state, "/new.txt", action, step, 0).expect("open");
        assert_ne!(opened.ino, 0, "and it names the file that was there");
    }

    /// The request's `SL_CASE_SENSITIVE` decides whether a differently-cased name is the same file,
    /// and the stored spelling is what delete uses.
    ///
    /// Three facts, and each of them was wrong before the policy was threaded through: a sensitive
    /// create must not *open* an entry whose bytes differ (`Readme.TXT` and `readme.txt` are two
    /// files on an F2FS volume), a folding one must, and a delete under a folded handle must remove
    /// the **stored** name rather than the caller's spelling -- the writer is exact, so passing the
    /// caller's bytes through failed with `STATUS_OBJECT_NAME_NOT_FOUND` on the file it held.
    #[test]
    fn the_case_policy_decides_identity_and_delete_uses_the_stored_name() {
        let mut state = state();
        let created = create_with(
            &mut state,
            "/Readme.TXT",
            create::FILE_CREATED,
            Step::Create,
            0,
            CasePolicy::SENSITIVE,
        )
        .expect("a sensitive create");

        // The sensitive walk does not see it under another case; the folded one does.
        assert_eq!(
            resolve_with(&state, "/readme.txt", CasePolicy::SENSITIVE).unwrap().0,
            Presence::Missing
        );
        assert_eq!(
            resolve_with(&state, "/readme.txt", CasePolicy::DEFAULT).unwrap(),
            (Presence::File, created.ino)
        );

        // A sensitive delete of the other spelling must not touch it.
        assert_eq!(
            remove_with(&mut state, 3, b"readme.txt", CasePolicy::SENSITIVE),
            Err(status::STATUS_OBJECT_NAME_NOT_FOUND)
        );
        assert_eq!(resolve(&state, "/Readme.TXT").unwrap().0, Presence::File);

        // A folded delete names the entry in another case, and removes what is stored.
        remove_with(&mut state, 3, b"readme.txt", CasePolicy::DEFAULT).expect("folded delete");
        assert_eq!(
            resolve(&state, "/Readme.TXT").unwrap().0,
            Presence::Missing,
            "the stored entry is gone, not just the spelling the caller used"
        );
    }

    /// `:` is NT's stream separator, so a **new** name carrying one is refused rather than minted.
    ///
    /// The reference is fastfat: `FsRtlIsFatDbcsLegal` and `FsRtlIsAnsiCharacterLegalHpfs` both
    /// exclude `:`, so a create fails `STATUS_OBJECT_NAME_INVALID`.  The check is on the *name*, not
    /// the whole path: a rename target's `FILE_RENAME_INFORMATION` may still carry a `\??\D:`
    /// device prefix.  Reading an existing colon name is the other half, and is tested separately --
    /// refusing it would break the Linux round trip.
    #[test]
    fn stream_syntax_is_refused_when_it_would_mint_a_name() {
        let mut state = state();
        for path in ["/foo:bar", "/foo:", "/:bar"] {
            assert_eq!(
                create(&mut state, path, create::FILE_CREATED, Step::Create, 0),
                Err(status::STATUS_OBJECT_NAME_INVALID),
                "path {path}"
            );
        }
        let created = create(&mut state, "/plain", create::FILE_CREATED, Step::Create, 0)
            .expect("a plain name still creates");
        assert_eq!(
            rename(&mut state, 3, b"plain", 3, b"plain:stream", false),
            Err(status::STATUS_OBJECT_NAME_INVALID),
            "a rename target cannot mint a stream-shaped name"
        );
        assert_eq!(
            link(&mut state, created.ino, 3, b"plain:stream"),
            Err(status::STATUS_OBJECT_NAME_INVALID),
            "and neither can a link"
        );
        // The refusals did not remove or rename the file.
        assert_eq!(resolve(&state, "/plain").unwrap(), (Presence::File, created.ino));
    }

    /// A colon name a Linux driver made must still be **readable and removable** through NT.
    ///
    /// This is the round-trip requirement, and it is why the refusal above is limited to
    /// `Step::Create`: consuming a name another driver wrote is not the same as minting one this
    /// platform cannot spell.  Enumeration, lookup, open, rename-away and delete all work; only
    /// creating a *new* colon name is refused.
    #[test]
    fn a_linux_colon_name_round_trips_but_a_new_one_cannot_be_minted() {
        let mut state = volume_with_colon_name(b"linux:name");

        // Visible by the literal name, and openable -- the handle path a reader needs.
        assert_eq!(resolve(&state, "/linux:name").unwrap().0, Presence::File);
        let opened = create(&mut state, "/linux:name", create::FILE_OPENED, Step::Open, 0)
            .expect("open the existing colon name");
        assert_ne!(opened.ino, 0);

        // The enumeration filter treats the colon literally too, so a backup walk can name it.
        let mut buffer = alloc::vec![0u8; 4096];
        let listing = read_directory(
            &state,
            3,
            0,
            Some("linux:*"),
            &mut buffer,
            false,
            CasePolicy::DEFAULT,
        )
        .expect("list");
        assert!(listing.information > 0, "the literal colon name is reachable by pattern");

        // Replace is a modification of an existing entry, not a mint, so it is allowed as well.
        let replaced = create(&mut state, "/linux:name", create::FILE_OVERWRITTEN, Step::Replace, 0)
            .expect("replace the existing colon name");
        assert_eq!(replaced.ino, opened.ino);

        // Minting a new one is not.
        assert_eq!(
            create(&mut state, "/new:name", create::FILE_CREATED, Step::Create, 0),
            Err(status::STATUS_OBJECT_NAME_INVALID)
        );

        // And the name can be renamed to something NT can spell, then deleted.
        rename(&mut state, 3, b"linux:name", 3, b"spelled", false).expect("rename away");
        assert_eq!(resolve(&state, "/spelled").unwrap().0, Presence::File);
        remove(&mut state, 3, b"spelled").expect("delete");
        assert_eq!(resolve(&state, "/spelled").unwrap().0, Presence::Missing);
    }

    /// `FSCTL_FILE_LEVEL_TRIM` reaches compaction, and a volume with nothing stranded answers
    /// success without moving a block -- the button must not fail on a volume that is already tidy.
    #[test]
    fn retrim_compacts_and_reports_no_segments_on_a_clean_volume() {
        let mut state = state();
        let report = compact_volume(&mut state, 4).expect("retrim");
        assert_eq!(report.segments, 0, "nothing is stranded on a fresh volume");
        assert!(!report.reclaimed());
        assert_eq!(report.free_segments_before, report.free_segments_after);
    }

    /// The directory filter folds with the handle that asked for it.
    ///
    /// `FindFirstFile("*.TXT")` on a case-insensitive volume must find `Hello.TXT` and `hello.txt`
    /// alike; a handle opened with `SL_CASE_SENSITIVE` keeps the exact comparison.  The guest
    /// rounds missed this because every fixture name was lowercase, so the exact matcher passed by
    /// luck.
    #[test]
    fn the_directory_filter_folds_with_the_handles_policy() {
        let mut state = state();
        create(&mut state, "/Hello.TXT", 0, Step::Create, 0).expect("create");

        let mut folded = alloc::vec![0u8; 4096];
        let listing = read_directory(
            &state,
            3,
            0,
            Some("*.txt"),
            &mut folded,
            false,
            CasePolicy::DEFAULT,
        )
        .expect("list");
        assert!(listing.information > 0, "a folded filter finds Hello.TXT");

        let mut exact = alloc::vec![0u8; 4096];
        let none = read_directory(
            &state,
            3,
            0,
            Some("*.txt"),
            &mut exact,
            false,
            CasePolicy::SENSITIVE,
        )
        .expect("list");
        assert_eq!(none.information, 0, "a sensitive handle does not fold the pattern");
    }

    /// The volume bitmap's header is the FSCTL's, and a short buffer reports the size to allocate.
    #[test]
    fn the_volume_bitmap_has_the_fsctl_layout_and_reports_its_size() {
        let state = state();
        let mut out = alloc::vec![0u8; 65536];
        let needed = volume_bitmap(&state.volume, 0, &mut out).expect("bitmap");
        assert!(needed > 16, "the volume has blocks");
        assert_eq!(u64::from_le_bytes(out[..8].try_into().expect("start")), 0);
        let size = usize::try_from(u64::from_le_bytes(out[8..16].try_into().expect("size")))
            .expect("fits");
        assert_eq!(size, needed - 16);
        assert!(
            out[16..needed].iter().any(|b| *b != 0),
            "a formatted volume has live segments"
        );

        let mut small = [0u8; 8];
        assert_eq!(
            volume_bitmap(&state.volume, 0, &mut small),
            Err(status::STATUS_BUFFER_TOO_SMALL)
        );
        let reported =
            usize::try_from(u64::from_le_bytes(small[..8].try_into().expect("size"))).expect("fits");
        assert_eq!(reported, needed - 16, "the short answer names the buffer to allocate");
    }

    /// A non-zero `StartingLcn` is honoured: the header echoes it and the bitmap covers only the
    /// range from there, which is the input contract the `METHOD_NEITHER` arm copies.
    #[test]
    fn the_volume_bitmap_starts_where_the_caller_asks() {
        let state = state();
        let mut full = alloc::vec![0u8; 65536];
        let needed = volume_bitmap(&state.volume, 0, &mut full).expect("full bitmap");
        let mut from_eight = alloc::vec![0u8; 65536];
        let partial = volume_bitmap(&state.volume, 8, &mut from_eight).expect("partial bitmap");
        assert_eq!(
            u64::from_le_bytes(from_eight[..8].try_into().expect("start")),
            8,
            "StartingLcn is echoed, not normalised to zero"
        );
        assert!(partial <= needed, "a later start cannot need more bytes");
        let size = usize::try_from(u64::from_le_bytes(
            from_eight[8..16].try_into().expect("size"),
        ))
        .expect("fits");
        assert_eq!(size, partial - 16, "BitmapSize excludes the header");
        // The first full-buffer bit was segment 0; starting at 8 drops exactly its first byte.
        assert_eq!(&from_eight[16..partial], &full[17..needed - 8 + 8], "shifted by one byte");
    }

    /// The NT flag and the core's argument have opposite polarity, and the inversion is one place.
    ///
    /// Both carriers are checked: this kernel records the caller's intent as
    /// `FO_OPENED_CASE_SENSITIVE` on the file object (`ntoskrnl/io/iomgr/file.c:1139`) and does not
    /// set `SL_CASE_SENSITIVE`, so reading only the stack flag would fold for a caller that asked
    /// for exact.
    #[test]
    fn the_case_policy_is_nts_flag_inverted_once() {
        assert_eq!(
            CasePolicy::from_stack_flags(0),
            CasePolicy::DEFAULT,
            "no flag means fold"
        );
        assert_eq!(
            CasePolicy::from_stack_flags(crate::irp::SL_CASE_SENSITIVE),
            CasePolicy::SENSITIVE,
            "SL_CASE_SENSITIVE means exact"
        );
        assert_eq!(
            CasePolicy::from_request(0, true),
            CasePolicy::SENSITIVE,
            "the file object's flag means exact on its own"
        );
        assert_eq!(
            CasePolicy::from_request(crate::irp::SL_CASE_SENSITIVE, false),
            CasePolicy::SENSITIVE,
            "and so does the stack flag"
        );
        assert_eq!(CasePolicy::from_request(0, false), CasePolicy::DEFAULT);
        assert!(CasePolicy::DEFAULT.folds());
        assert!(!CasePolicy::SENSITIVE.folds());
        // The other create flags share the byte and must not be mistaken for this one.
        assert_eq!(
            CasePolicy::from_stack_flags(crate::irp::SL_OPEN_TARGET_DIRECTORY),
            CasePolicy::DEFAULT
        );
    }

    /// Overwriting a file truncates it; overwriting a *directory* that is not empty is refused with
    /// the status a caller expects, rather than truncating something that is not a file.
    #[test]
    fn a_replace_truncates_a_file_and_refuses_a_directory() {
        let mut state = state();
        // A file with content, then an overwrite.
        {
            let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
            create(&mut state, "/data.bin", action, step, 0).expect("create");
        }
        let (action, step) =
            create::decide(FILE_OVERWRITE_IF, 0, Presence::File).expect("a decision");
        assert_eq!(action, create::FILE_OVERWRITTEN);
        create(&mut state, "/data.bin", action, step, 0).expect("overwrite a file");

        // **A directory cannot be replaced at all**, and the validation rule is what says so:
        // `FILE_DIRECTORY_FILE` is legal only with CREATE, OPEN or OPEN_IF, so no replace
        // disposition can carry it.  That is the rule's meaning, and it is worth an assertion of
        // its own.
        for disposition in [FILE_OVERWRITE_IF, create::FILE_SUPERSEDE, create::FILE_OVERWRITE] {
            assert_eq!(
                create::decide(disposition, FILE_DIRECTORY_FILE, Presence::Directory),
                Err(status::STATUS_INVALID_PARAMETER),
                "disposition {disposition} must not replace a directory"
            );
        }
        // And the branch inside `perform` that a caller skipping the decision would reach is a
        // refusal rather than an attempt, because there is no legal request that produces it.
        assert_eq!(
            create(
                &mut state,
                "/dir",
                create::FILE_OVERWRITTEN,
                Step::Replace,
                FILE_DIRECTORY_FILE
            ),
            Err(status::STATUS_INVALID_PARAMETER)
        );
    }

    /// A parent that is not there, a parent that is not a directory, and a name too long are all
    /// refused before anything is written.
    #[test]
    fn impossible_parents_and_names_are_refused() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        assert_eq!(
            create(&mut state, "/nowhere/file", action, step, 0),
            Err(status::STATUS_OBJECT_PATH_NOT_FOUND)
        );
        // `/new.txt` is created first, so a create *under* it has a parent that is not a directory.
        create(&mut state, "/new.txt", action, step, 0).expect("create");
        assert_eq!(
            create(&mut state, "/new.txt/child", action, step, 0),
            Err(status::STATUS_NOT_A_DIRECTORY)
        );
        // **The root is opened, not created.**  A create that insists on making it is told it is
        // already there, and a plain open hands back the root -- which is the request `dir D:\`
        // starts with, and the one every later request on the handle depends on.
        assert_eq!(
            create(&mut state, "/", action, step, 0),
            Err(status::STATUS_OBJECT_NAME_COLLISION)
        );
        // `FILE_OPEN_IF` on something that exists opens it, which is the case `dir` sends.
        let (open_action, open_step) =
            create::decide(FILE_OPEN_IF, 0, Presence::Directory).unwrap();
        let root = create(&mut state, "/", open_action, open_step, 0).expect("the root opens");
        let (_, resolved) = super::resolve(&state, "/").expect("resolve the root");
        assert_eq!(root.ino, resolved, "the same inode the path resolves to");
        let long = alloc::format!("/{}", "x".repeat(300));
        assert_eq!(
            create(&mut state, &long, action, step, 0),
            Err(status::STATUS_NAME_TOO_LONG)
        );
    }

    /// A volume with no mount refuses rather than answering about a volume nobody attached.
    #[test]
    fn an_unmounted_volume_refuses() {
        let mut bare = crate::context::DeviceState::default();
        assert_eq!(resolve(&bare, "/"), Err(status::STATUS_NOT_IMPLEMENTED));
        assert_eq!(
            create(&mut bare, "/x", create::FILE_CREATED, Step::Create, 0),
            Err(status::STATUS_NOT_IMPLEMENTED)
        );
    }
    /// The facts a mount publishes come from the superblock, and the unit is the block.
    #[test]
    fn the_volume_facts_come_from_the_superblock() {
        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        let facts = facts_of(&device).expect("facts");
        assert_eq!(facts.total_units, 16384, "the volume is the image");
        assert_eq!(facts.total_units * 4096, 16384 * 4096, "and a unit is a 4096-byte block");
        // The free figure a caller prints is `available_units * sectors_per_unit * bytes_per_sector`;
        // whatever that product is, it must never exceed the volume itself.
        let free_bytes = facts.available_units * u64::from(facts.sectors_per_unit) * u64::from(facts.bytes_per_sector);
        assert!(
            free_bytes <= facts.total_units * 4096,
            "free {free_bytes} exceeds the volume's {} bytes",
            facts.total_units * 4096
        );
        assert!(facts.available_units > 0, "a fresh volume has free space");
        assert!(facts.available_units <= facts.total_units);
        // **The allocation unit is the geometry's, not a constant.**  A 512-byte-sector volume is eight
        // sectors to a block and a 4096-byte-sector one is a single sector; both are the same 4096 bytes,
        // so a caller's byte figure was right either way -- and the two fields it reads were not.
        assert_eq!(facts.bytes_per_sector, 512, "mkfs.f2fs's default sector");
        assert_eq!(facts.sectors_per_unit, 8, "eight 512-byte sectors complete a block");
        assert_eq!(
            facts.sectors_per_unit * facts.bytes_per_sector,
            4096,
            "an allocation unit is one 4 KiB block, whichever sector size completes it"
        );
        assert_eq!(facts.units_per_segment, 512, "log_blocks_per_seg is 9");
        assert_eq!(
            facts.available_units % u64::from(facts.units_per_segment),
            0,
            "the free figure is whole segments, so it is exactly `free_segments * units_per_segment`"
        );
        assert_eq!(
            facts.file_system_name,
            "F2FS".encode_utf16().collect::<Vec<u16>>(),
            "the name a caller sees"
        );
        assert_eq!(facts.component_name_limit, 255, "F2FS's name limit");
    }

    /// **A write moves the free space a volume query answers.**  The mount reads the SIT once; the
    /// figure must then follow the volume.  This is the host-side proof of the defect the guest showed as
    /// a `dir` that printed mount-time free space after the volume had been written to: the assertion is
    /// against the **checkpoint's own `free_segment_count`**, the number `dump.f2fs` reads, rather than
    /// against the driver's own arithmetic.
    #[test]
    fn a_write_moves_the_free_space_a_volume_query_answers() {
        use f2fs_core::checkpoint::Checkpoint;
        use f2fs_core::superblock::Superblock;

        let mut state = state();
        {
            let dev = Mount::device_of(state.volume.mount.as_ref().expect("mounted"));
            state.volume.facts = facts_of(dev).expect("facts");
        }
        let before = state.volume.facts.available_units;
        assert!(before > 0, "a fresh volume has free space");

        // Four megabytes is 1024 blocks -- two whole segments, more than the fixture's current segments
        // have free, so the allocator has to retire at least one and the number must move.
        let created = create(&mut state, "/free-space.bin", create::FILE_CREATED, Step::Create, 0)
            .expect("create");
        let data = alloc::vec![0x5au8; 4 * 1024 * 1024];
        write(&mut state, created.ino, 0, &data, true).expect("write");

        let dev = Mount::device_of(state.volume.mount.as_ref().expect("mounted"));
        let sb = Superblock::read(dev).expect("superblock");
        let ck = Checkpoint::read(dev, &sb).expect("checkpoint");
        let checkpoint_units =
            free_units(ck.raw.free_segment_count, state.volume.facts.units_per_segment);
        assert_eq!(
            state.volume.facts.available_units, checkpoint_units,
            "the figure a caller reads is the checkpoint's, after the write that moved it"
        );
        assert!(
            state.volume.facts.available_units < before,
            "four megabytes retired at least one segment (before {before}, after {})",
            state.volume.facts.available_units
        );
    }

    /// **A dismount owes the next boot a clean checkpoint.**  The setup dismounts the volume before
    /// staging the boot chain; acknowledging that without writing `CP_UMOUNT_FLAG` leaves a volume that
    /// was cleanly taken out of service looking crashed to the next mount.
    #[test]
    fn a_dismount_leaves_a_clean_checkpoint() {
        use f2fs_core::checkpoint::Checkpoint;
        use f2fs_core::superblock::Superblock;

        let mut state = state();
        create(&mut state, "/dismounted.txt", create::FILE_CREATED, Step::Create, 0)
            .expect("create");
        {
            // Mark it the way a mount does; the fixture's own commits are clean.
            let dev = Mount::device_of(state.volume.mount.as_ref().expect("mounted"));
            Writer::open(dev).expect("open").checkpoint(false).expect("mark dirty");
            let sb = Superblock::read(dev).expect("superblock");
            let before = Checkpoint::read(dev, &sb).expect("checkpoint");
            assert!(!before.is_umount(), "a written-to volume is dirty before the dismount");
        }

        dismount(&mut state).expect("dismount");

        let dev = Mount::device_of(state.volume.mount.as_ref().expect("mounted"));
        let sb = Superblock::read(dev).expect("superblock");
        let after = Checkpoint::read(dev, &sb).expect("checkpoint");
        assert!(after.is_umount(), "the dismount wrote the clean claim the next boot reads");
    }

    /// **A read inside a read must not panic on the cached mount.**
    ///
    /// The cache was a `RefCell` first, and a write that looked its inode up and then looked it up again
    /// inside the write's own work hit `RefCell already borrowed` -- a driver panic with the gate held,
    /// which on the installed volume hung the boot (measured: `PANIC ... RefCell already borrowed` at
    /// the paging file's first write, then a gate-wait flood).  The cache is a `Cell` now; this is the
    /// nesting that found it.
    #[test]
    fn a_nested_read_uses_the_cached_mount_without_panicking() {
        let mut state = state();
        let created = create(&mut state, "/nested.bin", create::FILE_CREATED, Step::Create, 0)
            .expect("create");
        // Warm the cache, then read from inside a read's callback.
        let outer = with_view(&state, |fs| fs.inode(created.ino).map(|_| ()).map_err(map_error));
        assert!(outer.is_ok());
        let nested = with_view(&state, |outer_fs| {
            let inner = with_view(&state, |inner_fs| Ok(inner_fs.inode(created.ino).is_ok()));
            Ok((outer_fs.inode(created.ino).is_ok(), inner.unwrap_or(false)))
        });
        assert_eq!(nested, Ok((true, true)));
    }

    /// **What one small read costs.**  The same counting device as the write benchmark, over 32 reads of
    /// 4 KiB.  A request that re-mounts the volume reads the superblock and the checkpoint every time, so
    /// the count shows how much of a read is the read itself.
    #[test]
    fn a_small_read_costs_a_mount_per_mode() {
        use core::cell::Cell;
        use f2fs_core::blockdev::VecDevice;
        use f2fs_core::error::IoError;
        use std::rc::Rc;

        struct Counting {
            inner: VecDevice,
            reads: Rc<Cell<u64>>,
            writes: Rc<Cell<u64>>,
        }
        impl f2fs_core::blockdev::BlockDevice for Counting {
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
                self.reads.set(self.reads.get() + 1);
                self.inner.read_block(block, buf)
            }
            fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
                self.writes.set(self.writes.get() + 1);
                self.inner.write_block(block, buf)
            }
            fn is_writable(&self) -> bool {
                true
            }
        }

        let device = VecDevice::zeroed(16384);
        format(&device, &FormatOptions::default()).expect("format");
        let reads = Rc::new(Cell::new(0));
        let writes = Rc::new(Cell::new(0));
        let counting = Counting { inner: device, reads: Rc::clone(&reads), writes: Rc::clone(&writes) };
        let mount = leak(Box::new(counting), 3).expect("mount");
        let mut state = crate::context::DeviceState {
            volume: with_mount(crate::serve::VolumeFacts::default(), mount),
            writer: None,
            open_counts: Default::default(),
            locks: Default::default(),
            inodes: Default::default(),
            notify: Default::default(),
            view: Default::default(),
        };
        let created = create(&mut state, "/bench.bin", create::FILE_CREATED, Step::Create, 0)
            .expect("create");
        write(&mut state, created.ino, 0, &vec![0x5au8; 64 * 1024], true).expect("write");
        reads.set(0);
        writes.set(0);
        for i in 0..32u64 {
            let mut buffer = alloc::vec![0u8; 4096];
            read(&state, created.ino, i * 4096, &mut buffer).expect("read");
        }
        std::println!(
            "32 x 4 KiB reads: {} block reads / {} block writes",
            reads.get(),
            writes.get()
        );
    }

    /// **What one small write costs.**  Counts the block I/O a workload of 32 half-kilobyte writes
    /// issues in each write mode, so the device amplification of the commit policy is visible as a number
    /// instead of a feeling.  The counts are the metric a real disk pays: a write-through request opens a
    /// writer (a checkpoint read) and publishes a checkpoint, so the per-write cost is what the guest was
    /// spending its time on during the installer's registry phase.
    #[test]
    fn a_small_write_costs_a_checkpoint_per_mode() {
        use core::cell::Cell;
        use f2fs_core::blockdev::VecDevice;
        use f2fs_core::error::IoError;
        use std::rc::Rc;

        struct Counting {
            inner: VecDevice,
            reads: Rc<Cell<u64>>,
            writes: Rc<Cell<u64>>,
        }
        impl f2fs_core::blockdev::BlockDevice for Counting {
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read_block(&self, block: u64, buf: &mut [u8]) -> core::result::Result<(), IoError> {
                self.reads.set(self.reads.get() + 1);
                self.inner.read_block(block, buf)
            }
            fn write_block(&self, block: u64, buf: &[u8]) -> core::result::Result<(), IoError> {
                self.writes.set(self.writes.get() + 1);
                self.inner.write_block(block, buf)
            }
            fn is_writable(&self) -> bool {
                true
            }
        }

        fn run(mode: crate::context::WriteMode, count: u64) -> (u64, u64) {
            let device = VecDevice::zeroed(16384);
            format(&device, &FormatOptions::default()).expect("format");
            let reads = Rc::new(Cell::new(0));
            let writes = Rc::new(Cell::new(0));
            let counting = Counting { inner: device, reads: Rc::clone(&reads), writes: Rc::clone(&writes) };
            let mount = leak(Box::new(counting), 3).expect("mount");
            let mut state = crate::context::DeviceState {
                volume: with_mount(crate::serve::VolumeFacts::default(), mount),
                writer: None,
                open_counts: Default::default(),
                locks: Default::default(),
                inodes: Default::default(),
                notify: Default::default(),
            view: Default::default(),
            };
            state.volume.write_mode = mode;
            let created = create(&mut state, "/bench.bin", create::FILE_CREATED, Step::Create, 0)
                .expect("create");
            reads.set(0);
            writes.set(0);
            for i in 0..count {
                write(&mut state, created.ino, i * 512, &[0xabu8; 512], false).expect("write");
            }
            if mode == crate::context::WriteMode::WriteBack {
                flush(&mut state).expect("flush");
            }
            (reads.get(), writes.get())
        }

        let (open_reads, open_writes) = run(crate::context::WriteMode::WriteThrough, 1);
        let (read_through, write_through) = run(crate::context::WriteMode::WriteThrough, 32);
        let (read_back, write_back) = run(crate::context::WriteMode::WriteBack, 32);
        std::println!(
            "512-byte writes: 1 write-through write {open_reads} reads / {open_writes} writes; \
             32 write-through {read_through} / {write_through}; 32 write-back {read_back} / {write_back}"
        );
        assert!(
            write_through > write_back * 2,
            "a checkpoint per write must cost more device writes than one deferred commit \
             (through {write_through}, back {write_back})"
        );
    }

    /// The arithmetic a volume query answers with, isolated: whole segments, and the **live** count is
    /// what a write must move.
    #[test]
    fn free_space_is_whole_segments_and_follows_the_writer() {
        assert_eq!(free_units(0, 512), 0);
        assert_eq!(free_units(1, 512), 512);
        assert_eq!(free_units(458, 512), 234_496, "the installed volume's SIT count");
        assert_eq!(free_units(458, 512) * 4096, 960_495_616, "the bytes `dir` printed once fixed");
    }

    /// The root has no readable parent, so the alternate name cannot be derived -- and that must
    /// not fail the query.  Regression measured on the live guest: `dir C:\\` and
    /// `GetVolumeInformation` returned `STATUS_OBJECT_NAME_NOT_FOUND` while a file under the root
    /// still opened, because `file_facts` propagated the root-parent lookup error.
    #[test]
    fn facts_for_the_root_are_served_without_an_alternate_name() {
        let state = state();
        let facts = file_facts(&state, 3).expect("the root's facts must be served");
        assert!(facts.short_name.is_empty(), "the root has no parent dentry");
        assert_eq!(facts.index, 3, "the inode number is still reported");
    }

    /// A file's facts come from its inode, and a file that was just created has them.
    #[test]
    fn a_files_facts_come_from_its_inode() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        let outcome = create(&mut state, "/facts.bin", action, step, 0).expect("create");
        let facts = file_facts(&state, outcome.ino).expect("facts");
        assert_eq!(facts.index, u64::from(outcome.ino), "the file id is the inode number");
        assert_eq!(facts.standard.end_of_file, 0, "a new file is empty");
        assert_eq!(facts.standard.number_of_links, 1);
        assert_eq!(facts.standard.directory, 0, "and it is not a directory");
        // **The name is a path, so it starts with a separator.**  A bare `facts.bin` is what the
        // I/O manager's name query refuses with `STATUS_OBJECT_PATH_INVALID`, and the audit path
        // (`SeInitializeProcessAuditName`) turns that into a kernel assertion -- measured on the
        // guest when `smss.exe` was created from this volume.  `IRP_MJ_CREATE` replaces this with
        // the whole resolved path; this is the fallback for a handle that was not opened by path.
        assert_eq!(
            facts.name,
            crate::dirquery::name_utf16(b"\\facts.bin"),
            "the name travels with the inode, as a volume-relative path"
        );
    }

    /// Verification compares the volume's UUID, which is what media changes.
    #[test]
    fn verification_notices_a_different_volume() {
        // Two volumes, each with its own UUID.
        // Explicit UUIDs, because the default is all zeroes -- which is itself a finding: two
        // volumes formatted by this project share an identity, and `verify` exists to notice when
        // the volume under a device is *not* the one mounted.  See the uuid note in
        // docs/verification.md.
        let one = VecDevice::zeroed(16384);
        format(&one, &FormatOptions { uuid: [1u8; 16], ..FormatOptions::default() }).expect("format");
        let two = VecDevice::zeroed(16384);
        format(&two, &FormatOptions { uuid: [2u8; 16], ..FormatOptions::default() }).expect("format");
        let uuid_of = |device: &VecDevice| {
            f2fs_core::superblock::Superblock::read(device)
                .expect("a superblock")
                .raw
                .uuid
        };
        assert_ne!(uuid_of(&one), uuid_of(&two), "two formats differ in their UUID");

        let first_uuid = uuid_of(&one);
        let mounted = leak(Box::new(one), 3).expect("a mount");
        assert_eq!(verify(&mounted), Ok(()), "the volume under it is the one mounted");

        // A mount carrying the *first* volume's UUID while the device holds the second is what a
        // media change looks like: the same device object, a different volume behind it.
        // SAFETY: leaked on purpose, exactly as the mount path does.
        let stale = unsafe { Mount::new(Box::into_raw(Box::new(two)), 3, first_uuid) };
        assert_eq!(verify(&stale), Err(status::STATUS_WRONG_VOLUME));
    }

    /// NT's wildcards, including the cases that make a naive matcher wrong.
    #[test]
    fn wildcards_match_the_way_nt_says() {
        let fold = CasePolicy::DEFAULT;
        let exact = CasePolicy::SENSITIVE;
        assert!(matches("*", "anything", fold));
        assert!(matches("*", "", fold), "the empty name is matched by a bare star");
        assert!(matches("*.txt", "notes.txt", fold));
        assert!(!matches("*.txt", "notes.txt.bak", fold));
        assert!(matches("a?c", "abc", fold));
        assert!(!matches("a?c", "ac", fold));
        assert!(!matches("a?c", "abbc", fold));
        // A `?` and a `*` together, and the backtracking case that a greedy matcher gets wrong.
        assert!(matches("a*b*c", "aXXbYYc", fold));
        assert!(matches("a*b*c", "abc", fold));
        assert!(!matches("a*b*c", "aXXbYY", fold));
        assert!(matches("*b*", "b", fold));
        assert!(matches("a*a*a*", "aaaa", fold));
        assert!(!matches("a*a*a*b", "aaaa", fold));
        // **The filter follows the same policy as lookup.**  A folding volume (the default, because
        // this driver does not advertise `FILE_CASE_SENSITIVE_SEARCH`) must match `*.TXT` against
        // `notes.txt` -- the previous exact matcher missed it while the open succeeded, so `dir`
        // returned fewer names than the caller could open.  A handle opened with
        // `SL_CASE_SENSITIVE` keeps the exact comparison.
        assert!(matches("*.TXT", "notes.txt", fold), "a folded pattern finds another case");
        assert!(matches("readme.t?t", "README.TXT", fold));
        assert!(!matches("*.TXT", "notes.txt", exact), "the sensitive handle stays exact");
        assert!(matches("Notes.txt", "Notes.txt", exact));
        // A pattern that is not a wildcard is an ordinary comparison.
        assert!(matches("name", "name", fold));
        assert!(!matches("name", "name2", fold));

        // The legacy codes NT actually sends.  ReactOS's `find.c` rewrites every pattern into these, so a
        // `dir` arrives as `<` -- and matching it literally matched nothing (zero records,
        // STATUS_NO_SUCH_FILE), which is why `dir` died on a directory that enumerated correctly.
        assert!(matches("<", "anything", fold), "`<` is `*`");
        assert!(matches("<", "", fold));
        assert!(matches("<\"txt", "hello.txt", fold), "`*.txt` arrives as `<` + `\"` + `txt`");
        assert!(!matches("<\"txt", "hello.txt.bak", fold));
        assert!(matches(">", "a", fold), "`>` is `?`, one character");
        assert!(!matches(">", "ab", fold));
        assert!(matches("h>.txt", "h1.txt", fold));
        assert!(matches("\"txt", ".txt", fold), "`\"` is a dot");
        // And the codes compose with the real wildcards.
        assert!(matches("h<.txt", "hello.txt", fold));
    }

    /// Reading a file: the whole thing, a window into it, past its end, and the two refusals.
    #[test]
    fn reading_a_file_follows_its_offsets_and_its_end() {
        let mut state = state();
        // Long enough to leave the inline and single-block paths: the CLI's own test uses this size
        // for the same reason.
        let content: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        // Written through the same writer the create handler uses, so the read is tested against
        // data this project produced rather than against a fixture's.
        let ino = {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let mut writer = Writer::open(mount.device()).expect("writer");
            let ino = writer
                .create_file(3, b"payload.bin", &content)
                .expect("create with content");
            writer.commit().expect("commit");
            ino
        };

        // The whole file.
        let mut buffer = vec![0u8; content.len()];
        let got = read(&state, ino, 0, &mut buffer).expect("read");
        assert_eq!(got, content.len(), "a whole-file read returns its length");
        assert_eq!(buffer, content, "and its bytes");

        // A window into it, at an offset that is not a block boundary.
        let mut window = vec![0u8; 100];
        assert_eq!(read(&state, ino, 4097, &mut window).expect("read"), 100);
        assert_eq!(window, content[4097..4197]);

        // At the end: nothing left is not a failure.
        assert_eq!(read(&state, ino, content.len() as u64, &mut window).expect("at eof"), 0);
        assert_eq!(read(&state, ino, 999_999, &mut window).expect("past eof"), 0);

        // A directory is not a byte stream.
        assert_eq!(
            read(&state, 3, 0, &mut window),
            Err(status::STATUS_INVALID_DEVICE_REQUEST)
        );
    }

    /// A volume with no mount refuses, as everywhere else.
    #[test]
    fn reading_without_a_mount_refuses() {
        let mut bare = crate::context::DeviceState::default();
        assert_eq!(read(&bare, 1, 0, &mut [0u8; 4]), Err(status::STATUS_NOT_IMPLEMENTED));
    }

    /// A write round-trips through the read path, extends a file, and leaves a hole where one is
    /// asked for -- the three cases a caller distinguishes.
    #[test]
    fn writing_a_file_round_trips_and_extends() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        let outcome = create(&mut state, "/w.bin", action, step, 0).expect("create");

        // A write into the empty file.
        assert_eq!(write(&mut state, outcome.ino, 0, b"hello", false).expect("write"), 5);
        // An extending write, past the end, which leaves a hole between.
        assert_eq!(
            write(&mut state, outcome.ino, 5 + 4096, b"tail", false).expect("extend"),
            4
        );

        let mut buf = [0u8; 5];
        assert_eq!(read(&state, outcome.ino, 0, &mut buf).expect("read"), 5);
        assert_eq!(&buf, b"hello");
        let mut tail = [0u8; 4];
        assert_eq!(read(&state, outcome.ino, 5 + 4096, &mut tail).expect("read tail"), 4);
        assert_eq!(&tail, b"tail");
        // The hole reads as zeros rather than failing.  It lies between the five bytes written at
        // offset 0 and the four written at 4101, so it is read *where it is* -- reading at 4096
        // runs into the tail, which is what a first version of this test did.
        let mut gap = [0xFFu8; 16];
        read(&state, outcome.ino, 100, &mut gap).expect("read hole");
        assert!(gap.iter().all(|b| *b == 0), "the hole reads as zeros: {gap:?}");
    }

    /// **The guest's exact sequence, through the handler**: create (which commits), a deferred write, then
    /// `SetEndOfFile` on the length that write gave the file, then a read back.
    ///
    /// The damage this sequence caused was measured on ReactOS and reproduced on the host, but the guard that
    /// *discriminates* lives in the core: `Writer::end_of_file` re-reads the length through the session, so this
    /// handler can no longer get it wrong by looking at a fresh mount first (tried: pre-reading `mount.open()`
    /// here still passes, because the core ignores that number).  That is the point of putting the rule there.
    /// This test pins the behaviour through the handler; `an_end_of_file_at_the_current_length_keeps_a_deferred
    /// _payload` in `f2fs-core` pins the mechanism, and fails when the decision reads a fresh mount.
    #[test]
    fn an_end_of_file_after_a_deferred_write_keeps_the_payload() {
        let (mut state, ino) = rw_write_back_volume_with_file();
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        // `false` is a plain data write, which write-back defers.
        assert_eq!(write(&mut state, ino, 0, &payload, false).expect("write"), 4096);
        // The size the session knows, asked for back: this must be a no-op, not an extension.
        set_end_of_file(&mut state, ino, 4096).expect("set the length it already has");
        read_back(&state, ino, &payload, "a deferred payload after an end-of-file");
    }

    /// Extending is the case where zeros are the right answer, so it has to keep working now that the
    /// decision reads through the session.
    #[test]
    fn an_end_of_file_past_a_deferred_write_extends_with_zeros() {
        let (mut state, ino) = rw_write_back_volume_with_file();
        let payload: alloc::vec::Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(write(&mut state, ino, 0, &payload, false).expect("write"), 4096);
        set_end_of_file(&mut state, ino, 8192).expect("extend");

        let mut both = alloc::vec![0u8; 8192];
        assert_eq!(read(&state, ino, 0, &mut both).expect("read back"), 8192);
        assert_eq!(&both[..4096], &payload[..], "the extension must not touch the payload");
        assert!(both[4096..].iter().all(|b| *b == 0), "the extension is zeros");
    }

    /// **Two deferred writes to one file, then a read.**  Each write buffers a NAT entry for the inode, and the
    /// session's view used to search them forwards, so it resolved the inode to its state after the *first* write:
    /// the reader saw the older length and the older addresses.  Measured on ReactOS as `size-65537.bin` failing
    /// its readback while every single-call file passed, and as every multi-block file failing the copy-out phase,
    /// which writes in 4096-byte chunks.
    #[test]
    fn a_second_deferred_write_is_visible_to_the_next_read() {
        let (mut state, ino) = rw_write_back_volume_with_file();
        assert_eq!(write(&mut state, ino, 0, b"first", false).expect("first write"), 5);
        assert_eq!(write(&mut state, ino, 5, b"second", false).expect("second write"), 6);
        read_back(&state, ino, b"firstsecond", "two deferred writes");
    }

    /// **A file that was created empty and then written is not 0 bytes to a query.**  `FileFacts` is captured
    /// when the handle is opened, so serving `EndOfFile` from that snapshot answered 0 for the life of the
    /// handle -- measured on ReactOS as `GetFileSizeEx` returning 0 on every file in both write modes, while the
    /// copies stayed byte-exact because the write path sets `i_size` on the volume.  `query_information` now
    /// re-asks this function for the classes that carry a size, and this is the function it re-asks.
    #[test]
    fn file_facts_report_the_size_a_deferred_write_gave_the_file() {
        let (mut state, ino) = rw_write_back_volume_with_file();
        assert_eq!(file_facts(&state, ino).expect("facts first").standard.end_of_file, 0);
        write(&mut state, ino, 0, b"hello", false).expect("write");
        assert_eq!(
            file_facts(&state, ino).expect("facts after").standard.end_of_file,
            5,
            "a query must report the length the write gave the file, not the length at create"
        );
    }

    /// **`FileAllocationInformation` is acknowledged, and a directory is not.**  ReactOS's `SetEndOfFile` sends
    /// this class *after* the end-of-file request, so refusing it made every `SetEndOfFile` fail with win32=87
    /// while the request that did the work had succeeded.  The reservation it asks for is not performed -- this
    /// driver allocates on write -- and the test says only what is true: the class is accepted for a file, and a
    /// directory is still refused the way every mutating request refuses one.
    #[test]
    fn an_allocation_request_is_acknowledged_for_a_file_and_refused_for_a_directory() {
        let (mut state, ino) = rw_volume_with_file();
        acknowledge_allocation(&mut state, ino, 8192).expect("a file's allocation request is acknowledged");
        // The file is untouched: no length was set and no block was allocated for a request that reserves nothing.
        assert_eq!(file_facts(&state, ino).expect("facts").standard.end_of_file, 0, "the length is unchanged");
        assert_eq!(
            acknowledge_allocation(&mut state, 3, 8192),
            Err(status::STATUS_INVALID_DEVICE_REQUEST),
            "a directory has no allocation to set"
        );
        let mut bare = crate::context::DeviceState::default();
        assert_eq!(
            acknowledge_allocation(&mut bare, 1, 8192),
            Err(status::STATUS_NOT_IMPLEMENTED),
            "no mount, no allocation"
        );
    }

    /// The two refusals: a directory, and a volume with no mount.
    #[test]
    fn writing_refuses_what_it_cannot_write() {
        let mut state = state();
        assert_eq!(
            write(&mut state, 3, 0, b"x", false),
            Err(status::STATUS_INVALID_DEVICE_REQUEST),
            "a directory is not a byte stream"
        );
        let mut bare = crate::context::DeviceState::default();
        assert_eq!(
            write(&mut bare, 1, 0, b"x", false),
            Err(status::STATUS_NOT_IMPLEMENTED),
            "no mount, no write"
        );
    }

    /// Setting the end of a file shrinks it and extends it, and both are visible to a reader.
    #[test]
    fn setting_the_end_of_file_shrinks_and_extends() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        let outcome = create(&mut state, "/eof.bin", action, step, 0).expect("create");
        write(&mut state, outcome.ino, 0, b"hello world", false).expect("write 11 bytes");

        // Shrink to five: the core's truncate is exactly this.
        set_end_of_file(&mut state, outcome.ino, 5).expect("shrink");
        let mut buf = [0u8; 16];
        assert_eq!(read(&state, outcome.ino, 0, &mut buf).expect("read"), 5);
        assert_eq!(&buf[..5], b"hello");

        // Extend: the bytes between are zeros, written for real.
        set_end_of_file(&mut state, outcome.ino, 5000).expect("extend");
        let mut tail = [0xFFu8; 16];
        let n = read(&state, outcome.ino, 4990, &mut tail).expect("read tail");
        assert_eq!(n, 10);
        // Only the bytes the read filled: the rest of the buffer is the sentinel, untouched.  This
        // is the third test in this project whose assertion covered a window wider than the read.
        assert!(tail[..n].iter().all(|b| *b == 0), "the extension is zeros: {:?}", &tail[..n]);

        // And a directory cannot have its end set.
        assert_eq!(
            set_end_of_file(&mut state, 3, 0),
            Err(status::STATUS_INVALID_DEVICE_REQUEST)
        );
    }

    /// **`SetFileTime` reaches the inode**, which it did not before: there was no `FileBasicInformation` arm
    /// at all, so both `SetFileTime` and `SetFileAttributes` answered `STATUS_INVALID_INFO_CLASS` (win32=87)
    /// and `CopyFileW` -- which preserves timestamps -- failed with them.
    #[test]
    fn a_basic_information_request_sets_the_times() {
        let (mut state, ino) = rw_volume_with_file();
        let mut buffer = [0u8; crate::measured::BASIC_SIZE];
        let at = |buffer: &mut [u8; crate::measured::BASIC_SIZE], offset: usize, ticks: i64| {
            buffer[offset..offset + 8].copy_from_slice(&ticks.to_le_bytes());
        };
        // NT's "leave alone" is zero, so only the write and access times are named here.
        at(&mut buffer, crate::measured::BASIC_ACCESS, crate::info::nt_time(11_000));
        // A write time with a fraction, so the round trip covers the nanosecond field too.
        at(
            &mut buffer,
            crate::measured::BASIC_WRITE,
            crate::info::nt_time_with_nanos(22_000, 123_456_700),
        );
        set_basic(&mut state, ino, &buffer).expect("SetFileTime");
        let facts = file_facts(&state, ino).expect("facts");
        assert_eq!(
            facts.basic.last_write_time,
            crate::info::nt_time_with_nanos(22_000, 123_456_700),
            "the write time a caller set must come back from a query, to the nanosecond"
        );
        assert_eq!(facts.basic.last_access_time, crate::info::nt_time(11_000), "and the access time");
        // The change time it did not name must not have been rewritten from the zero.
        assert_ne!(
            facts.basic.change_time,
            crate::info::nt_time(0),
            "a zero means 'leave it alone', not 1601"
        );
        // A buffer too short to hold the structure is refused before it is read.
        assert_eq!(
            set_basic(&mut state, ino, &[0u8; 8]),
            Err(status::STATUS_INVALID_PARAMETER)
        );
    }

    /// Removing a name takes it out of its parent, and the filesystem says so afterwards.
    #[test]
    fn removing_a_name_takes_it_out_of_the_directory() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        let outcome = create(&mut state, "/gone.bin", action, step, 0).expect("create");
        assert_eq!(resolve(&state, "/gone.bin").expect("resolve").0, Presence::File);

        remove(&mut state, 3, b"gone.bin").expect("remove");
        assert_eq!(
            resolve(&state, "/gone.bin").expect("resolve").0,
            Presence::Missing,
            "the name is gone from the root"
        );
        // **The inode outlives the name, on purpose.**  NT may still hold a handle to it, so the
        // delete records it on the checkpoint's orphan list instead of freeing it; a read through
        // the old ino keeps working, which is exactly what an open handle needs.
        let mut buf = [0u8; 4];
        assert!(
            read(&state, outcome.ino, 0, &mut buf).is_ok(),
            "a handle opened before the delete still reads"
        );
        // The next writer open replays the list: the inode is freed and the commit publishes it.
        //
        // **The session is dropped first because this writer is opened behind the driver's back.**  A live
        // driver holds one writer for the mount (that is what makes writes cheap: opening one costs 53
        // block reads), so a second writer is a test-only shape; dropping the session is what a dismount
        // would do, and it is what makes the driver mount the published checkpoint again.
        state.writer = None;
        {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let mut w = f2fs_core::Writer::open(Mount::device_of(mount)).expect("writer");
            w.commit().expect("replay and publish");
        }
        invalidate_view(&state);
        assert_eq!(
            read(&state, outcome.ino, 0, &mut buf),
            Err(status::STATUS_OBJECT_NAME_NOT_FOUND),
            "after replay the inode is gone"
        );
    }

    /// **`RemoveDirectoryW` reaches `rmdir`, and a full directory is told so.**
    ///
    /// The core has had `Writer::rmdir` all along -- emptiness, the parent's link, the directory's blocks --
    /// and nothing in the driver called it: `remove` went straight to `unlink`, which refuses a directory,
    /// so every `RemoveDirectory` failed with win32=1.  The read-write probe measured it twice (the directory
    /// still held a file, then it did not).  The two statuses matter as much as the removal: an empty
    /// directory goes, and a full one answers `STATUS_DIRECTORY_NOT_EMPTY`, which is what tells a caller to
    /// empty it rather than to give up.
    #[test]
    fn removing_a_directory_empties_the_tree_or_says_why_it_cannot() {
        let mut state = state();
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        let dir = create(&mut state, "/sub", action, step, crate::create::FILE_DIRECTORY_FILE)
            .expect("mkdir")
            .ino;
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).unwrap();
        create(&mut state, "/sub/inside.txt", action, step, 0).expect("create inside");

        assert_eq!(
            remove(&mut state, 3, b"sub"),
            Err(status::STATUS_DIRECTORY_NOT_EMPTY),
            "a directory that still holds a name must not be removed"
        );
        assert_eq!(resolve(&state, "/sub").expect("resolve").0, Presence::Directory, "and it is untouched");

        remove(&mut state, dir, b"inside.txt").expect("remove the file inside");
        remove(&mut state, 3, b"sub").expect("remove the now-empty directory");
        assert_eq!(
            resolve(&state, "/sub").expect("resolve").0,
            Presence::Missing,
            "the directory is gone"
        );
    }

    /// **An uncommitted write does not survive a remount**, measured here rather than assumed, because the
    /// whole shape of write-back depends on it: if the mount replayed the writer's log, write-back would be a
    /// delayed commit; it does not, so write-back needs a read view over the live writer.
    #[test]
    fn an_uncommitted_write_is_NOT_replayed_by_the_next_mount() {
        use f2fs_core::blockdev::VecDevice;

        let dev = VecDevice::zeroed(16384);
        f2fs_core::format(&dev, &f2fs_core::FormatOptions::default()).unwrap();
        let ino = {
            let mut writer = Writer::open(&dev).expect("open");
            let ino = writer.create_file(3, b"probe", b"").expect("create");
            writer.write_at(ino, 0, b"replay me").expect("write");
            // No commit: the writer is dropped here, which is exactly what a crashed or unflushed session is.
            ino
        };

        let fs = f2fs_core::F2fs::mount(&dev).expect("mount");
        // Measured, and it decides the write-back design: an uncommitted write is **gone** on the next mount,
        // so `F2fs::mount` does not replay a writer's log and write-back cannot rest on a delayed commit.  It
        // needs a read view over the live writer, which is the work this test exists to justify.
        assert!(
            fs.inode(ino).is_err(),
            "the log WAS replayed: write-back could then be a delayed commit alone, and this test should be \
             replaced by one that asserts the data"
        );
    }

    /// **The objective's second ordering case: write, cleanup, remount.**  `IRP_MJ_CLEANUP` is what NT sends
    /// when a handle closes, and a caller that wrote and closed -- without ever calling `FlushFileBuffers` --
    /// expects the data to be there.  Write-back makes that a commit at cleanup rather than at write.
    #[test]
    fn a_write_back_write_survives_cleanup_and_a_remount() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        write(&mut state, ino, 0, b"closed handle", false).expect("write");
        cleanup(&mut state).expect("cleanup commits");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("the closed handle's write must be in the checkpoint");
        let mut buf = alloc::vec![0u8; 13];
        let n = fresh.read(&inode, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"closed handle", "cleanup must publish what write-back left in the log");
    }

    /// **`FILE_WRITE_THROUGH`'s promise**: a write that returns has been committed, so it survives a remount
    /// with no flush in between.  This is the mode NT uses for metadata it cannot afford to lose.  It is no
    /// longer the default -- write-back is, because commit-per-write measured 0.8 MB/s -- so the mode is set
    /// explicitly here: the test is about the promise, not about what an unconfigured mount picks.
    #[test]
    fn a_write_through_write_survives_without_a_flush() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteThrough;
        write(&mut state, ino, 0, b"through", false).expect("write");
        // Deliberately no flush.
        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        assert!(
            fresh.inode(ino).is_ok(),
            "a write-through write must be in the checkpoint when the write returns"
        );
        read_back(&state, ino, b"through", "write-through");
    }

    /// **Write-back's promise**: the write is visible to a reader *now* -- through the live view, which is
    /// what makes this mode usable rather than merely faster -- and durable after a flush.
    #[test]
    fn a_write_back_write_is_visible_before_it_is_durable() {
        let (mut state, ino) = rw_volume_with_file();
        assert_eq!(
            state.volume.write_mode,
            crate::context::WriteMode::WriteBack,
            "write-back is the default an unconfigured mount gets"
        );
        write(&mut state, ino, 0, b"pending", false).expect("write");

        // Visible before any commit: this read goes through `Writer::view()`, because a fresh mount cannot
        // see an uncommitted write (measured: `an_uncommitted_write_is_NOT_replayed_by_the_next_mount`).
        read_back(&state, ino, b"pending", "write-back, unflushed");

        flush(&mut state).expect("flush");
        read_back(&state, ino, b"pending", "after flush");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        assert!(fresh.inode(ino).is_ok(), "after a flush the checkpoint must carry it");
    }

    /// **What write-back gives up**, stated as a test: a write that is never flushed is gone after a remount.
    /// The volume must still **mount** -- losing unsaved data is the contract, losing the volume is corruption
    /// -- and the data's absence is asserted rather than tolerated, so a future change that quietly starts
    /// reporting it as durable fails here.
    #[test]
    fn an_unflushed_write_back_write_is_absent_but_the_volume_mounts() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        write(&mut state, ino, 0, b"never flushed", false).expect("write");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount))
            .expect("an unflushed write must not make the volume unmountable");
        // The inode was created by the fixture and committed, so it exists; the *write* is what is missing.
        if let Ok(inode) = fresh.inode(ino) {
            let mut buf = alloc::vec![0u8; 13];
            if let Ok(n) = fresh.read(&inode, 0, &mut buf) {
                assert_ne!(&buf[..n], b"never flushed", "unflushed data must not claim to be durable");
            }
        }
    }

    /// A flush reaches the device, and refuses without a mount.
    #[test]
    fn flushing_reaches_the_volume() {
        let mut state = state();
        flush(&mut state).expect("flush a mounted volume");
        let mut bare = crate::context::DeviceState::default();
        assert_eq!(flush(&mut bare), Err(status::STATUS_NOT_IMPLEMENTED));
    }

    /// A filtered enumeration walks only the matches, and the cursor counts *them*.
    ///
    /// Measured on ReactOS: `dir D:\*.txt` on a root with four matching files returned **seven**
    /// records with a duplicate, because `from` was compared against entries *iterated* while
    /// `next_cursor` advanced by records *written* -- so a filter that skipped `.` and `..` left the
    /// cursor one behind, and the entry at index 1 came back twice.  `from` is now a position in the
    /// filtered sequence, which is the sequence the caller is being shown.
    #[test]
    fn a_filtered_enumeration_walks_only_the_matches_and_the_cursor_counts_them() {
        let mut state = state();
        // Three more names, two of which the pattern below matches.
        for name in ["alpha.log", "beta.log", "gamma.dat"] {
            let (action, step) =
                crate::create::decide(FILE_OPEN_IF, 0, resolve(&state, &format!("/{name}")).expect("resolve").0)
                    .expect("a decision");
            create(&mut state, &format!("/{name}"), action, step, 0).expect("create");
        }

        // The filtered list, one record at a time: exactly the two `.log` names, no duplicates, and the
        // third call is the end of the enumeration rather than a repeat.
        let mut seen_names = Vec::new();
        let mut cursor = 0u32;
        for _ in 0..3 {
            let mut buffer = alloc::vec![0u8; 16384];
            let listing = read_directory(&state, 3, cursor, Some("*.log"), &mut buffer, true, CasePolicy::DEFAULT)
                .expect("filtered listing");
            if listing.information == 0 {
                assert_eq!(listing.status, status::STATUS_NO_MORE_FILES, "the end is a status, not silence");
                break;
            }
            // The one record's name, which is what the caller sees.
            let name_len = u32::from_le_bytes([buffer[60], buffer[61], buffer[62], buffer[63]]) as usize;
            let name: alloc::vec::Vec<u16> = (0..name_len / 2)
                .map(|k| u16::from_le_bytes([buffer[94 + 2 * k], buffer[94 + 2 * k + 1]]))
                .collect();
            seen_names.push(alloc::string::String::from_utf16(&name).expect("a name"));
            cursor = listing.next_cursor;
        }
        assert_eq!(seen_names, alloc::vec!["alpha.log".to_string(), "beta.log".to_string()]);

        // And the unfiltered listing still has everything, so the filter is not simply hiding entries.
        let mut all = alloc::vec![0u8; 16384];
        let listed = read_directory(&state, 3, 0, None, &mut all, false, CasePolicy::DEFAULT).expect("everything");
        assert!(listed.information > 0);
        let mut count = 0;
        let mut offset = 0usize;
        while offset + 94 <= listed.information as usize {
            count += 1;
            let next = u32::from_le_bytes([all[offset], all[offset + 1], all[offset + 2], all[offset + 3]]) as usize;
            if next == 0 { break; }
            offset += next;
        }
        assert!(count >= 5, "the unfiltered listing has the whole root, got {count}");
    }

    /// Nothing to return on the *first* query is a different status from nothing left on a later one.
    ///
    /// Measured on ReactOS: `FindFirstFile("D:\\*.nomatch")` reported `ERROR_NO_MORE_FILES` where Win32
    /// wants `ERROR_FILE_NOT_FOUND`.  The reference splits these (`fastfat/dirctrl.c:797-815`): an initial
    /// query that returns no entry is `STATUS_NO_SUCH_FILE`, a later one is `STATUS_NO_MORE_FILES`.
    #[test]
    fn an_empty_first_query_is_not_the_same_answer_as_the_end_of_the_enumeration() {
        let mut state = state();
        let mut buffer = alloc::vec![0u8; 16384];

        // A pattern that cannot match anything, asked for the first time.
        let first = read_directory(&state, 3, 0, Some("*.no-such-extension"), &mut buffer, false, CasePolicy::DEFAULT)
            .expect("an empty first query is a status, not an error");
        assert_eq!(first.information, 0);
        assert_eq!(
            first.status,
            status::STATUS_NO_SUCH_FILE,
            "the first query of an enumeration that matches nothing: ERROR_FILE_NOT_FOUND, not the end"
        );

        // The same pattern, but as a continuation.
        let later = read_directory(&state, 3, 1, Some("*.no-such-extension"), &mut buffer, false, CasePolicy::DEFAULT)
            .expect("still a status");
        assert_eq!(later.information, 0);
        assert_eq!(
            later.status,
            status::STATUS_NO_MORE_FILES,
            "after the first query, nothing left is the end of the enumeration"
        );

        // A directory is never truly empty: `.` and `..` are entries, which is why the case above has to
        // use a *filter* rather than an empty directory.  An earlier version of this test created one and
        // asserted a zero information -- and got 200 bytes, two records, correctly.
        let (action, step) =
            crate::create::decide(FILE_OPEN_IF, crate::create::FILE_DIRECTORY_FILE, resolve(&state, "/sub").expect("resolve").0)
                .expect("a decision");
        create(&mut state, "/sub", action, step, crate::create::FILE_DIRECTORY_FILE).expect("mkdir");
        let sub_ino = resolve(&state, "/sub").expect("resolve").1;
        let sub = read_directory(&state, sub_ino, 0, None, &mut buffer, false, CasePolicy::DEFAULT).expect("a new directory");
        assert_eq!(
            sub.status,
            status::STATUS_SUCCESS,
            "a new directory still has `.` and `..`, so its first query succeeds"
        );
        assert!(sub.information > 0, "and returns them");
    }

    /// A rename moves the name, refuses a collision it was not asked to replace, and replaces on request.
    ///
    /// This is `FileRenameInformation`, which the driver used to refuse because a paragraph claimed the
    /// structure was not declared.  It is (`ddk/ntifs.h:3125`), and the core's `rename` was already tested,
    /// so the NT layer's job is the policy: `ReplaceIfExists` is the caller's decision and a clear flag must
    /// not overwrite a file the caller never named.
    #[test]
    fn a_rename_moves_a_name_and_replaces_only_when_told_to() {
        let mut state = state();
        for name in ["/one.txt", "/two.txt"] {
            let (action, step) = crate::create::decide(FILE_OPEN_IF, 0, resolve(&state, name).expect("resolve").0)
                .expect("a decision");
            create(&mut state, name, action, step, 0).expect("create");
        }
        let before = resolve(&state, "/one.txt").expect("resolve").1;

        // Move it, keeping the inode: a rename is not a copy.
        rename(&mut state, 3, b"one.txt", 3, b"renamed.txt", false).expect("rename");
        assert_eq!(resolve(&state, "/one.txt").expect("resolve").0, Presence::Missing, "the old name is gone");
        assert_eq!(resolve(&state, "/renamed.txt").expect("resolve").1, before, "the same inode moved");

        // A target that exists is a collision when the caller did not ask to replace it.
        let collision = rename(&mut state, 3, b"renamed.txt", 3, b"two.txt", false);
        assert_eq!(collision, Err(status::STATUS_OBJECT_NAME_COLLISION), "no silent overwrite");
        assert_eq!(resolve(&state, "/two.txt").expect("resolve").1 != before, true, "and it is untouched");

        // Renaming a name onto itself is a no-op, not a collision and not a deletion -- with the replace
        // logic above it, an unguarded implementation would unlink the very entry it then renames.
        rename(&mut state, 3, b"two.txt", 3, b"two.txt", false).expect("self-rename with no replace");
        rename(&mut state, 3, b"two.txt", 3, b"two.txt", true).expect("self-rename with replace");
        assert_eq!(resolve(&state, "/two.txt").expect("resolve").0, Presence::File, "it is still there");

        // Asked to replace, it replaces.
        rename(&mut state, 3, b"renamed.txt", 3, b"two.txt", true).expect("replace");
        assert_eq!(resolve(&state, "/renamed.txt").expect("resolve").0, Presence::Missing);
        assert_eq!(resolve(&state, "/two.txt").expect("resolve").1, before, "the moved inode took the name");
    }

    /// A hard link through the NT layer: a second name, one inode, and a directory refused.
    #[test]
    fn a_link_gives_a_file_a_second_name() {
        let mut state = state();
        let (action, step) = crate::create::decide(FILE_OPEN_IF, 0, resolve(&state, "/a.txt").expect("resolve").0)
            .expect("a decision");
        create(&mut state, "/a.txt", action, step, 0).expect("create");
        let ino = resolve(&state, "/a.txt").expect("resolve").1;

        link(&mut state, ino, 3, b"b.txt").expect("link");
        assert_eq!(resolve(&state, "/b.txt").expect("resolve").1, ino, "the same inode, a second name");
        assert!(resolve(&state, "/a.txt").expect("resolve").0 != Presence::Missing, "the first survives");

        // A taken name is a **collision**, not an unsupported request.  This assertion used to accept
        // either status, which is why a guest found the driver answering `STATUS_NOT_IMPLEMENTED` to an
        // ordinary link onto an existing name and nothing here objected.
        assert_eq!(
            link(&mut state, ino, 3, b"a.txt"),
            Err(status::STATUS_OBJECT_NAME_COLLISION),
            "linking onto an existing name does not replace it",
        );
    }

    /// **Phase 1 and 2 together**: one dirty interval spanning several different operations, then a flush,
    /// then a remount as the judge.
    ///
    /// Before phase 1 this could not be attempted: each path opened its own writer, so a shared writer plus a
    /// per-request one meant two live writers and a checkpoint that omitted the other's entries.  The
    /// sequence is deliberately mixed -- write, read back through the live view, create, rename, remove --
    /// because the per-path conversions are individually easy and the interaction is what was broken.
    #[test]
    fn a_write_back_interval_spans_several_operations_and_a_flush_publishes_all_of_it() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;

        write(&mut state, ino, 0, b"pending", false).expect("write");

        // Read back through the driver while the write is still in the log.
        let mut seen = [0u8; 7];
        let n = read(&state, ino, 0, &mut seen).expect("read");
        assert_eq!(&seen[..n], b"pending", "the live view answers with the uncommitted write");

        let (action, step) =
            create::decide(FILE_OPEN_IF, 0, Presence::Missing).expect("a decision for a new file");
        let made = create(&mut state, "/mk.txt", action, step, 0).expect("create");
        rename(&mut state, 3, b"mk.txt", 3, b"mk2.txt", false).expect("rename in the same interval");

        let (action, step) =
            create::decide(FILE_OPEN_IF, 0, Presence::Missing).expect("a decision for a doomed file");
        let doomed = create(&mut state, "/doomed.txt", action, step, 0).expect("create");
        remove(&mut state, 3, b"doomed.txt").expect("remove in the same interval");

        flush(&mut state).expect("flush publishes the whole interval");

        // The remount is the judge: everything above has to be there, and the removed file has to be gone.
        let mount = state.volume.mount.as_ref().expect("mounted");
        // The delete deferred the inode to the orphan list; the next writer open replays it, and
        // that commit is what makes the inode absent from a fresh mount.
        {
            let mut w = f2fs_core::Writer::open(Mount::device_of(mount)).expect("writer");
            w.commit().expect("replay and publish");
        }
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("the written inode");
        let mut buf = alloc::vec![0u8; 7];
        let n = fresh.read(&inode, 0, &mut buf).expect("read after flush");
        assert_eq!(&buf[..n], b"pending", "the write survived the flush");
        assert!(fresh.lookup_path("/mk2.txt").is_ok(), "the rename survived");
        assert!(fresh.lookup_path("/mk.txt").is_err(), "and the old name is gone");
        assert!(fresh.lookup_path("/doomed.txt").is_err(), "the removal survived");
        assert!(fresh.inode(made.ino).is_ok(), "the created inode exists");
        assert!(fresh.inode(doomed.ino).is_err(), "and the removed one does not");
    }

    /// **The crash-window decision, asserted**: under write-back, a data write is deferred and a metadata
    /// change is published immediately, because F2FS writes dentries in place and roll-forward recovery is not
    /// implemented.  Keeping the metadata commit means enabling write-back cannot widen the window that
    /// already exists; the benefit is confined to data, which is where a bulk copy spends its time.
    #[test]
    fn write_back_defers_data_but_publishes_metadata_immediately() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        write(&mut state, ino, 0, b"deferred", false).expect("write");
        {
            // The discriminating check comes **before** any metadata operation: a metadata commit publishes
            // the whole writer, deferred data included, because there is one writer and one checkpoint.  So
            // "deferred" means "until the next metadata operation or flush", not "until flush alone".
            let mount = state.volume.mount.as_ref().expect("mounted");
            let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
            let inode = fresh.inode(ino).expect("inode");
            let mut buf = alloc::vec![0u8; 8];
            let n = fresh.read(&inode, 0, &mut buf).expect("read");
            assert_ne!(
                &buf[..n],
                b"deferred",
                "a data write alone is still only in the log"
            );
        }

        let (action, step) =
            create::decide(FILE_OPEN_IF, 0, Presence::Missing).expect("a decision");
        create(&mut state, "/meta.txt", action, step, 0).expect("create");
        {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
            assert!(
                fresh.lookup_path("/meta.txt").is_ok(),
                "and a create is durable as soon as it returns"
            );
        }

        flush(&mut state).expect("flush publishes the deferred data");
        {
            let mount = state.volume.mount.as_ref().expect("mounted");
            let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount after flush");
            let inode = fresh.inode(ino).expect("inode");
            let mut buf = alloc::vec![0u8; 8];
            let n = fresh.read(&inode, 0, &mut buf).expect("read");
            assert_eq!(&buf[..n], b"deferred", "the flush published it");
        }
    }

    /// **`FILE_WRITE_THROUGH` outranks the volume's mode.**  An application that opens a handle with it is
    /// saying a write that returns cannot be lost; answering with write-back's deferral would break that
    /// silently.  Found on a guest: a probe opened with `NO_BUFFERING|WRITE_THROUGH` and still ran at
    /// commit-per-write speed, because nothing recorded the flag.
    #[test]
    fn a_write_through_handle_commits_even_under_write_back() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        write(&mut state, ino, 0, b"durable", true).expect("a write-through write");

        // No flush and no cleanup: the write must already be in the checkpoint.
        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("inode");
        let mut buf = alloc::vec![0u8; 7];
        let n = fresh.read(&inode, 0, &mut buf).expect("read");
        assert_eq!(&buf[..n], b"durable", "the handle's promise has to be kept");
    }

    /// The guest failure, shrunk to the host: write-back, a write big enough to leave inline storage, then
    /// `cleanup` rather than `flush`, then a remount as the judge.
    ///
    /// This is the combination the torture round failed on (26 files, contents wrong, shutdown clean) and that
    /// no test covered: the existing write-back tests use either a 13-byte write or `flush`, and the guest uses
    /// a 4 KiB one and `cleanup`.
    #[test]
    fn a_deferred_large_write_survives_cleanup() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        // Four blocks: past the inline-data limit, so the inode's storage changes shape as well as its size.
        let payload: alloc::vec::Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        write(&mut state, ino, 0, &payload, false).expect("write");
        cleanup(&mut state).expect("cleanup commits");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("inode");
        assert_eq!(inode.size(), payload.len() as u64, "the size has to be published");
        let mut buf = alloc::vec![0u8; payload.len()];
        let n = fresh.read(&inode, 0, &mut buf).expect("read");
        assert_eq!(n, payload.len(), "and the bytes with it");
        assert_eq!(buf, payload, "byte for byte");
    }

    /// The guest's shape: **several** deferred writes at increasing offsets, then `cleanup`.
    ///
    /// The single-write version passes, and the guest writes 64 KiB per request at successive offsets, so the
    /// difference between one write and four is exactly the untested variable.
    #[test]
    fn several_deferred_writes_at_successive_offsets_survive_cleanup() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        // **64 KiB exactly**: the guest's `TORTURE.EXE in auto auto 65536 65536`.
        let chunk: alloc::vec::Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
        for index in 0..4u64 {
            write(&mut state, ino, index * chunk.len() as u64, &chunk, false)
                .unwrap_or_else(|e| panic!("write {index}: {e}"));
        }
        cleanup(&mut state).expect("cleanup commits");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("inode");
        let total = chunk.len() * 4;
        assert_eq!(inode.size(), total as u64, "size published");
        let mut buf = alloc::vec![0u8; total];
        let n = fresh.read(&inode, 0, &mut buf).expect("read");
        assert_eq!(n, total, "all bytes present");
        for index in 0..4 {
            let start = index * chunk.len();
            assert_eq!(
                &buf[start..start + chunk.len()],
                &chunk[..],
                "chunk {index} must survive"
            );
        }
    }

    /// The guest's actual shape: **26 files**, each created and then written, one writer throughout.
    ///
    /// Every create commits (`Durability::Now`) and every write defers, so each create is also the publication
    /// point for the previous file's data.  That interleaving is what no host test covered: the write-through
    /// control on the same 26-file dataset passes, and write-back loses every payload while keeping every size,
    /// which is what a commit that advances metadata without the data behind it would look like.
    #[test]
    fn many_creates_interleaved_with_deferred_writes_all_survive_cleanup() {
        let (mut state, _ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        let chunk: alloc::vec::Vec<u8> = (0..16_384u32).map(|i| (i % 251) as u8).collect();
        let mut made = alloc::vec::Vec::new();
        for index in 0..26u32 {
            let name = alloc::format!("/f{index:02}.bin");
            let (action, step) =
                create::decide(FILE_OPEN_IF, 0, Presence::Missing).expect("a decision");
            let outcome = create(&mut state, &name, action, step, 0).expect("create");
            // The payload differs per file, so a mixed-up block cannot pass by coincidence.
            let mut payload = chunk.clone();
            payload[0] = index as u8;
            write(&mut state, outcome.ino, 0, &payload, false).expect("write");
            made.push((outcome.ino, payload));
        }
        cleanup(&mut state).expect("cleanup commits");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        for (index, (ino, payload)) in made.iter().enumerate() {
            let inode = fresh.inode(*ino).expect("inode");
            assert_eq!(inode.size(), payload.len() as u64, "file {index}: size");
            let mut buf = alloc::vec![0u8; payload.len()];
            let n = fresh.read(&inode, 0, &mut buf).expect("read");
            assert_eq!(&buf[..n], &payload[..], "file {index}: content");
        }
    }

    /// A file written, published by a *metadata* commit, then written again -- the shape where one writer
    /// crosses a commit boundary in the middle of a file's life.
    #[test]
    fn a_file_written_across_a_commit_boundary_survives() {
        let (mut state, ino) = rw_volume_with_file();
        state.volume.write_mode = crate::context::WriteMode::WriteBack;
        let first: alloc::vec::Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
        write(&mut state, ino, 0, &first, false).expect("first write");

        // A metadata operation in between: this commits the shared writer, publishing the first write.
        let (action, step) = create::decide(FILE_OPEN_IF, 0, Presence::Missing).expect("a decision");
        create(&mut state, "/between.txt", action, step, 0).expect("create between");

        let second: alloc::vec::Vec<u8> = (0..8192u32).map(|i| (i % 97) as u8).collect();
        write(&mut state, ino, 8192, &second, false).expect("second write");
        cleanup(&mut state).expect("cleanup commits");

        let mount = state.volume.mount.as_ref().expect("mounted");
        let fresh = f2fs_core::F2fs::mount(Mount::device_of(mount)).expect("remount");
        let inode = fresh.inode(ino).expect("inode");
        let mut buf = alloc::vec![0u8; 16_384];
        let n = fresh.read(&inode, 0, &mut buf).expect("read");
        let mut expect = first.clone();
        expect.extend_from_slice(&second);
        let first_diff = buf[..n].iter().zip(expect.iter()).position(|(a, b)| a != b);
        assert_eq!(
            (inode.size(), n, first_diff),
            (16_384, 16_384, None),
            "size / bytes read / first differing byte"
        );
    }
}

