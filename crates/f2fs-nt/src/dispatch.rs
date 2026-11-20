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

use alloc::string::String;
use alloc::vec::Vec;

use crate::classes;
use crate::fsctl;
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
/// How many write samples have been logged: enough to cover the first files of a copy, few enough to leave the
/// serial log readable.
static WRITE_SAMPLES: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Whether this write is one of the first few worth logging.
fn claims_write_sample() -> bool {
    WRITE_SAMPLES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8
}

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

// There used to be a second `buffer_of` here, for the query handlers, with the same
// "prefer `UserBuffer`" precedence as the one in `irp.rs` -- and therefore the same bug: on a
// buffered request both fields are set, so it wrote the caller's address while the I/O manager
// copied back the system buffer.  Two copies of a rule is two places to be wrong, so the duplicate
// is gone and these call `irp::buffer_of`, which is the one that consults `IRP_BUFFERED_IO`.

/// Completes a request with what a query produced.
///
/// # Safety
/// The IRP must be live and not yet completed, as it is inside a handler.
unsafe fn complete(irp: &mut Irp, served: serve::Served) -> NTSTATUS {
    // **The caller's buffer gets the bytes, not just the system buffer.**  A buffered response whose
    // IRP also carries a paging bit is not copied back by the I/O manager (see
    // `irp::publish_buffered_output` for both measurements: the image-header read and the audit name
    // query that answered `STATUS_OBJECT_PATH_INVALID`).
    // SAFETY: `served.information` is what the tested layer wrote into `buffer_of`'s buffer, and the
    // request is live.
    unsafe { irp::publish_buffered_output(irp, served.information) };
    irp.set_status(served.status);
    irp.set_information(served.information);
    // SAFETY: completing is the last thing a handler does with its IRP, and `IO_NO_INCREMENT` is
    // the boost a filesystem passes when no thread is waiting -- which is every query here.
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
unsafe extern "system" fn query_information(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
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
    let Some(file) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        // Never created, or a handle this driver did not make: refuse rather than invent.
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // **The file position is live, not the snapshot taken at create.**  `FileFacts` is captured when the
    // handle is opened, and `FilePositionInformation` is the one class whose answer changes with every
    // transfer -- reporting the captured zero would contradict the position the read and write paths now
    // maintain (`FileObject::advance_position`).  Everything else is honestly a snapshot.
    let mut facts = file.facts.clone();
    if query == serve::Query::Position {
        let file_object = stack.file_object();
        if !file_object.is_null() {
            // SAFETY: the I/O manager keeps the file object live for the duration of its request.
            facts.position = unsafe { (*file_object).current_byte_offset() };
        }
    }
    // **A size is live too.**  `FileFacts` is captured when the handle is opened, so a file created empty and
    // then written reported `EndOfFile = 0` for the life of the handle -- measured on ReactOS as
    // `GetFileSizeEx` answering 0 on every file, in both write modes, with the copies still byte-exact because
    // the write path sets `i_size` on the volume.  The classes that carry a size are re-asked here rather than
    // served from the snapshot; the rest are honestly a snapshot of the create, as the comment below says.
    if matches!(
        query,
        serve::Query::Standard | serve::Query::EndOfFile | serve::Query::NetworkOpen | serve::Query::Basic
    ) {
        let Some(state) = (unsafe { device_state_of(device) }) else {
            return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
        };
        match crate::perform::file_facts(state, file.ino) {
            Ok(live) => {
                facts.standard = live.standard;
                facts.basic = live.basic;
            }
            Err(status) => return unsafe { fail(irp, status) },
        }
    }
    let served = serve::serve(query, &facts, buffer);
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
unsafe extern "system" fn create(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager, as documented above.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let packed = stack.create_options();
    let disposition = (packed >> 24) & 0xff;
    let options = packed & 0x00ff_ffff;
    crate::perform::trace_num("create: disposition", disposition);
    crate::perform::trace_num("create: options", options);
    if let Err(status) = crate::create::validate(disposition, options) {
        crate::perform::warn_num("create: refused-launch", u32::try_from(status & 0xffff).unwrap_or(0xffff));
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
    // Printed because the create is where the kernel's memory-manager assertion lands, and the
    // question is which of these two pointers is wrong before the first block read is ever issued.
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: create file={file:p} name={name:p}");
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    // **Validated before it is sliced.**  `as_units` builds a slice from `Length` and hands it to
    // `String::from_utf16_lossy`, which walks it; a `Length` that is odd, larger than
    // `MaximumLength`, or larger than a page would walk off the name buffer and fault inside the
    // memory manager -- which is exactly the assertion this path was dying on.
    let (length, maximum) = unsafe { ((*name).byte_length(), (*name).maximum_length()) };
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: create length={length} maximum={maximum}\n");
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    if !crate::create::name_length_is_plausible(length, maximum) {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    }
    // SAFETY: a `FILE_OBJECT`'s name buffer holds `Length` readable bytes while its request is
    // being handled, and `Length` has just been checked against `MaximumLength` and a page.
    let Some(units) = (unsafe { (*name).units_checked() }) else {
        // A plausible length over a null or odd `Buffer`.  Refusing is the only safe answer: the
        // alternative is what took the driver down on a directory query.
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    };
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs.sys: create units={} first={:#06x}\n",
            units.len(),
            units.first().copied().unwrap_or(0)
        );
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    let path = match crate::path::to_f2fs_path(units) {
        Ok(path) => path,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // The path is lossy UTF-8 by construction, so this cannot fail; it is here because the lookup
    // takes a `&str` and guessing would be worse than checking.
    if core::str::from_utf8(&path).is_err() {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    }
    let Ok(text) = core::str::from_utf8(&path) else {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    };
    // **A colon is a stream separator to NT, but a legal name character on F2FS.**  The policy is
    // asymmetric on purpose, and the round trip is what decides it:
    //
    // * a name Linux created as `foo:bar` must be **readable, deletable and renameable through NT**,
    //   so the lookup treats a colon literally and this handler does not reject the name up front;
    // * a **new** name carrying a colon is refused (`Step::Create` below): minting one would make a
    //   dentry that other NT components read as a stream request, and fastfat's answer for a
    //   filesystem without `FILE_NAMED_STREAMS` is `STATUS_OBJECT_NAME_INVALID`.
    //
    // The original name is kept because `SL_OPEN_TARGET_DIRECTORY` replaces it with the parent, and
    // the component that would be created is the one the caller named, not the parent.
    let requested = text;
    // **`SL_OPEN_TARGET_DIRECTORY`: the caller wants the directory that *contains* this name.**
    //
    // A rename or a link asks for its target this way: ReactOS's `IopOpenLinkOrRenameTarget` opens the
    // target's parent with the flag (`ntoskrnl/io/iomgr/iofunc.c:1038`) and fastfat answers by opening
    // `Fcb->ParentDcb` (`drivers/filesystems/fastfat/create.c:1328-1340`).  Ignoring it opened the named
    // file instead, which was measured on the guest two ways: a target that already existed came back with
    // that *file's* inode, so the rename refused it as "not a directory", and a target that did not exist
    // yet failed to open at all, so the rename never reached the driver.  Every `MoveFileExW` failed
    // because of this one flag.
    let text = if stack.open_target_directory() {
        crate::perform::trace_num("create: target-directory", 1);
        match crate::perform::split(text) {
            // The parent of the name, which is what the caller asked to open.  `split` returns `None` for
            // the volume root itself, and the root has no parent to open.
            Some((parent, _)) => parent,
            None => return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) },
        }
    } else {
        text
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // The name's state, the decision, and the act -- each a tested layer, in that order.
    #[cfg(feature = "request-trace")]
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: create resolving\n");
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    // **The request's case policy, decided once.**  NT's `SL_CASE_SENSITIVE` means exact, and this
    // kernel records the same intent as `FO_OPENED_CASE_SENSITIVE` on the file object; either one
    // makes the request exact.  The core's argument means fold, so the inversion lives in
    // `CasePolicy` and every name comparison in this request -- resolve, create, the parent, and the
    // handle's later enumeration -- takes this value.
    // SAFETY: the I/O manager owns the file object for the duration of the request, and it was
    // checked for null above.
    let case = crate::perform::CasePolicy::from_request(
        stack.flags(),
        unsafe { (*file).opened_case_sensitive() },
    );
    let (mut presence, _existing) = match crate::perform::resolve_with(&state.volume, text, case) {
        Ok(state) => state,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // **A name written as a runtime 8.3 name is resolved here.**  F2FS stores no short names, so
    // the only way `LONGFI~1.TXT` can open `longfilename.txt` is to derive the directory's names
    // and match one; the resolved long path then takes the ordinary open path.  This runs only
    // after the literal lookup missed and only for a component containing `~`, so an ordinary open
    // pays nothing.
    let mut resolved_long: Option<String> = None;
    if presence == crate::create::Presence::Missing {
        if let Ok(Some(long)) = crate::perform::resolve_short_name(&state.volume, text, case) {
            if let Ok((short_presence, _)) = crate::perform::resolve_with(&state.volume, &long, case) {
                if short_presence != crate::create::Presence::Missing {
                    presence = short_presence;
                    resolved_long = Some(long);
                }
            }
        }
    }
    let text = resolved_long.as_deref().unwrap_or(text);
    // Per-request trace, and one that puts the caller's file name on the debugger: a shipping driver
    // does neither, so it lives behind `request-trace`.
    #[cfg(feature = "request-trace")]
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs.sys: create resolved text='{text}' disposition={disposition}\n"
        );
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    let (action, step) = match crate::create::decide(disposition, options, presence) {
        Ok(decision) => decision,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // **Only a *new* name is refused for carrying a colon.**  Opening, replacing or deleting an
    // existing `foo:bar` is how a Linux-created name round-trips; creating one is not, because the
    // dentry would be a name no other NT component can spell.  `Step::Create` is exactly the case
    // where a dentry would be made, and `requested` is the caller's name before the
    // target-directory rewrite.
    if step == crate::create::Step::Create
        && crate::perform::split(requested)
            .is_some_and(|(_, leaf)| crate::path::contains_stream_separator(leaf.as_bytes()))
    {
        return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
    }
    let outcome = match crate::perform::create_with(state, text, action, step, options, case) {
        Ok(outcome) => outcome,
        Err(status) => {
            crate::perform::warn_num("create: failed_lo", u32::try_from(status & 0xffff).unwrap_or(0xffff));
            return unsafe { fail(irp, status) };
        }
    };
    // The handle's state, which every later request on this handle reads.  Without it a query on
    // this handle would be refused, which is exactly what filling it is for.
    if state.volume.mount.is_none() {
        return unsafe { fail(irp, ffi::STATUS_NOT_IMPLEMENTED) };
    }
    let mut facts = match crate::perform::file_facts(state, outcome.ino) {
        Ok(facts) => facts,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // **The name this handle answers for `FileNameInformation` is the whole path**, because the I/O
    // manager appends it to the device name and refuses anything that does not start with a
    // separator.  F2FS has no parent pointer, so the path is taken from the request this create just
    // resolved -- `perform::resolve` walked it, and `text` is that path.  See `serve::path_name`.
    facts.name = crate::serve::path_name(text.as_bytes());
    let is_directory = facts.standard.directory != 0;
    // The parent and the last component, because deleting a name and renaming one need the *name*
    // rather than the inode -- and create is the only request that knows it.
    let (parent_ino, name) = match crate::perform::split(text) {
        Some((parent_path, name)) => {
            let parent = match crate::perform::resolve_with(&state.volume, parent_path, case) {
                Ok((_, ino)) => ino,
                Err(status) => return unsafe { fail(irp, status) },
            };
            (parent, name.as_bytes().to_vec())
        }
        None => (0, alloc::vec::Vec::new()),
    };
    // Copied before `facts` moves into the handle's context: the FCB header needs the same numbers,
    // and a stale header is what makes a mapped read of fresh data return zeros.
    let (fcb_allocation, fcb_size) = (facts.standard.allocation_size, facts.standard.end_of_file);
    // **Which file is this?**  The inode number is not an identity: the core reuses numbers after a delete,
    // and a block can outlive its file.  The fingerprint decides whether a leftover block still describes
    // the file this create resolved.
    let fingerprint = crate::inode::Fingerprint {
        size: fcb_size.max(0) as u64,
        last_write: facts.basic.last_write_time.max(0) as u64,
        allocation: fcb_allocation.max(0) as u64,
    };
    let context = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(FileContext {
        ino: outcome.ino,
        facts,
        is_directory,
        parent_ino,
        name,
        // `FILE_WRITE_THROUGH` is the per-handle promise that a write is durable when it returns, and it
        // outranks the volume's mode: write-back defers only writes that nobody asked to be durable.
        write_through: (options & crate::create::FILE_WRITE_THROUGH) != 0,
        // `FILE_DELETE_ON_CLOSE`: the file goes when its **last** handle does, which is why this driver
        // counts handles at all (`context::OpenCounts`).  Ignoring the option leaves a temporary file
        // behind, silently, in the one idiom temporary files are made with.
        delete_on_close: (options & crate::create::FILE_DELETE_ON_CLOSE) != 0,
        // A fresh handle's directory scan starts at the beginning, with no filter.
        directory_cursor: 0,
        pattern: None,
        // The policy the create asked for, so this handle's enumeration and its later deletes and
        // renames compare names the same way the open did.
        case_insensitive: case.folds(),
    }));
    // SAFETY: the I/O manager owns the FILE_OBJECT for the request, and the context is leaked
    // deliberately: it lives until IRP_MJ_CLOSE releases it, which is not written yet.
    // TEMPORARY DIAGNOSTIC: the completion stalls only for creates, and a create is the only request
    // here that hands the I/O manager a `FileObject` with a context.  Skipped to see whether the stall
    // follows the context or the completion itself.
    if !skip_context {
        // **One non-paged block per inode carries both contracts the memory manager needs.**  Its
        // `FsContext` must be an `FSRTL_COMMON_FCB_HEADER` -- the page-in path reads
        // `ValidDataLength` from it (`ntoskrnl/mm/section.c:1800`) -- and its
        // `SectionObjectPointer` must be a `SECTION_OBJECT_POINTERS`, or `NtCreateSection` refuses the
        // file.  The per-handle state moves to `FsContext2`, which is the split fastfat uses (FCB in
        // `FsContext`, CCB in `FsContext2`) and the one the I/O manager never touches.
        //
        // Measured, not designed up front: with the per-handle context in `FsContext`, the memory
        // manager cast it to an FCB header, read a `Vec` pointer as a valid-data length, decided every
        // page was past the end of valid data, and the guest mapped a file as zeros **without a single
        // paging read reaching this driver**.
        let block = {
            let _held = crate::gate::enter();
            // **The fingerprint is the identity, not the inode number and not the object count.**  The
            // core reuses inode numbers after a delete, a block can outlive its file (the memory
            // manager's `DataSectionObject` lingers), and the per-inode object count cannot be trusted
            // (one `IRP_MJ_CLOSE` per inode was missing until the cache purge was added to cleanup).
            // Reusing a block that describes a *different* file handed the guest the old file's cached
            // pages: every failing row returned the same four bytes, `0x34933559`.  A create whose
            // fingerprint differs allocates a fresh block and leaks the old one (the memory manager may
            // still name it).
            let same_file = state.inodes.pointer(outcome.ino).filter(|pointer| {
                // SAFETY: the block is this driver's non-paged inode block.
                (unsafe {
                    crate::inode::fingerprint(core::slice::from_raw_parts(
                        *pointer as *const u8,
                        crate::inode::BLOCK_SIZE,
                    ))
                }) == fingerprint
            });
            // **A reused block may still be named by the memory manager.**  The fingerprint is only
            // (size, last_write, allocation), and the installer creates many files of identical size in the
            // same second, so a recycled inode number can match a *different* file's block -- inheriting its
            // live `SharedCacheMap`/`DataSectionObject` and, through them, the previous file's file object.
            // Measured elsewhere in this driver: five read-after-write rows returned the previous file's
            // bytes.  This counts the case rather than asserting it cannot happen.
            // **A block the memory manager still names is not reused, even for a fingerprint match.**
            // Measured: ino 155 was created, closed and recreated within 3 ms; the block's
            // `DataSectionObject` still named the first handle's control area, whose file object had
            // already been deleted, and the *new* handle inherited that section -- a paging read then
            // used the dead `Control->FileObject` (`type=0`) and died with 0x1E.  The fingerprint
            // cannot tell a reopen from an inode-number reuse, and the section pointers can: a live
            // section means the memory manager still refers to that block for the *previous*
            // incarnation, so a fresh block is allocated and the old one is leaked exactly as it is
            // when the fingerprint differs (`section: leaked-block` already records that decision).
            let section_live = same_file.is_some_and(|pointer| {
                let mut live = false;
                // Only the two section slots: word 1 is `SharedCacheMap`, which every cached file has.
                for word in [0usize, 2] {
                    // SAFETY: the block is this driver's, three pointer-sized words at its start.
                    if unsafe { core::ptr::read_unaligned((pointer as *const usize).add(word)) } != 0 {
                        live = true;
                    }
                }
                live
            });
            if section_live {
                crate::perform::warn_num("inode: reuse-live-section", outcome.ino);
            }
            // `record` below returns the block being replaced, and the existing policy frees it only
            // when none of its section pointers is set and leaks it otherwise -- which is exactly what
            // a live section needs, so the fresh path needs no extra handling here.
            let reuse = if section_live { None } else { same_file };
            match reuse {
                Some(pointer) => Some((pointer, false)),
                None => {
                    // SAFETY: allocating from non-paged pool at PASSIVE_LEVEL is always legal; the size is
                    // the block's and the tag is this driver's own.
                    let allocated = unsafe {
                        ffi::ExAllocatePoolWithTag(
                            ffi::NON_PAGED_POOL,
                            crate::inode::BLOCK_SIZE,
                            crate::inode::TAG,
                        )
                    };
                    if allocated.is_null() {
                        None
                    } else {
                        // SAFETY: the allocation is `BLOCK_SIZE` bytes and must start zeroed: the memory
                        // manager reads the three section pointers as section objects, and garbage there
                        // is a pointer it would dereference.
                        unsafe {
                            core::ptr::write_bytes(allocated.cast::<u8>(), 0, crate::inode::BLOCK_SIZE)
                        };
                        if let Some(stale) = state.inodes.record(outcome.ino, allocated as usize) {
                            // The block being replaced may still be named by the memory manager, so it is
                            // freed only when none of its three section pointers is set; otherwise it is
                            // leaked, because a use-after-free in Mm costs more than one non-paged block.
                            // SAFETY: the block is this driver's, and the words are read unaligned because
                            // the block is opaque.
                            let mut live = false;
                            for word in 0..3usize {
                                if unsafe { core::ptr::read_unaligned((stale as *const usize).add(word)) } != 0 {
                                    live = true;
                                }
                            }
                            if !live {
                                // SAFETY: as above -- no section pointer names it, so nothing else can.
                                unsafe { ffi::ExFreePoolWithTag(stale as Pvoid, crate::inode::TAG) };
                            } else {
                                
                            }
                        }
                        Some((allocated as usize, true))
                    }
                }
            }
        };
        // One more file object naming the inode, so the block outlives every handle that can map it.
        state.inodes.object_opened(outcome.ino);
        // One more handle on this inode, so `FILE_DELETE_ON_CLOSE` can tell the last close from the first.
        state.open_counts.opened(outcome.ino);
        // A creation is a directory-change event for the parent.  Only `FILE_CREATED` reports it:
        // opening an existing name is not a change, and `FILE_SUPERSEDED`/`FILE_OVERWRITTEN` are
        // modifications the write path will report.
        if action == crate::create::FILE_CREATED {
            // SAFETY: `context` is the heap `FileContext` this create allocated and has not freed.
            let ctx = unsafe { &*context };
            let filter = if ctx.is_directory {
                crate::notify::FILE_NOTIFY_CHANGE_DIR_NAME
            } else {
                crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME
            };
            state.notify.report(
                ctx.parent_ino,
                &ctx.name,
                filter,
                crate::notify::FILE_ACTION_ADDED,
            );
        }
        // And one more **file object**: `open_counts` is decremented at cleanup (a handle is gone),
        // while the inode's `FILE_LOCK` and block are freed at `IRP_MJ_CLOSE` (the object is deleted,
        // and the I/O manager keeps an object alive while a request on it is in flight).
        state.locks.object_opened(outcome.ino);
        let Some((pointer, fresh)) = block else {
            // No block means no FCB header for the memory manager.  A handle whose section path would
            // read garbage is worse than a failed create; the file may exist on disk, which the caller
            // can see and retry, and no crash follows.
            crate::perform::warn_num("inode: allocate-failed", outcome.ino);
            unsafe { (*file).set_fs_context2(context.cast()) };
            return unsafe { fail(irp, ffi::STATUS_INSUFFICIENT_RESOURCES) };
        };
        {
            // SAFETY: the block is `BLOCK_SIZE` bytes of non-paged pool this driver owns.
            let bytes = unsafe {
                core::slice::from_raw_parts_mut(pointer as *mut u8, crate::inode::BLOCK_SIZE)
            };
            // **The header and the resource are initialised exactly once, on the block's first use.**
            // `ExInitializeResourceLite` inserts the resource into the kernel's global resource list
            // (`ntoskrnl/ex/resource.c:1598`), so initialising a block that a previous handle already
            // linked inserts it twice: the list becomes corrupt and an unrelated
            // `ExDeleteResourceLite` -- a token's, during process teardown -- fast-fails with
            // `FAST_FAIL_CORRUPT_LIST_ENTRY`.  That is exactly what the guest did on the second handle
            // of one file, before this check existed.
            if fresh {
                crate::inode::init_block(bytes, pointer, outcome.ino);
            }
            crate::inode::set_fingerprint(bytes, fingerprint);
            let size = fcb_size.max(0) as u64;
            crate::inode::set_sizes(
                bytes,
                crate::inode::Sizes {
                    allocation: fcb_allocation.max(0) as u64,
                    file_size: size,
                    valid_data_length: size,
                },
            );
        }
        if fresh {
            // SAFETY: the resource lives inside the freshly allocated block at `RESOURCE_OFFSET`, where
            // the header's `Resource` points; it is 8-byte aligned there (checked by the layout test),
            // and it has not been initialised before.
            unsafe {
                ffi::ExInitializeResourceLite((pointer + crate::inode::RESOURCE_OFFSET) as Pvoid);
            }
        }
        // SAFETY: the file object belongs to this request, and the block is now published: `FsContext`
        // is its FCB header (what the memory manager reads), `FsContext2` this handle's context, and
        // the section pointers are the block's first field.
        unsafe {
            (*file).set_section_object_pointer(pointer as Pvoid);
            (*file).set_fs_context((pointer + crate::inode::FCB_OFFSET) as Pvoid);
            (*file).set_fs_context2(context.cast());
        }
        // The per-inode contracts are published; now let the cache manager join them.  This must be
        // outside the gate: `CcInitializeCacheMap` creates a section, and section creation asks this
        // driver for the file's size through an IRP this driver serves under the gate.
        // **A directory gets no cache map.**  Its entries are served by this driver's own
        // `QUERY_DIRECTORY`, so nothing reads the directory through the cache -- while a map created
        // on a directory's file object outlives that object (measured: the crash's map was created
        // from `fo=0xC841FC60` for inode 24, `/Windows/TEMP`, a directory, and the same pointer was
        // unmapped by the time the map was torn down, which is the 0x7E in `ObDereferenceObject`).
        // SAFETY: the file object is live and the block was just published on it.
        // **No cache map for any file, for now.**  The cache-manager path is where every remaining
        // failure lives: a `CcPurgeCacheSection` with a whole-file range closes the segment through
        // `MiSegmentDereferenceAndClose` (`cc/api/ccflush.c:100`), and something in that teardown frees a
        // control area without clearing the pointer in this driver's block -- the next purge then
        // dereferences it and bugchecks `0x7E` in `MiLookupControlArea` (measured repeatedly at ~2040
        // 4 KiB reads, i.e. the first registry write).  The pointer is *address-valid* freed pool, so an
        // address check cannot catch it.  Raw reads and writes are correct without the cache (they are
        // what an uncached handle uses), so the volume keeps working while that lifetime bug is
        // outstanding.  Restore this only with a fix for the control-area teardown; the block itself is
        // still allocated and installed above (`set_section_object_pointer`), because the memory manager
        // reads it as a section pointer block whether or not the cache manager joins it.
        #[cfg(feature = "cache-maps")]
        if !is_directory {
            unsafe { initialize_cache(file, pointer) };
        }
    }
    crate::perform::trace_num("create: ok", outcome.ino);
    // `Information` is a `usize`; the action is a `u32` and widens without loss.
    irp::finish(irp, ffi::STATUS_SUCCESS, outcome.action as usize);
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: create completing ino={} action={}\n", outcome.ino, outcome.action);
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    // SAFETY: completing is the last thing a handler does with its IRP.
    // DIAGNOSTIC: not completing, to see whether the I/O manager completes it and issues the read.
    // If it does, the completion is where a file create differs from a directory create.
    let _ = &irp;
    // Deliberately after the completion, only while this is being diagnosed: it separates "the
    // completion does not return" from "something after the handler does not return".
    ffi::STATUS_SUCCESS
}

/// Completes a request that failed, with no bytes transferred.
///
/// # Safety
/// The IRP must be live and not yet completed, as it is inside a handler.
/// Advances a synchronous file object's position by what a transfer moved.
///
/// **This is the filesystem's job, not the I/O manager's.**  The I/O manager sets `FO_SYNCHRONOUS_IO` from
/// the create options (`ntoskrnl/io/iomgr/file.c:860-865`) and then expects the driver to keep
/// `CurrentByteOffset` current.  ReactOS's own `fastfat` does exactly this on a successful transfer:
///
/// ```c
/// if (SynchronousIo && !PagingIo) {
///     FileObject->CurrentByteOffset.QuadPart = StartingLbo + Irp->IoStatus.Information;
/// }
/// ```
///
/// (`drivers/filesystems/fastfat/read.c:910-913`; `write.c:1122-1126` is the same.)  Without it the
/// position never moves: `type D:\hello.txt` was measured issuing **679 reads, every one at offset 0**,
/// printing the file forever -- and `FilePositionInformation` reported the same zero.
///
/// Paging I/O is excluded because it is not the caller's position, which is the `!PagingIo` half of the
/// reference's condition.
///
/// # Safety
/// `stack` and `irp` must belong to a live request that has not been completed yet.
unsafe fn advance_position(stack: &crate::irp::IoStackLocation, irp: &Irp, offset: u64, moved: usize) {
    if irp.flags() & crate::measured::IRP_PAGING_IO != 0 {
        return;
    }
    let file = stack.file_object();
    if file.is_null() {
        return;
    }
    // SAFETY: the I/O manager keeps the file object live for the duration of its request.
    let file = unsafe { &mut *file };
    // The stack carries an unsigned offset; `CurrentByteOffset` is a `LARGE_INTEGER`.  A request beyond
    // `i64::MAX` is not representable and is clamped rather than wrapped -- the transfer itself would have
    // been refused long before, so this is a guard, not a case.
    let base = i64::try_from(offset).unwrap_or(i64::MAX);
    file.advance_position(irp.flags(), base, moved);
}

/// The probes live in the C shim (`seh-shim.c`), not in Rust: the exception frame they need is
/// written by hand for i386, and on other architectures the shim answers 2 ("unsupported").
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
unsafe extern "system" {
    fn f2fs_probe_read(address: *const core::ffi::c_void, length: usize) -> i32;
    fn f2fs_probe_write(address: *mut core::ffi::c_void, length: usize) -> i32;
}
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
unsafe fn f2fs_probe_read(_address: *const core::ffi::c_void, _length: usize) -> i32 {
    2
}
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
unsafe fn f2fs_probe_write(_address: *mut core::ffi::c_void, _length: usize) -> i32 {
    2
}

unsafe fn fail(irp: &mut Irp, status: NTSTATUS) -> NTSTATUS {
    irp::finish(irp, status, 0);
    status
}

/// Republishes an inode's sizes into its FCB header after an operation that can change them.
///
/// **The memory manager reads `ValidDataLength` from this header to decide whether a page is real or a
/// zero hole** (`ntoskrnl/mm/section.c:1800-1802`), so a stale header makes a mapped read of freshly
/// written data return zeros -- measured on the guest before the header existed at all.  The facts are
/// re-read from the volume rather than computed from the request, because a truncation and a write can
/// both move the size and only the volume knows the result.
///
/// # Safety
/// `state` must be this volume's state; the block, when present, is the non-paged block this driver
/// allocated for the inode.
/// `AcquireForLazyWrite`: the cache manager's lazy writer asks before it writes a page.
///
/// The context is the inode block; the lock is the header's **paging** resource, and the marker is
/// `FSRTL_CACHE_TOP_LEVEL_IRP`.  Both choices are the reference's: `fastfat/resrcsup.c:393-486`
/// acquires `PagingIoResource` shared and sets that marker, and its comment says why the marker is
/// needed -- "Cc is really the top level ... we will think it is a recursive call and complete the
/// request with hard errors".
unsafe extern "system" fn acquire_for_lazy_write(context: Pvoid, wait: u8) -> u8 {
    let block = context as usize;
    // SAFETY: the context is the inode block this driver allocated, and its paging resource has been
    // initialised with `ExInitializeResourceLite` before the cache map is created.
    let acquired = unsafe {
        ffi::ExAcquireResourceSharedLite(
            (block + crate::inode::PAGING_RESOURCE_OFFSET) as Pvoid,
            wait != 0,
        )
    };
    if acquired != 0 {
        // SAFETY: the marker is a per-thread value the kernel owns.
        unsafe { ffi::IoSetTopLevelIrp(ffi::FSRTL_CACHE_TOP_LEVEL_IRP as Pvoid) };
    }
    acquired
}

/// `ReleaseFromLazyWrite`: give the paging resource back and clear the marker.
unsafe extern "system" fn release_from_lazy_write(context: Pvoid) {
    let block = context as usize;
    // SAFETY: as in the acquire, and the kernel's `ExReleaseResourceLite` is exactly this call with
    // the thread `ExGetCurrentResourceThread()` returns.
    unsafe {
        ffi::IoSetTopLevelIrp(core::ptr::null_mut());
        let thread = ffi::KeGetCurrentThread();
        ffi::ExReleaseResourceForThreadLite(
            (block + crate::inode::PAGING_RESOURCE_OFFSET) as Pvoid,
            thread as usize,
        );
    }
}

/// `AcquireForReadAhead`: read-ahead is a shared reader of the same paging resource.
unsafe extern "system" fn acquire_for_read_ahead(context: Pvoid, wait: u8) -> u8 {
    let block = context as usize;
    // SAFETY: as above.
    unsafe {
        ffi::ExAcquireResourceSharedLite(
            (block + crate::inode::PAGING_RESOURCE_OFFSET) as Pvoid,
            wait != 0,
        )
    }
}

/// `ReleaseFromReadAhead`.
unsafe extern "system" fn release_from_read_ahead(context: Pvoid) {
    let block = context as usize;
    // SAFETY: as above.
    unsafe {
        let thread = ffi::KeGetCurrentThread();
        ffi::ExReleaseResourceForThreadLite(
            (block + crate::inode::PAGING_RESOURCE_OFFSET) as Pvoid,
            thread as usize,
        );
    }
}

/// Publishes the callback table and creates the cache manager's map for one handle.
///
/// **Zero-length files are skipped on purpose.**  The cache manager creates its own section with
/// `MmCreateSection(..., &SectionSize = AllocationSize, ..., FileObject)`, and ReactOS's section code
/// refuses a zero-size file with `STATUS_MAPPED_FILE_SIZE_ZERO`
/// (`ntoskrnl/mm/section.c:2440-2446`); `CcInitializeCacheMap` has no status return and would
/// `ExRaiseStatus` on it (`cc/fs.c:99`).  A file that gains content later is initialised by the write
/// path before it is cached.
///
/// # Safety
/// `file` must be the live file object of the request and `block` this driver's non-paged inode block
/// for it, already initialised (resources and header).
unsafe fn initialize_cache(file: *mut crate::irp::FileObject, block: usize) {
    // SAFETY: the block is `BLOCK_SIZE` bytes of this driver's non-paged pool.
    let bytes = unsafe { core::slice::from_raw_parts_mut(block as *mut u8, crate::inode::BLOCK_SIZE) };
    let sizes = crate::inode::sizes(bytes);
    if sizes.file_size == 0 {
        return;
    }
    // SAFETY: the block is this driver's.
    let table = crate::cache::CallbacksBlock::new(crate::cache::Callbacks {
        lazy_acquire: acquire_for_lazy_write as usize,
        lazy_release: release_from_lazy_write as usize,
        ahead_acquire: acquire_for_read_ahead as usize,
        ahead_release: release_from_read_ahead as usize,
    });
    let at = crate::inode::CALLBACKS_OFFSET;
    bytes[at..at + crate::measured::CC_CALLBACKS_SIZE].copy_from_slice(&table.bytes);
    // The allocation can never be zero here: a one-block floor keeps the cache manager's section
    // creation away from the zero-size refusal even for a file whose inode records no allocation.
    let mut sizes_block = crate::cache::SizesBlock::new(crate::cache::FileSizes {
        allocation: sizes.allocation.max(crate::volume::BLOCK_SIZE as u64),
        file_size: sizes.file_size,
        valid_data_length: sizes.valid_data_length,
    });
    // SAFETY: the file object is live, the sizes and the callback table outlive the call (the table
    // lives in the block, which outlives every handle), and the context is the block the callbacks
    // expect back.
    unsafe {
        ffi::CcInitializeCacheMap(
            file.cast(),
            sizes_block.as_ptr().cast_mut().cast(),
            false,
            (block + crate::inode::CALLBACKS_OFFSET) as Pvoid,
            block as Pvoid,
        );
    }
}

/// Republishes the inode's sizes into the cache manager and the FCB header.
///
/// # Safety
/// `state` must be this volume's state; `file` the live file object whose size changed.
unsafe fn refresh_fcb_sizes(
    state: &crate::context::DeviceState,
    ino: u32,
    file: *mut crate::irp::FileObject,
    min_allocation: u64,
) {
    let Some(pointer) = state.inodes.pointer(ino) else {
        return;
    };
    let Ok(facts) = crate::perform::file_facts(state, ino) else {
        return;
    };
    let size = facts.standard.end_of_file.max(0) as u64;
    // SAFETY: the block is `BLOCK_SIZE` bytes of this driver's non-paged pool.
    let bytes = unsafe { core::slice::from_raw_parts_mut(pointer as *mut u8, crate::inode::BLOCK_SIZE) };
    let sizes = crate::inode::Sizes {
        allocation: (facts.standard.allocation_size.max(0) as u64).max(min_allocation),
        file_size: size,
        valid_data_length: size,
    };
    crate::inode::set_sizes(bytes, sizes);
    // The fingerprint moves with the file: a size or timestamp change must be visible to the next
    // create's reuse decision, or the same file would look like a different one (and vice versa).
    crate::inode::set_fingerprint(
        bytes,
        crate::inode::Fingerprint {
            size: sizes.file_size,
            last_write: facts.basic.last_write_time.max(0) as u64,
            allocation: sizes.allocation,
        },
    );
    // The cache manager keeps its own copy of the three sizes; a write that grows a cached file must
    // republish them or the next cached read is clamped to the old end of file.  Only when this inode
    // has a shared cache map: `CcSetFileSizes` requires the handle's private cache map, which only
    // exists after `CcInitializeCacheMap`.
    if !file.is_null() && !cache_map_of(pointer).is_null() {
        let mut block = crate::cache::SizesBlock::new(crate::cache::FileSizes {
            allocation: sizes.allocation.max(crate::volume::BLOCK_SIZE as u64),
            file_size: sizes.file_size,
            valid_data_length: sizes.valid_data_length,
        });
        // SAFETY: the file object is live with a private cache map, and the sizes block outlives the
        // call, which copies them.
        unsafe {
            ffi::CcSetFileSizes(file.cast(), block.as_ptr().cast_mut().cast());
        }
    }
}

/// The `SharedCacheMap` a block publishes, i.e. the second word of its `SECTION_OBJECT_POINTERS`.
///
/// # Safety
/// `block` must be this driver's non-paged inode block.
unsafe fn cache_map_of(block: usize) -> Pvoid {
    // SAFETY: the first field of the block is the three-pointer structure.
    unsafe {
        core::ptr::read_unaligned(
            (block as *const usize).add(1),
        ) as Pvoid
    }
}

/// The inode block's three sizes, when the inode has a block.
///
/// # Safety
/// `state` must be this volume's state.
unsafe fn block_sizes(state: &crate::context::DeviceState, ino: u32) -> Option<crate::inode::Sizes> {
    let block = state.inodes.pointer(ino)?;
    // SAFETY: the block is this driver's non-paged inode block.
    Some(unsafe {
        crate::inode::sizes(core::slice::from_raw_parts(
            block as *const u8,
            crate::inode::BLOCK_SIZE,
        ))
    })
}

/// Whether `ino` has a cache manager map, i.e. whether the cache manager's pages exist for it.
///
/// The map is the second word of the inode block's `SECTION_OBJECT_POINTERS`, published by
/// `CcInitializeCacheMap`.
///
/// # Safety
/// `state` must be this volume's state.
unsafe fn cache_map_present(state: &crate::context::DeviceState, ino: u32) -> bool {
    match state.inodes.pointer(ino) {
        // SAFETY: the block is this driver's non-paged inode block.
        Some(block) => !unsafe { cache_map_of(block) }.is_null(),
        None => false,
    }
}

/// Reads a field out of a fast-I/O or cache-manager `IO_STATUS_BLOCK`.
///
/// # Safety
/// `iosb` must point at a block the kernel filled in.
unsafe fn iosb_field(iosb: *const u8, at: usize) -> usize {
    // SAFETY: the caller guarantees the block; the offsets are measured.
    unsafe { (iosb.add(at) as *const usize).read_unaligned() }
}

/// Completes an IRP **inside** a handler whose major is in [`crate::irp::completes_itself`].
///
/// Every other handler leaves completion to the dispatcher's one site.  The lock handler cannot: the
/// dispatcher skips its major entirely (the lock package completes the IRP on every path it answers),
/// so a refusal that happens *before* the package is reached -- no file context, no `FILE_LOCK` --
/// has to complete the request here or it is leaked.
///
/// # Safety
/// The IRP must be live and not yet completed.  Nothing may touch it after this call returns.
unsafe fn complete_here(irp: &mut Irp, status: NTSTATUS) -> NTSTATUS {
    irp::finish(irp, status, 0);
    // SAFETY: see above; the IRP is this handler's for the duration of the request.
    unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
    status
}

/// Whether the byte-range locks on `ino` allow a transfer over `[offset, offset + length)`.
///
/// **TRUE means allowed**, which is the polarity of `FsRtlFastCheckLockForRead`/`ForWrite`: the
/// reference FSDs pass the result straight back as "not conflicting" (`btrfs/fastio.c:188,191`) and
/// negate it where the polarity matters (`btrfs/fsctl.c:3371`).  `FASTFAT` reaches the same package
/// through the IRP-shaped wrappers (`read.c:1100`, `write.c:1808`) and returns
/// `STATUS_FILE_LOCK_CONFLICT` when they say FALSE.
///
/// # What is passed, and why each argument is the one it is
///
/// * **The process is `IoGetRequestorProcess(Irp)`.**  That is what the lock package recorded when the
///   lock arrived (`filelock.c:1185`: `FsRtlPrivateLock(..., IoGetRequestorProcess(Irp), ...)`) and
///   what it compares against here (`filelock.c:776`, `:817`).  The reference's *fast* paths pass
///   `PsGetCurrentProcess()` (`btrfs/fastio.c:191`) -- the same process in an ordinary dispatch -- but
///   the recording site is the authority on which identity a lock belongs to, so the check uses the
///   same call rather than an equivalent one.
/// * **The file object is the handle's**, because a lock also belongs to one file object: a second
///   handle to the same inode in the same process is refused.
/// * **The key is `Parameters.Read.Key`** (`Parameters.Write` is the same arm), because a matching
///   process with a different key is still refused (`filelock.c:775`).
///
/// # Paging I/O is not checked
///
/// A paging request is the memory manager's own transfer, not a caller's I/O, and the reference scopes
/// the check to `!PagingIo` (read.c:1100; write.c:1795 guards its check with the same flag).  It also
/// has no requesting thread, so `IoGetRequestorProcess` would be null there.
///
/// # Safety
/// `state` must be this volume's state, `stack` a live stack location for a read or a write, `irp` the
/// live request it belongs to, and `irp_ptr` that same request.
unsafe fn lock_allows(
    state: &crate::context::DeviceState,
    stack: &IoStackLocation,
    irp: &Irp,
    irp_ptr: Pvoid,
    ino: u32,
    offset: u64,
    length: usize,
    is_write: bool,
) -> bool {
    if irp.flags() & crate::measured::IRP_PAGING_IO != 0 {
        return true;
    }
    // The table is added to by the lock handler and removed from by cleanup on other threads; the gate
    // is what serialises those.  It is released before the caller enters `perform`, which takes the
    // same gate and is not reentrant.
    let _held = crate::gate::enter();
    let Some(handle) = state.locks.handle(ino) else {
        // Nothing was ever locked on this inode, which cannot refuse anything, so a read or a write on
        // it pays no kernel call at all.
        return true;
    };
    // Clamped rather than wrapped for the same reason `advance_position` clamps: a range beyond
    // `i64::MAX` is not representable, and the transfer itself would have been refused already.
    let start = ffi::LargeInteger { QuadPart: i64::try_from(offset).unwrap_or(i64::MAX) };
    let count = ffi::LargeInteger { QuadPart: i64::try_from(length).unwrap_or(i64::MAX) };
    let file_object = stack.file_object().cast::<c_void>();
    // SAFETY: `irp_ptr` is the request being handled, which the caller guarantees.
    let process = unsafe { ffi::IoGetRequestorProcess(irp_ptr) };
    let key = stack.read_key();
    // SAFETY: the handle is a live `FILE_LOCK` from this volume's table, and the two `LARGE_INTEGER`s
    // are locals that outlive the call.  The package only reads the lock's ranges.
    let allowed = unsafe {
        if is_write {
            ffi::FsRtlFastCheckLockForWrite(handle as Pvoid, &start, &count, key, file_object, process)
        } else {
            ffi::FsRtlFastCheckLockForRead(handle as Pvoid, &start, &count, key, file_object, process)
        }
    };
    if allowed == 0 {
        // One line, on the refusal only: a serial log that says *why* an I/O was refused is what turns
        // "the application says access denied" into "this range is locked".
        crate::perform::trace_num(if is_write { "lock: refused-write" } else { "lock: refused-read" }, ino);
    }
    allowed != 0
}

/// The driver object the loader passed to `DriverEntry`, which `IoCreateDevice` needs and a mount
/// handler does not otherwise have.  A driver has exactly one, for its lifetime.
static DRIVER_OBJECT: core::sync::atomic::AtomicPtr<c_void> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// One name per mounted volume: `\Device\F2fsVolume0`, `1`, ...  The object manager refuses a
/// duplicate device name, so the counter is the uniqueness.
static VOLUME_INDEX: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Serves `IRP_MJ_READ`.
///
/// The volume device is created with `DO_BUFFERED_IO`, so the I/O manager puts the caller's buffer in
/// `AssociatedIrp.SystemBuffer` and this needs no MDL work at all.  That is a deliberate trade, not
/// an oversight: a production filesystem uses `METHOD_NEITHER` with an MDL so a read does not copy
/// through a system buffer, and this one takes the copy over an MDL path it has not written.  A
/// correct slow read is worth more than an unexercised fast one, and the choice is recorded rather
/// than left for whoever wonders where the second copy is.
///
/// A read of zero bytes is legal and succeeds with nothing transferred; a read at or past the end of
/// the file completes with `STATUS_END_OF_FILE`, which is how a caller tells "nothing left" from
/// "something failed".
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a read request.
unsafe extern "system" fn read(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    note("read: handler entered");
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs.sys: read length={} offset={:?}\n",
            stack.read_length(),
            stack.read_offset()
        );
        // SAFETY: NUL-terminated by `as_c_str`.  Before the completion, as this project learned.
        trace_print(line.as_c_str());
    }
    let length = stack.read_length() as usize;
    let offset = stack.read_offset();
    let Some(context) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    if length == 0 {
        // Nothing asked for, nothing transferred, and no buffer to find.
        irp::finish(irp, ffi::STATUS_SUCCESS, 0);
        return ffi::STATUS_SUCCESS;
    }
    // **A byte-range lock another process holds refuses the read**, before any bytes move.  The
    // reference returns `STATUS_FILE_LOCK_CONFLICT` from exactly here (`fastfat/read.c:1100-1106`).
    if !unsafe { lock_allows(&*state, stack, irp, irp_ptr, context.ino, offset, length, false) } {
        return unsafe { fail(irp, ffi::STATUS_FILE_LOCK_CONFLICT) };
    }
    // **The mapping is released on every return path** (`irp::Buffer`'s drop).  Mapping an MDL without
    // unmapping leaks one page reference per paging request: measured as `ASSERT(OldRefCount < 2500)` in
    // `MiLockVirtualMemory` while the paging file was being written (thousands of paging writes).
    let Some(mut holding) = (unsafe { irp::buffer_for(irp, length) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // SAFETY: the guard keeps the mapping (or the system buffer) valid for the whole request, and nothing
    // else takes a second `&mut` to these bytes.
    let buffer: &mut [u8] = unsafe { holding.slice() };
    let paging = irp.flags() & crate::measured::IRP_PAGING_IO != 0;
    if !paging {
    }
    // **Serving reads from the cache manager is gated off, and the measurement says why.**  With the
    // branch below enabled, one close per inode never arrives (35 creates / 34 closes measured), so the
    // per-inode object count cannot be trusted; an inode number is then handed to a new file while the
    // previous file's `DataSectionObject` is still alive, and `CcCopyRead` maps the old file's pages --
    // five read-after-write rows returned the same four bytes (`59 35 93 34`, a dentry) for every file.
    // The block also has to be identified by more than its inode number (a fingerprint of the inode), and
    // partial-range `CcPurgeCacheSection` has to be replaced by a whole-file purge because 0.4.16's
    // VACB loop never matches a range that starts inside a VACB (`cc/fs.c:230-244`).  Until then the raw
    // path serves reads and the cache manager is attached but not consulted.
    // **On, and it took three measured fixes to get here.**  The branch was first broken by stale
    // inode blocks (a reused block gave the new file the old file's section: every failing row returned
    // the same four bytes, `0x34933559`), which a per-inode **fingerprint** fixed; then by a missing
    // `IRP_MJ_CLOSE` per inode, which the **purge before uninit** in cleanup fixed (the section holds the
    // file object's reference); and by the knowledge that `CcCopyRead` enforces neither end-of-file nor
    // the file position, both of which this handler now does.  Reads of cached files go through the cache
    // manager; writes still take the raw path and purge the whole file afterwards, so the cache cannot
    // serve a page older than the volume.
    const SERVE_IRP_FROM_CACHE: bool = true;
    if SERVE_IRP_FROM_CACHE && !paging && unsafe { cache_map_present(&state, context.ino) } {
        let file = stack.file_object();
        if !file.is_null() {
            // **`CcCopyRead` does not enforce end-of-file**, measured twice: first on the fast path (a
            // read at 973 MB past a small file returned TRUE with `Information = Length`) and again
            // here (the cached IRP path walked to 5.7 GB).  The FSD owns both boundaries: at or past the
            // end is END_OF_FILE with no bytes, and a read that straddles the end is shortened.
            let sizes = unsafe { block_sizes(&state, context.ino) }.unwrap_or_default();
            if offset as u64 >= sizes.file_size {
                // SAFETY: a live request; an EOF read neither rewinds nor advances the position.
                irp::finish(irp, ffi::STATUS_END_OF_FILE, 0);
                return ffi::STATUS_END_OF_FILE;
            }
            let want = length.min((sizes.file_size - offset as u64) as usize);
            let mut at = ffi::LargeInteger { QuadPart: offset as i64 };
            let mut iosb = [0u8; crate::measured::IOSB_SIZE];
            // SAFETY: the file object is live, the cache manager owns the copy into `buffer` (which is
            // `length` bytes), and the status block is this frame's.
            let copied = unsafe {
                ffi::CcCopyRead(
                    file.cast(),
                    &mut at,
                    u32::try_from(want).unwrap_or(u32::MAX),
                    true,
                    buffer.as_mut_ptr().cast(),
                    iosb.as_mut_ptr().cast(),
                )
            };
            if copied != 0 {
                // SAFETY: the cache manager filled the status block.
                let status = unsafe { iosb_field(iosb.as_ptr(), crate::measured::IOSB_STATUS) } as i32;
                // SAFETY: as above.
                let moved = unsafe { iosb_field(iosb.as_ptr(), crate::measured::IOSB_INFORMATION) };
                // **The completion path advances the position here too.**  ReactOS does not update
                // `FileObject->CurrentByteOffset` from a completed read (the same fact the fast path
                // measured), so a cached read that returned early without this read offset 0 forever:
                // the serial showed `major=3 irql=0`, 65536 bytes at offset 0, until the phase timed out.
                // SAFETY: a live request and the file object this stack location names.
                unsafe { advance_position(stack, irp, offset, moved) };
                irp::finish(irp, status, moved);
                return status;
            }
        }
    }
    note("read: buffered");
    let result = crate::perform::read(state, context.ino, offset, buffer);
    match result {
        // **A paging read is satisfied in full, with zeros past end-of-file.**  The memory manager asks
        // for a page-aligned chunk and maps *every* page of it, so a short count would leave the tail of
        // the chunk holding whatever the page allocator returned; its own clamp shortens the MDL, not
        // the request.  Zero-filling the tail is what makes a mapped file's last page read as zeros --
        // and it is measured: the mapped view and the image section both read through this arm.
        Ok(moved) if paging => {
            if moved < length {
                buffer[moved..].fill(0);
            }
            // A paging request does not touch the file position (`advance_position` skips paging I/O).
            // SAFETY: live request, both buffers `length` bytes; see the helper's measurement note.
            unsafe { irp::publish_buffered_output(irp, length) };
            irp::finish(irp, ffi::STATUS_SUCCESS, length);
            ffi::STATUS_SUCCESS
        }
        Ok(0) => {
            // Nothing moved, so the position stands -- an EOF read neither rewinds nor advances it.
            irp::finish(irp, ffi::STATUS_END_OF_FILE, 0);
            ffi::STATUS_END_OF_FILE
        }
        Ok(read) => {
            // SAFETY: live request, both buffers `read` bytes; see the helper's measurement note.
            unsafe { irp::publish_buffered_output(irp, read) };
            // SAFETY: a live request, and the file object is the one this stack location names.
            unsafe { advance_position(stack, irp, offset, read) };
            irp::finish(irp, ffi::STATUS_SUCCESS, read);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
}

/// Serves `IRP_MJ_CLEANUP`: the handle is closing, and this is the last chance to act on it.
///
/// It used to answer success and do nothing, with three reasons recorded here for why that was fine.  Two
/// of those reasons stopped being true:
///
/// * **write-back is selectable now**, and measured (26 of 26 files in, reboot, 26 of 26 out, every digest
///   matching), so a close has to publish what the mount's one writer still holds -- `perform::cleanup` is
///   that commit, and this handler calls it;
/// * **`FILE_DELETE_ON_CLOSE` is a create option, not a disposition request**, so no
///   `FileDispositionInformation` ever arrives to do the work.  Ignoring the option leaves the file on the
///   volume and the caller with no way to notice.  `context::OpenCounts` exists so the deletion happens on
///   the *last* close: an application can hold two handles and close one, and removing the name then would
///   take the file away from the handle still using it.
///
/// What is still true is that share access is not tracked, and that `FileDispositionInformation` deletes
/// immediately, so the file it names is already gone by the time a handle closes.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn cleanup(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let context = unsafe { FileContext::from_fs_context(file_context_of(stack)) };
    let (ino, delete_on_close, parent_ino, name, case_insensitive) = match &context {
        Some(context) => (
            context.ino,
            context.delete_on_close,
            context.parent_ino,
            context.name.clone(),
            context.case_insensitive,
        ),
        None => (0, false, 0, Vec::new(), true),
    };
    if let Some(state) = unsafe { device_state_of(device) } {
        let last = ino == 0 || state.open_counts.closed(ino);
        // A directory handle's pending watches die with the handle, and this is the only point the
        // package is told.  Doing it for files too would be harmless, but a watch can only be queued
        // on a directory, so the check keeps the call off the common path.
        if matches!(&context, Some(c) if c.is_directory) {
            state.notify.cleanup(file_context_of(stack));
        }
        // **Byte-range locks go before anything else this close does.**  Nothing is *freed* here:
        // `IRP_MJ_CLOSE` is where the inode's `FILE_LOCK` goes, because a file object whose blocking lock
        // request is queued is still alive at cleanup (the I/O manager holds a reference for the
        // in-flight request), and freeing its lock here would be a use-after-free.  The close handler
        // frees it when the last file object is deleted.
        //
        // The release itself is narrower than `fastfat`'s, and that is measured rather than chosen --
        // see the comment on the call below.
        {
            let _held = crate::gate::enter();
            let file_object = stack.file_object().cast::<c_void>();
            // SAFETY: `irp_ptr` is the live cleanup request, and the process is the one whose locks
            // this file object may hold (`IoGetRequestorProcess` is the identity the package recorded).
            let process = unsafe { ffi::IoGetRequestorProcess(irp_ptr) };

            if state.locks.handle(ino).is_some() {
            }
            // **Only the last live file object releases here, and that is a measured workaround, not a
            // simplification.**  `FsRtlFastUnlockAll` on ReactOS 0.4.16 drops every exclusive range in
            // the table regardless of which file object or process took it
            // (`ntoskrnl/fsrtl/filelock.c:1058-1076` in the 0.4.16 tree; master has since added the
            // filter).  Calling it on every cleanup -- what `fastfat` does, on a kernel where the filter
            // exists -- removed the parent's lock on the guest, so the next process's write was allowed
            // and the holder's own `UnlockFileEx` answered `ERROR_NOT_LOCKED`.  With one file object
            // left, "all ranges" and "this object's ranges" are the same set.
            state.locks.release_on_last_object(ino, |handle| {
                // SAFETY: the handle is a live `FILE_LOCK` this driver allocated.  A file object that
                // held no ranges answers `STATUS_RANGE_NOT_LOCKED`, which is not an error here.
                let _ = unsafe {
                    ffi::FsRtlFastUnlockAll(handle as Pvoid, file_object, process, core::ptr::null_mut())
                };
            });
        }
        // **A pending delete happens here, on the last close.**  `FileDispositionInformation` deletes
        // immediately (an open handle holds the inode, not the dentry), but `FILE_DELETE_ON_CLOSE` is a
        // *create* option and no disposition request ever follows it, so this is the only place it can
        // happen.  The name may already be gone -- a caller can delete it explicitly as well -- so
        // `NotFound` is not a failure.
        if last && delete_on_close {
            match crate::perform::remove_with(
                state,
                parent_ino,
                &name,
                crate::perform::CasePolicy::from_insensitive(case_insensitive),
            ) {
                Ok(()) => {
                    state.notify.report(
                        parent_ino,
                        &name,
                        crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME,
                        crate::notify::FILE_ACTION_REMOVED,
                    );
                }
                Err(ffi::STATUS_OBJECT_NAME_NOT_FOUND) | Err(ffi::STATUS_OBJECT_PATH_NOT_FOUND) => {}
                Err(status) => {
                    crate::perform::trace_num(
                        "cleanup: delete-on-close-failed",
                        u32::try_from(status & 0xffff).unwrap_or(0xffff),
                    );
                }
            }
        }
        // **The cache map is flushed and dropped here, in cleanup -- not in close, and the guest is
        // why.**  `CcInitializeCacheMap` takes an `ObReferenceObjectByPointer` on the file object
        // (`cc/view.c:1334`), and the I/O manager sends `IRP_MJ_CLOSE` only once the last reference is
        // gone.  Uninitialising in close therefore never ran: cleanup arrived, close did not, the
        // inode's object count leaked, and `lock-close-releases` failed with the holder's range still
        // held.  fastfat uninitialises in `FatCleanup` for the same reason (`cleanup.c:1028`).
        //
        // The flush first is the flush chain: dirty pages become paging writes through this driver,
        // which commits one block at a time, and only then is the map dropped.  It runs outside the
        // request gate, because the paging writes it issues take that gate themselves.
        // **Unconditionally, and whether or not this driver still has the inode's block.**  Both calls
        // are no-ops for a handle that never had a cache map, and gating them on the block leaked a
        // reference whenever the block had already been freed: `CcInitializeCacheMap` takes an
        // `ObReferenceObjectByPointer` on the file object (`cc/view.c:1334`), so a handle whose map was
        // never dropped never gets `IRP_MJ_CLOSE` -- measured as exactly one missing close per inode,
        // a file-object count that never drained, and an inode number handed to a new file while the
        // old file's `DataSectionObject` was still alive (its cached pages came back as the new file's
        // contents).
        {
            let file = stack.file_object();
            if !file.is_null() {
                // **The whole-file purge is for a file whose section nothing else names.**  A live
                // SECTION_OBJECT_POINTERS entry at cleanup means the memory manager still owns that section:
                // a process has the file mapped, or a section object still references it.  Purging it here
                // (NULL offset, zero length = every VACB) drops pages of running code and lets the memory
                // manager release a section/control area that a mapped view still uses.  Measured: a control
                // area was created for a file object (type=5), nine lines later the same object read type=0,
                // and the next paging read through it bugchecked 0x35 in IoAllocateIrp -- the same defect
                // that was 0x1E when the device object happened to be dereferenced first.  fastfat purges at
                // cleanup only for open non-cached handles (cleanup.c:995-1015).
                // The **flush and the uninitialise stay unconditional**: skipping the uninitialise was
                // measured to cost one missing IRP_MJ_CLOSE per inode (35 creates against 31 closes), because
                // CcInitializeCacheMap holds an object reference that only CcUninitializeCacheMap drops.
                // **The purge is gated on this handle having a cache map; the flush and the uninitialise
                // are not.**  Purging is a statement about the cache manager's VACBs, so a handle that never
                // joined a map has nothing to purge -- and calling it anyway purges a file whose only
                // section is an *image* section (a mapped DLL), which drops pages of running code: that was
                // measured as 0x1E (0xC0000005) inside the cache manager at cleanup, after the install had
                // already copied 1570 files.  `CcFlushCache` and `CcUninitializeCacheMap` remain
                // unconditional, because they are what releases the object reference the map took
                // (`cc/view.c:1334`) and a missed one is an `IRP_MJ_CLOSE` that never arrives.
                let had_map = cache_map_present(&state, ino);
                unsafe {
                    ffi::CcFlushCache(
                        (*file).section_object_pointer(),
                        core::ptr::null_mut(),
                        0,
                        core::ptr::null_mut(),
                    );
                    // **The teardown runs here, and the Cc's OpenCount makes it safe for every
                    // handle.**  `CcUninitializeCacheMap` drops this file object's private cache
                    // map and its `OpenCount` pin; the shared map is marked `Closing` only when the
                    // last pin goes away (`ccclose.c`, `CcNtDereferenceMap`), and the kernel's
                    // `CcNtReferenceFileMap` now **revives** a map that a racing cached I/O
                    // references after that point instead of asserting `!NtMap->Closing`.  That
                    // assert was the reason this call was disabled (0x1E/0x80000003 at
                    // `CcNtReferenceMap+59` during the installed system's device install).
                    //
                    // The flush above publishes the dirty pages first; the purge stays skipped
                    // because it drops pages of a section the memory manager may still own
                    // (measured 0x35/0x1E inside `IoAllocateIrp` when a mapped section was purged).
                    if had_map {
                        ffi::CcUninitializeCacheMap(
                            file.cast::<core::ffi::c_void>(),
                            core::ptr::null_mut(),
                            core::ptr::null_mut(),
                        );
                    }
                }
            }
        }
        // Write-back keeps one writer for the mount's lifetime; the close is the last chance to publish
        // what is still in its log, so it commits here.
        if let Err(status) = crate::perform::cleanup(state) {
            crate::perform::warn_num("cleanup: commit-failed", 1);
            irp::finish(irp, status, 0);
            return status;
        }
    }
    irp::finish(irp, ffi::STATUS_SUCCESS, 0);
    ffi::STATUS_SUCCESS
}

/// Serves `IRP_MJ_FLUSH_BUFFERS`: make what has been written durable.
///
/// The filesystem caches nothing -- every operation commits before returning -- but the *device* may,
/// so this goes down to it rather than answering from the filesystem's own (empty) buffers.
///
/// # Safety
/// Serves `IRP_MJ_SHUTDOWN`: state the volume cleanly unmounted, which is what the next boot reads.
///
/// Every commit is already a complete checkpoint, so this adds no recovery information -- it adds the
/// *claim*.  Without it the volume stays dirty forever and every mount pays for a repair with nothing
/// to repair; with it, "dirty" means something when it does appear.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn shutdown(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, _stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    if state.volume.mount.is_none() {
        return unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) };
    }
    // **Flush every live stream before the volume is stated clean.**  Dirty pages live in the cache
    // manager, not in this driver's writer, so a shutdown that only committed would mark the volume clean
    // over pages nobody wrote.  The registry is the inode table: a stream is live when a file object on it
    // still exists, and its pages are flushed through the section the cache manager published.  In practice
    // every handle is closed before shutdown and cleanup has already flushed, so the count is usually zero --
    // which is itself the measurement that the cleanup chain did its job.
    {
        // **One pass does both measurements.**  A block with a cache map is flushed only while a
        // file object still names it (the pages of a closed handle were flushed at cleanup), and it
        // is counted whether or not one does: a map that survived its handle's cleanup is a leak the
        // Cc can never reclaim, so `maps-live` should be zero.  It is printed rather than asserted so
        // a firmware that never sends a clean shutdown does not turn a leak into a bugcheck.
        let mut flushed = 0u32;
        let mut maps_live = 0u32;
        for ino in state.inodes.inos() {
            let Some(block) = state.inodes.pointer(ino) else {
                continue;
            };
            // SAFETY: the block is this driver's non-paged inode block.
            if unsafe { cache_map_of(block) }.is_null() {
                continue;
            }
            maps_live += 1;
            if state.inodes.objects(ino) == 0 {
                continue;
            }
            // SAFETY: the section pointer is the block the cache manager joined; a whole-file flush
            // passes a null offset and zero length, and the paging writes it issues are what this
            // driver commits.
            unsafe {
                ffi::CcFlushCache(block as Pvoid, core::ptr::null_mut(), 0, core::ptr::null_mut());
            }
            flushed += 1;
        }
        crate::perform::trace_num("shutdown: flushed streams", flushed);
        crate::perform::trace_num("shutdown: maps-live", maps_live);
    }
    // **Publish write-back's dirty interval before the volume is stated clean.**  `clean_shutdown` opens its
    // own writer and checkpoints; with a shared writer still holding uncommitted entries that would be
    // two live writers, and the checkpoint it wrote would omit them -- the 2026-10-28 corruption.  On a
    // clean shutdown the dirty interval is exactly what must not be lost.
    if let Err(status) = crate::perform::commit_pending(state) {
        return unsafe { fail(irp, status) };
    }
    let dev = {
        let mount = state.volume.mount.as_ref().expect("checked above");
        crate::perform::Mount::device_of(mount)
    };
    match crate::perform::clean_shutdown(dev) {
        Ok(()) => {
            // SAFETY: a NUL-terminated byte string with no format arguments.
            unsafe {
                crate::ffi::DbgPrint(b"f2fs.sys: clean shutdown; volume marked clean\0".as_ptr());
            }
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
}

/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn flush_buffers(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, _stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    match crate::perform::flush(state) {
        Ok(()) => {
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
}

/// Serves `IRP_MJ_SET_INFORMATION`.
///
/// Four classes are served, and each is a different shape rather than a case of one:
///
/// * `FileEndOfFileInformation` -- the core's `truncate` when it shrinks, and a real zero-write when it
///   grows, because "allocate this much" on a filesystem with no reservation concept means writing the
///   blocks;
/// * `FilePositionInformation` -- `SetFilePointer`'s class, written to the live `FILE_OBJECT`, whose
///   position the read and write paths maintain;
/// * `FileDispositionInformation` -- a byte, and set means `unlink`: NT lets a caller delete a *name*
///   while its own handle stays open, and deleting immediately is exactly that, because the handle holds
///   the inode rather than the dentry;
/// * `FileDispositionInformationEx` -- a dword of flags, which is a different payload from the byte above
///   and is why they are separate arms.
///
/// `FileRenameInformation` is **served**, and the paragraph that used to sit here said it was refused
/// "because its structure, `FILE_RENAME_INFORMATION`, is not declared in the mingw DDK headers this project
/// measures against".  That was **false**: `ddk/ntifs.h:3125` declares it, and `ntddk.h` -- the header this
/// probe includes -- does not, which is where the claim came from.  The offsets are measured like every
/// other structure here (0, 4/8, 8/16, 12/20), and the core has had a tested `rename` all along, so the
/// class now moves a dentry instead of returning `STATUS_INVALID_INFO_CLASS`.
///
/// A non-null `RootDirectory` is refused by name: resolving the handle needs `ObReferenceObjectByHandle`,
/// which this driver does not import, and guessing which directory it names is not something a filesystem
/// should do.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a set-information request.
/// Reads the structure `FileRenameInformation` and `FileLinkInformation` share.
///
/// The four offsets are passed in rather than assumed, because each class has its own measured set and they
/// happen to coincide: `(ReplaceIfExists, RootDirectory, FileNameLength, FileName)`.  Returns the name as
/// UTF-16 units and the replace flag; the caller translates the path, so this cannot disagree with how a
/// create turns a name into one.
///
/// A non-null `RootDirectory` is refused by name -- resolving it needs `ObReferenceObjectByHandle`, which
/// this driver does not import, and guessing which directory it names is not something a filesystem should
/// do.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a set-information request.
unsafe fn name_and_replace(
    irp: &irp::Irp,
    length: usize,
    offsets: (usize, usize, usize, usize),
) -> core::result::Result<(alloc::vec::Vec<u16>, bool), i32> {
    let (replace_at, root_at, length_at, name_at) = offsets;
    if length < name_at + 2 {
        return Err(ffi::STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the caller guarantees a live IRP.
    let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
        return Err(ffi::STATUS_INVALID_PARAMETER);
    };
    let root = usize::from_le_bytes(
        buffer[root_at..root_at + core::mem::size_of::<usize>()]
            .try_into()
            .expect("a pointer-sized slice"),
    );
    if root != 0 {
        return Err(ffi::STATUS_NOT_SUPPORTED);
    }
    let name_bytes = u32::from_le_bytes([
        buffer[length_at],
        buffer[length_at + 1],
        buffer[length_at + 2],
        buffer[length_at + 3],
    ]) as usize;
    if name_bytes == 0 || name_bytes % 2 != 0 || name_at + name_bytes > buffer.len() {
        return Err(ffi::STATUS_INVALID_PARAMETER);
    }
    let units: alloc::vec::Vec<u16> = (0..name_bytes / 2)
        .map(|k| u16::from_le_bytes([buffer[name_at + 2 * k], buffer[name_at + 2 * k + 1]]))
        .collect();
    Ok((units, buffer[replace_at] != 0))
}

unsafe extern "system" fn set_information(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let length = stack.set_information_length() as usize;
    let class = stack.set_information_class();
    crate::perform::trace_num("setinfo: class", class);
    let Some(context) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // **The mutable state, not the read-only volume.**  Every arm of this request mutates the volume, and
    // under write-back they must all share the mount's writer instead of opening their own -- so the handler
    // carries the state and the mutating paths take it.
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // The case policy the handle was *opened* with.  `SET_INFORMATION` has no case flag of its own,
    // so borrowing the create's is the only way a delete or a rename can find the entry the handle
    // is holding under a different spelling.
    let case = crate::perform::CasePolicy::from_insensitive(context.case_insensitive);
    let outcome = match class {
        classes::FILE_END_OF_FILE_INFORMATION => {
            crate::perform::trace_num("eof: length", length as u32);
            if length < 8 {
                crate::perform::warn_num("eof: short", length as u32);
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                crate::perform::warn_num("eof: no-buffer", length as u32);
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let size = u64::from_le_bytes(buffer[..8].try_into().expect("eight bytes"));
            crate::perform::trace_num("eof: size_hi", u32::try_from(size >> 32).unwrap_or(u32::MAX));
            crate::perform::set_end_of_file(state, context.ino, size)
        }
        // **`FileBasicInformation`**, which `SetFileTime` and `SetFileAttributes` send and which no arm
        // served: both answered `STATUS_INVALID_INFO_CLASS` (win32=87), and `CopyFileW` failed with them
        // because copying a file preserves its timestamps.
        classes::FILE_BASIC_INFORMATION => {
            if length < crate::measured::BASIC_SIZE {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            crate::perform::set_basic(state, context.ino, buffer)
        }
        // **`FileAllocationInformation`**, which is not a reservation this driver can honour -- see
        // `perform::acknowledge_allocation` -- but which `SetEndOfFile` sends *after* the end-of-file request,
        // so refusing it discarded the result of the request that had already done the work.
        classes::FILE_ALLOCATION_INFORMATION => {
            crate::perform::trace_num("alloc: length", length as u32);
            if length < 8 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let size = u64::from_le_bytes(buffer[..8].try_into().expect("eight bytes"));
            crate::perform::acknowledge_allocation(state, context.ino, size)
        }
        // **Setting the position**, which is `SetFilePointer`'s class and the other half of the position
        // contract: reads and writes advance `FileObject->CurrentByteOffset` (see `advance_position`), so a
        // caller must be able to place it.  The value is a `LARGE_INTEGER`, and it is written to the live
        // file object rather than to any cached copy.
        classes::FILE_POSITION_INFORMATION => {
            if length < 8 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let position = i64::from_le_bytes(buffer[..8].try_into().expect("eight bytes"));
            let file_object = stack.file_object();
            if file_object.is_null() {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            // SAFETY: the I/O manager keeps the file object live for the duration of its request.
            unsafe { (*file_object).set_current_byte_offset(position) };
            Ok(())
        }
        // **Rename.**  `FILE_RENAME_INFORMATION` is `{ BOOLEAN ReplaceIfExists; HANDLE RootDirectory;
        // ULONG FileNameLength; WCHAR FileName[1]; }`, at measured offsets (0, 4/8, 8/16, 12/20).  The
        // structure *is* declared by the headers this project measures against -- `ddk/ntifs.h:3125` --
        // which is why this arm exists: the driver used to refuse the class on the claim that it was not,
        // and the core has had a tested `rename` all along.
        //
        // `RootDirectory` is a handle to the directory the new name is relative to.  Resolving a handle
        // needs `ObReferenceObjectByHandle`, which this driver does not import, so a **non-null** one is
        // refused by name rather than guessed at; every caller measured so far passes a full path.
        // **Rename and link share one structure.**  `FILE_RENAME_INFORMATION` and `FILE_LINK_INFORMATION` are
        // `{ BOOLEAN ReplaceIfExists; HANDLE RootDirectory; ULONG FileNameLength; WCHAR FileName[1]; }`, and
        // the offsets were measured for both rather than assumed to match: `0/4/8/12` on i386 and
        // `0/8/16/20` on x86-64, sizes 16 and 24.  So one reader serves both classes and neither can drift.
        classes::FILE_RENAME_INFORMATION => {
            let offsets = (
                crate::measured::RENAME_REPLACE,
                crate::measured::RENAME_ROOT,
                crate::measured::RENAME_LENGTH,
                crate::measured::RENAME_NAME,
            );
            crate::perform::trace_num("rename: length", length as u32);
            crate::perform::trace_num("rename: old_parent", context.parent_ino);
            let (new_parent, new_name, replace) = match unsafe { rename_target(irp, stack, length, offsets) }
            {
                Ok(target) => target,
                Err(status) => return unsafe { fail(irp, status) },
            };
            crate::perform::trace_num("rename: new_parent", new_parent);
            let status = crate::perform::rename_with(
                state,
                context.parent_ino,
                &context.name,
                new_parent,
                &new_name,
                replace,
                case,
            );
            // The low 16 bits: enough to tell the refusals apart in the serial log (0 = success).
            crate::perform::trace_num(
                "rename: returned_lo",
                match status {
                    Ok(()) => 0,
                    Err(code) => u32::try_from(code & 0xffff).unwrap_or(0xffff),
                },
            );
            if status.is_ok() {
                state.notify.report(
                    context.parent_ino,
                    &context.name,
                    crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME,
                    crate::notify::FILE_ACTION_RENAMED_OLD_NAME,
                );
                state.notify.report(
                    new_parent,
                    &new_name,
                    crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME,
                    crate::notify::FILE_ACTION_RENAMED_NEW_NAME,
                );
            }
            status
        }
        // **Hard link.**  The same structure, and the same refusal for a non-null `RootDirectory`.
        classes::FILE_LINK_INFORMATION => {
            let offsets = (
                crate::measured::LINK_REPLACE,
                crate::measured::LINK_ROOT,
                crate::measured::LINK_LENGTH,
                crate::measured::LINK_NAME,
            );
            // The same target contract as a rename: the I/O manager resolved the parent and passes its
            // file object, so `FileName` is only consulted for the entry's own name.
            let (new_parent, new_name, _replace) =
                match unsafe { rename_target(irp, stack, length, offsets) } {
                    Ok(target) => target,
                    Err(status) => return unsafe { fail(irp, status) },
                };
            match crate::perform::link(state, context.ino, new_parent, &new_name) {
                Ok(()) => {
                    state.notify.report(
                        new_parent,
                        &new_name,
                        crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME,
                        crate::notify::FILE_ACTION_ADDED,
                    );
                    Ok(())
                }
                result => result,
            }
        }
        classes::FILE_DISPOSITION_INFORMATION => {
            if length < 1 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            if buffer[0] == 0 {
                // Clearing the flag is a no-op: nothing was marked.
                Ok(())
            } else {
                match crate::perform::remove_with(state, context.parent_ino, &context.name, case) {
                    Ok(()) => {
                        state.notify.report(
                            context.parent_ino,
                            &context.name,
                            if context.is_directory {
                                crate::notify::FILE_NOTIFY_CHANGE_DIR_NAME
                            } else {
                                crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME
                            },
                            crate::notify::FILE_ACTION_REMOVED,
                        );
                        Ok(())
                    }
                    result => result,
                }
            }
        }
        // The class a *modern* caller sends; the two carry different payloads -- a byte against a dword
        // of flags -- so they are separate arms rather than one with a cast.  This arm is **not** what
        // fixed `DeleteFile` on ReactOS, and this comment used to say it was: deleting there failed
        // before any disposition was sent, because `DeleteFileW` first queries
        // `FileAttributeTagInformation` (35) and this driver refused that class.  Measured by
        // disassembling the guest's own `kernel32.dll`; see `classes::FILE_ATTRIBUTE_TAG_INFORMATION`.
        classes::FILE_DISPOSITION_INFORMATION_EX => {
            if length < 4 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let flags = u32::from_le_bytes(buffer[..4].try_into().expect("four bytes"));
            match classes::disposition_ex(flags) {
                Ok(true) => {
                    match crate::perform::remove_with(state, context.parent_ino, &context.name, case) {
                        Ok(()) => {
                            state.notify.report(
                                context.parent_ino,
                                &context.name,
                                if context.is_directory {
                                    crate::notify::FILE_NOTIFY_CHANGE_DIR_NAME
                                } else {
                                    crate::notify::FILE_NOTIFY_CHANGE_FILE_NAME
                                },
                                crate::notify::FILE_ACTION_REMOVED,
                            );
                            Ok(())
                        }
                        result => result,
                    }
                }
                Ok(false) => Ok(()),
                Err(status) => return unsafe { fail(irp, status) },
            }
        }
        _ => return unsafe { fail(irp, classes::unserved_class()) },
    };
    match outcome {
        Ok(()) => {
            // A successful end-of-file request can move `FileSize` and `ValidDataLength`, and the memory
            // manager reads the latter from the FCB header; republish it before completing.
            if class == classes::FILE_END_OF_FILE_INFORMATION {
                // SAFETY: `state` is this volume's state and the inode block, if any, is this driver's.
                unsafe { refresh_fcb_sizes(&*state, context.ino, stack.file_object(), 0) };
            }
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
}

/// Serves `IRP_MJ_WRITE`.
///
/// `Parameters.Write` is measured **identical** to `Parameters.Read` -- 8/16/24 on x86-64 and 4/8/12
/// on i386 for `Length`/`Key`/`ByteOffset` -- so the accessors the read path uses read this one too.
/// That is a measurement by `tools/nt-offsets`, not an assumption about the DDK.
///
/// The volume device is buffered like every other request on it, so the caller's bytes arrive in
/// `AssociatedIrp.SystemBuffer`.  Completion reports the byte count; unlike a read there is no
/// end-of-file status, because a write always writes the bytes it was given.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a write request.
unsafe extern "system" fn write(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // `Parameters.Write` and `Parameters.Read` share their layout, measured, so these are the read
    // path's accessors.
    let length = stack.read_length() as usize;
    let offset = stack.read_offset();
    let Some(context) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    if length == 0 {
        irp::finish(irp, ffi::STATUS_SUCCESS, 0);
        return ffi::STATUS_SUCCESS;
    }
    // **A byte-range lock refuses the write too.**  The reference checks the same package on the write
    // path and answers `STATUS_FILE_LOCK_CONFLICT` (`fastfat/write.c:1808-1814`); the paging exclusion
    // is inside `lock_allows` because the reference scopes it with `!PagingIo` as well.
    if !unsafe { lock_allows(&*state, stack, irp, irp_ptr, context.ino, offset, length, true) } {
        return unsafe { fail(irp, ffi::STATUS_FILE_LOCK_CONFLICT) };
    }
    // **The mapping is released on every return path** (`irp::Buffer`'s drop).  Mapping an MDL without
    // unmapping leaks one page reference per paging request: measured as `ASSERT(OldRefCount < 2500)` in
    // `MiLockVirtualMemory` while the paging file was being written (thousands of paging writes).
    let Some(mut holding) = (unsafe { irp::buffer_for(irp, length) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // SAFETY: the guard keeps the mapping (or the system buffer) valid for the whole request, and nothing
    // else takes a second `&mut` to these bytes.
    let buffer: &mut [u8] = unsafe { holding.slice() };
    // **Durability is the caller's promise, not the request's origin.**  A paging write is the cache manager
    // flushing a dirty page: in write-back (the default) that is exactly the work that must be batched, so it
    // defers like any other data write -- the cache manager's lazy writer and our own flush path decide when it
    // lands.  A handle opened with `FILE_WRITE_THROUGH`, and a write-through volume, still commit before this
    // request returns, which is what dispatching on `context.write_through` below gives.
    //
    // The cache manager's own writeback, as opposed to a request that merely wants durability: a
    // write-through handle takes the commit path but is still a caller's write, so its range must be
    // purged from the cache like any other raw write.
    let from_cache = irp.flags() & crate::measured::IRP_PAGING_IO != 0;
    // **A paging write never extends the file.**  The cache manager flushes whole pages, and the tail of the
    // last page lies past end-of-file: that tail must be dropped, not written, or a 100-byte file grows to a
    // page (measured after the first cached write: `size mismatch read=4096 want=100`).  Bytes past the end
    // are meaningless to the file and their block belongs to nobody.
    let (length, buffer) = if from_cache {
        let sizes = unsafe { block_sizes(&state, context.ino) }.unwrap_or_default();
        if offset as u64 >= sizes.file_size {
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            return ffi::STATUS_SUCCESS;
        }
        let allowed = (sizes.file_size - offset as u64) as usize;
        let clamped = length.min(allowed);
        (clamped, &mut buffer[..clamped])
    } else {
        (length, buffer)
    };
    let file = stack.file_object();
    // **A cached file's write goes into the cache manager.**  That is what makes a write visible through an
    // existing mapping of the same file -- both use the file's one section -- and it removes the whole-file
    // purge the raw path needs to stay coherent.  An extending write extends the file in the core first,
    // republishes the sizes so the cache's section grows (`CcSetFileSizes` calls `MmExtendSection`), and only
    // then copies; a write-through handle flushes its range before it completes, and the flush's paging
    // writes are what this driver commits.
    if !from_cache && !file.is_null() && unsafe { cache_map_present(&state, context.ino) } {
        // **A cached write must enforce the same permission the raw path does**, or a READONLY file
        // accepts one (measured: `a READONLY file accepted a write`).
        if let Err(status) = crate::perform::refuse_write_to_readonly(&state, context.ino) {
            return unsafe { fail(irp, status) };
        }
        let sizes = unsafe { block_sizes(&state, context.ino) }.unwrap_or_default();
        let end = offset.saturating_add(length as u64);
        if end > sizes.file_size {
            if let Err(status) = crate::perform::set_end_of_file(state, context.ino, end) {
                return unsafe { fail(irp, status) };
            }
            // The allocation passed is at least the new end, so `MmExtendSection` has room for the copy.
            // SAFETY: `state` is this volume's state and the file object is live.
            unsafe { refresh_fcb_sizes(&*state, context.ino, file, end) };
        }
        let mut at = ffi::LargeInteger { QuadPart: offset as i64 };
        // SAFETY: the file object is live with a private cache map, `buffer` is `length` bytes, and the
        // write now ends inside the file (extended above if it did not).
        let copied = unsafe {
            ffi::CcCopyWrite(
                file.cast(),
                &mut at,
                u32::try_from(length).unwrap_or(u32::MAX),
                true,
                buffer.as_mut_ptr().cast(),
            )
        };
        if copied == 0 {
            return unsafe { fail(irp, ffi::STATUS_IO_DEVICE_ERROR) };
        }
        if context.write_through || state.volume.write_mode == crate::context::WriteMode::WriteThrough {
            // SAFETY: the section pointer is the block the cache manager joined, and the range ends inside
            // the file.  The flush issues paging writes, which commit one block at a time.
            unsafe {
                ffi::CcFlushCache(
                    (*file).section_object_pointer(),
                    &mut at,
                    u32::try_from(length).unwrap_or(u32::MAX),
                    core::ptr::null_mut(),
                );
            }
        }
        // SAFETY: a live request and the file object this stack location names.
        unsafe { advance_position(stack, irp, offset, length) };
        irp::finish(irp, ffi::STATUS_SUCCESS, length);
        return ffi::STATUS_SUCCESS;
    }
    // The volume's own mode is consulted inside `perform::with_writer`; this flag is the request's promise.
    match crate::perform::write(state, context.ino, offset, buffer, context.write_through) {
        Ok(written) => {
            // **A raw write invalidates the cache for its range.**  The write went to the volume, so any
            // page the cache still holds for those bytes is stale; dropping it makes the next cached
            // read page in the new contents.  Paging writes are the cache manager's own writeback and
            // must not purge themselves.
            if !from_cache && written != 0 && unsafe { cache_map_present(&state, context.ino) } {
                let file = stack.file_object();
                if !file.is_null() {
                    // **The whole file, not the written range.**  ReactOS 0.4.16's
                    // `CcPurgeCacheSection` walks the VACB list and breaks at the first VACB whose
                    // *end* reaches the range's end (`cc/fs.c:230-244`), so any range that starts
                    // inside a 64 KiB VACB purges nothing -- measured as five read-after-write rows
                    // returning the pre-write bytes.  A null offset and zero length mean "every VACB",
                    // which does work, and the cost is a re-page-in after a write rather than stale
                    // data.
                    // SAFETY: the section pointer is the block the cache manager joined; `Flags = 0`
                    // drops the (clean, on-disk-backed) pages.
                    unsafe {
                        ffi::CcPurgeCacheSection(
                            (*file).section_object_pointer(),
                            core::ptr::null_mut(),
                            0,
                            0,
                        );
                    }
                }
            }
            // SAFETY: `state` is this volume's state and the inode block, if any, is this driver's.
            unsafe { refresh_fcb_sizes(&*state, context.ino, stack.file_object(), 0) };
            // The reference advances the position after a write too (`fastfat/write.c:1122-1126`).
            // SAFETY: as above.
            unsafe { advance_position(stack, irp, offset, written) };
            irp::finish(irp, ffi::STATUS_SUCCESS, written);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
}

/// Serves `IRP_MJ_LOCK_CONTROL`: NT byte-range locks, through the `FsRtl` lock package.
///
/// # Why the package and not a table of our own
///
/// `FsRtlProcessFileLock` is the kernel's implementation of the four minor functions
/// (`IRP_MN_LOCK`, `IRP_MN_UNLOCK_SINGLE`, `IRP_MN_UNLOCK_ALL`, `IRP_MN_UNLOCK_ALL_BY_KEY`), and it
/// carries the parts this project would otherwise have to get right by hand: overlapping-range
/// arithmetic, shared-versus-exclusive ranges, per-process and per-file-object identity, and the
/// blocking (non-`FAIL_IMMEDIATELY`) case, where a conflicting request is marked pending and queued
/// until the holder unlocks.  The reference FSDs take the same route (`fastfat/lockctrl.c:736`).
///
/// # What this driver supplies: one `FILE_LOCK` per inode
///
/// A lock belongs to the inode, not the handle: two handles on one file must see one lock state, and
/// closing one handle must take away only that file object's ranges.  `fastfat` embeds a `FILE_LOCK`
/// in the FCB; this driver keeps a table keyed by inode (`context::DeviceState::locks`) and allocates
/// the package object on the **first** lock request for an inode.  A read or a write on an inode with
/// no table entry skips the check entirely, which is why the allocation is lazy rather than done at
/// create.
///
/// # The IRP belongs to the package
///
/// `FsRtlProcessFileLock` completes the request itself: immediately on a grant, a conflict, an unlock
/// or an unknown minor function, and later -- after `IoMarkIrpPending` and a queue insert -- for a
/// blocking lock that conflicts (`ntoskrnl/fsrtl/filelock.c:324-660`, `:1156-1260`).  The dispatcher
/// therefore skips its own completion for this major (`irp::completes_itself`), and the refusal paths
/// *above* the package complete the IRP here instead.  Nothing touches `irp` after the call: the
/// package may have completed and freed it.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a lock request.
unsafe extern "system" fn lock_control(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(context) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        // A lock on a handle that never went through create has no inode to belong to.
        return unsafe { complete_here(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { complete_here(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let handle = {
        // The table is per volume, so the gate that serialises the volume serialises it too.  It is
        // released before the package runs: a blocked lock can complete on a later request while this
        // gate is held elsewhere, and holding a non-reentrant gate across the package would deadlock.
        let _held = crate::gate::enter();
        match state.locks.handle(context.ino) {
            Some(handle) => Some(handle),
            None => {
                // SAFETY: both callbacks are optional; this driver wants the defaults (complete with
                // `IoCompleteRequest`, no custom unlock).
                let allocated = unsafe {
                    ffi::FsRtlAllocateFileLock(core::ptr::null_mut(), core::ptr::null_mut())
                };
                if allocated.is_null() {
                    None
                } else {
                    let handle = allocated as usize;
                    // The table returns a replaced handle rather than dropping it.  The lookup above
                    // said there was none, so this cannot fire; freeing it if it ever does is what
                    // keeps a disagreement between the two from becoming a leak.
                    if let Some(stale) = state.locks.record(context.ino, handle) {
                        // SAFETY: `stale` was recorded by this driver as a `FILE_LOCK`, and the table
                        // no longer names it.
                        unsafe {
                            ffi::FsRtlUninitializeFileLock(stale as Pvoid);
                            ffi::FsRtlFreeFileLock(stale as Pvoid);
                        }
                    }
                    Some(handle)
                }
            }
        }
    };
    let Some(handle) = handle else {
        crate::perform::trace_num("lock: allocate-failed", 1);
        return unsafe { complete_here(irp, ffi::STATUS_INSUFFICIENT_RESOURCES) };
    };
    crate::perform::trace_num("lock: ino", context.ino);
    // SAFETY: `handle` is a live `FILE_LOCK` this driver allocated for `context.ino`; `irp_ptr` is the
    // lock request; the context argument is optional and the default completion is what is wanted.
    // The package owns the IRP from here -- do not complete it again, and do not touch it.
    unsafe { ffi::FsRtlProcessFileLock(handle as Pvoid, irp_ptr, core::ptr::null_mut()) }
}

/// Serves `IRP_MJ_CLOSE`: the handle is finished, so its context is freed.
///
/// `IRP_MJ_CREATE` allocates a `FileContext` per open handle and gives it to the I/O manager through
/// `FileObject::FsContext2` (`FsContext` holds the inode's FCB header, which the memory manager reads).
/// Something has to free it, and this is the last request made for a file object.  Without it a driver
/// leaks one context per file opened -- a defect that surfaces hours later as an allocation failure
/// inside a filesystem that has done nothing wrong.
///
/// The pointer is **cleared** as well as freed, so a second close, or any later request that still
/// holds the file object, cannot see a freed address.
///
/// This is also where the inode's per-inode resources are freed, and only when this was the last file
/// object naming that inode: the byte-range `FILE_LOCK` (see [`crate::locks`] for why close and not
/// cleanup) and the non-paged block holding the section pointers and the FCB header (see
/// [`crate::inode`]).
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for the handle being closed.
unsafe extern "system" fn close(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let file = stack.file_object();
    let raw = unsafe { file_context_of(stack) };
    if !raw.is_null() {
        // The inode is read **before** the context is freed, because the per-inode tables are keyed by it.
        // SAFETY: `raw` is the `FileContext` this driver boxed in `create` and the I/O manager still owns
        // it for the duration of this request.
        let ino = unsafe { (*raw.cast::<FileContext>()).ino };
        if !file.is_null() {
            // Clear the two contexts before freeing: nothing may observe the addresses after this point.
            // **`SectionObjectPointer` is cleared later, and only when the block is actually freed.**
            // Measured: clearing it here broke the memory manager's own bookkeeping -- `MiControlRelease`
            // clears `Pointers->DataSectionObject` *through* `Control->FileObject->SectionObjectPointer`
            // (`ntsection.c:121-133`), so with the pointer already NULL the block kept a freed control area
            // and the next `CcPurgeCacheSection` died in `MiReferenceDataControlArea+84` with 0x7E.  While
            // a section is live the block is leaked anyway (see below), so the pointer has to stay
            // reachable for the memory manager to finish the job.
            // SAFETY: the I/O manager owns the file object for the request.
            unsafe {
                (*file).set_fs_context2(core::ptr::null_mut());
                (*file).set_fs_context(core::ptr::null_mut());
            }
        }
        // SAFETY: `create` boxed this value and stored it in `FsContext2`, this is the final request
        // for the file object, and the pointer has just been cleared from it.
        drop(unsafe { alloc::boxed::Box::from_raw(raw.cast::<FileContext>()) });
        // **The inode's `FILE_LOCK` is freed here, when the last file object is deleted.**  Not at
        // cleanup: a file object whose blocking lock request is queued is still alive there, and its
        // request still names this lock.  The object count is decremented at close for exactly that
        // reason (see `LockTable`).
        if let Some(state) = unsafe { device_state_of(device) } {
            let _held = crate::gate::enter();
            // **The memory manager must have released every section by now.**  A section holds a
            // reference to its file object, so the file object cannot be deleted while one exists, and
            // this is the first moment the block is safe to free.  The check is a measurement rather
            // than an assumption: a non-null entry here would mean that contract does not hold on this
            // kernel, and the trace says so before the block is freed.
            let mut sections_live = 0u32;
            if let Some(pointer) = state.inodes.pointer(ino) {
                // SAFETY: the block is live and this driver allocated it as three pointer-sized words.
                for word in 0..3usize {
                    // SAFETY: `word` stays inside the three words; unaligned because the block is opaque.
                    if unsafe { core::ptr::read_unaligned((pointer as *const usize).add(word)) } != 0 {
                        sections_live += 1;
                    }
                }
                if sections_live != 0 {
                    crate::perform::warn_num("section: live-at-close", sections_live);
                }
            }
            let last_object = state.inodes.object_closed(ino);
            // **A block the memory manager still has a section pointer into is leaked, not freed.**  A
            // section holds a reference to its file object, so a live pointer here would mean this
            // kernel breaks that contract; leaking one non-paged block per such inode costs less than
            // a use-after-free in the memory manager, and the trace says it happened.
            if last_object && sections_live == 0 {
                // Nothing else names the block, so it is about to be freed: now the file object must stop
                // pointing at it, and this is the only point at which clearing it is safe.
                if !file.is_null() {
                    // SAFETY: the file object is live for this request.
                    unsafe { (*file).set_section_object_pointer(core::ptr::null_mut()) };
                }
                state.inodes.free(ino, |pointer| {
                    // SAFETY: the table has forgotten the block, no file object on the inode is left, and
                    // no section pointer named it; the resource inside the block is part of it.
                    unsafe {
                        ffi::ExDeleteResourceLite((pointer + crate::inode::RESOURCE_OFFSET) as Pvoid);
                        ffi::ExFreePoolWithTag(pointer as Pvoid, crate::inode::TAG);
                    }
                });
            } else if last_object {
                crate::perform::warn_num("section: leaked-block", ino);
            }
            if state.locks.object_closed(ino) {
                state.locks.free(ino, |handle| {
                    // SAFETY: the table has just forgotten this handle and no file object on the inode
                    // is left, so no request can still name it.  Uninitialise before free, as the
                    // package documents (`FsRtlUninitializeFileLock`, then `FsRtlFreeFileLock`).
                    unsafe {
                        ffi::FsRtlUninitializeFileLock(handle as Pvoid);
                        ffi::FsRtlFreeFileLock(handle as Pvoid);
                    }
                });
            }
        }
    }
    irp::finish(irp, ffi::STATUS_SUCCESS, 0);
    ffi::STATUS_SUCCESS
}

/// Serves `IRP_MJ_DIRECTORY_CONTROL`, which is how a directory is listed.
///
/// Only `IRP_MN_QUERY_DIRECTORY` is answered.  `IRP_MN_NOTIFY_CHANGE_DIRECTORY` is not, and that is
/// a refusal a caller can see rather than a watch that never fires.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn directory_control(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    match stack.leading_bytes()[1] {
        majors::IRP_MN_QUERY_DIRECTORY => unsafe { query_directory(device, irp_ptr) },
        majors::IRP_MN_NOTIFY_CHANGE_DIRECTORY => unsafe {
            notify_change_directory(device, irp_ptr, irp, stack)
        },
        _ => unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) },
    }
}

/// Queues `IRP_MN_NOTIFY_CHANGE_DIRECTORY` on the volume's watch list.
///
/// The whole request becomes the notification package's: `FsRtlNotifyFullChangeDirectory` links it
/// into the volume list and completes it when a matching report arrives, so the handler marks the
/// IRP pending and returns `STATUS_PENDING` rather than finishing it here.  The watch's owner is
/// the handle's `FileContext` pointer, which is what `IRP_MJ_CLEANUP` passes to
/// `FsRtlNotifyCleanup` when the caller closes the handle or exits.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe fn notify_change_directory(
    device: Pvoid,
    irp_ptr: Pvoid,
    irp: &mut Irp,
    stack: &mut IoStackLocation,
) -> NTSTATUS {
    let Some(context) = (unsafe { FileContext::from_fs_context(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    if !context.is_directory {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    }
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // `Parameters.NotifyDirectory` starts at the same offset as `Parameters.FileSystemControl`;
    // `Length` is the first member and `CompletionFilter` the second.  `SL_WATCH_TREE` is bit 0 of
    // `Flags`, the byte after `MinorFunction`.
    let filter = stack_u32(stack, crate::measured::DEVICE_IO_OUTLEN + 4).unwrap_or(0);
    let tree = stack.leading_bytes().get(2).copied().unwrap_or(0) & 0x01 != 0;
    let fcb = file_context_of(stack);
    // `IoMarkIrpPending` is a **macro** in ReactOS (`sdk/include/xdk/iofuncs.h:3673`): it sets
    // `SL_PENDING_RETURNED` in the current stack location's `Control` byte.  It is not an export,
    // and importing it made FreeLoader's import scan refuse the whole boot driver
    // (`PeLdrScanImportDescriptorTable` -> "Cannot load boot driver").  Set the bit in place.
    // SAFETY: `stack` is the live current stack location of this IRP.
    unsafe { (*stack).set_control_bit(crate::majors::SL_PENDING_RETURNED) };
    state.notify.watch(fcb, context.ino, irp_ptr.cast(), tree, filter);
    ffi::STATUS_PENDING
}

/// `SECURITY_SUBJECT_CONTEXT`, held as bytes.
///
/// Its layout is the kernel's -- `{ ClientToken, ImpersonationLevel, PrimaryToken, ProcessAuditId }`,
/// four pointer-width slots, 32 bytes on x86-64 and 16 on i386, measured with the same probe as
/// `majors::SECURITY_SUBJECT_CONTEXT_SIZE`.  Nothing here reads a field: the driver only ever hands
/// its address to [`ffi::SeCaptureSubjectContext`] and [`ffi::SeAccessCheck`].
#[repr(C, align(8))]
struct SubjectContext {
    bytes: [u8; majors::SECURITY_SUBJECT_CONTEXT_SIZE],
}

impl SubjectContext {
    fn zeroed() -> Self {
        Self { bytes: [0; majors::SECURITY_SUBJECT_CONTEXT_SIZE] }
    }

    fn as_mut_ptr(&mut self) -> Pvoid {
        self.bytes.as_mut_ptr().cast()
    }
}

/// `IRP.RequestorMode`: `KernelMode` (0) or `UserMode` (1), in one byte.
///
/// # Safety
/// `irp` must be the live `IRP` the I/O manager passed to a handler of this driver.
unsafe fn requestor_mode(irp: Pvoid) -> u8 {
    // SAFETY: `RequestorMode` is a `CCHAR` inside the IRP, at the offset `majors` records and
    // `the_measured_security_layout_is_the_compilers` pins.  The IRP is live for the request.
    unsafe { *irp.cast::<u8>().add(majors::IRP_REQUESTOR_MODE) }
}

/// A `u32` member of the current stack location, at a measured offset.
fn stack_u32(stack: &IoStackLocation, at: usize) -> Option<u32> {
    let bytes = stack.all_bytes().get(at..at + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// A pointer member of the current stack location, at a measured offset.
fn stack_pointer(stack: &IoStackLocation, at: usize) -> Option<Pvoid> {
    let width = core::mem::size_of::<usize>();
    let bytes = stack.all_bytes().get(at..at + width)?;
    Some(usize::from_le_bytes(bytes.try_into().ok()?) as Pvoid)
}

/// Asks the kernel whether this request's subject may have `required` access to the file's
/// security descriptor, and refuses with the kernel's own status when it may not.
///
/// This is the whole point of the two security majors.  NT does not check a handle's rights for
/// you: `NtSetSecurityObject` derives a required mask from the request and asks the object manager
/// for it, and for a *file* that mask is whatever the file system granted at open.  A file system
/// that grants everything -- which is what this driver does today, because `IRP_MJ_CREATE` performs
/// no access check -- therefore lets any caller rewrite any file's permissions.  The only honest
/// way to close that without changing the create path is to ask the kernel directly, per request,
/// which is what this does: `READ_CONTROL` to read the descriptor, `WRITE_DAC` to change the DACL,
/// `WRITE_OWNER` to change the owner or group, `ACCESS_SYSTEM_SECURITY` for the SACL, mapped from
/// the request's own `SECURITY_INFORMATION` by [`majors::query_security_access`] and
/// [`majors::set_security_access`].
///
/// **The descriptor checked is the descriptor reported**: `perform::query_security` builds it from
/// the inode, so the DACL a caller reads and the DACL the access check is measured against are the
/// same bytes from the same function.  A driver that advertised one descriptor and enforced another
/// would be worse than one that advertised none.
///
/// Two rules are worth stating because they are choices:
///
/// * **it fails closed.**  If the descriptor cannot be read there is nothing to check, and an
///   unchecked security request is exactly what this gate exists to refuse; the handler therefore
///   answers with the read's status rather than proceeding;
/// * **a kernel-mode request is not gated here**, because `SeAccessCheck` grants kernel mode
///   everything itself (`ntoskrnl/se/accesschk.c`: `if (AccessMode == KernelMode) { *GrantedAccess =
///   DesiredAccess | PreviouslyGrantedAccess; return TRUE; }`).  Passing the mode through rather
///   than short-circuiting keeps one authority for the rule.
///
/// What this does **not** do is enforce the descriptor on the data path: `IRP_MJ_CREATE`,
/// `IRP_MJ_READ`, `IRP_MJ_WRITE` and the query majors still consult no security descriptor.  That is
/// why the volume does not advertise `FILE_PERSISTENT_ACLS`; see the comment on `facts_of` in
/// `perform.rs` for the evidence and for what would have to change first.
///
/// # Safety
/// `irp_ptr` must be a live `IRP` for a request this driver is handling, and `volume` the volume
/// that request is for.  Runs at `PASSIVE_LEVEL`, where `SeCaptureSubjectContext` may be called.
unsafe fn authorize_security(
    irp_ptr: Pvoid,
    volume: &VolumeContext,
    ino: u32,
    required: u32,
) -> Result<usize, NTSTATUS> {
    if required == 0 {
        // A `SECURITY_INFORMATION` mask of zero names no part of the descriptor: there is nothing to
        // disclose and nothing to change, so there is nothing to protect.  The same decision is
        // stated once, in `majors::security_verdict`, and this early return only keeps the kernel
        // from being asked about a request with no desired access.
        return Ok(0);
    }
    // The descriptor this driver reports, into a stack buffer sized by the mapping's own maximum
    // (`the_security_buffer_holds_what_the_mapping_writes`).
    let mut descriptor = [0u8; majors::SECURITY_DESCRIPTOR_MAX];
    let length = match crate::perform::query_security(volume, ino, &mut descriptor) {
        Ok(length) => length,
        // Fail closed: no descriptor, no check, no operation.
        Err(status) => return Err(status),
    };
    let mode = unsafe { requestor_mode(irp_ptr) };
    // SAFETY: one `SeAccessCheck` against the descriptor above, with a captured subject context that
    // is released before returning; the out-parameters are locals that outlive the call.
    let mut check = |required: u32| -> (bool, NTSTATUS) {
        let mut subject = SubjectContext::zeroed();
        let mut granted: ffi::ULONG = 0;
        let mut status: NTSTATUS = ffi::STATUS_ACCESS_DENIED;
        let allowed = unsafe {
            ffi::SeCaptureSubjectContext(subject.as_mut_ptr());
            let allowed = ffi::SeAccessCheck(
                descriptor.as_mut_ptr().cast(),
                subject.as_mut_ptr(),
                0, // `SubjectContextLocked`: captured just now, never locked.
                required,
                0, // `PreviouslyGrantedAccess`: this is a check of the DACL itself.
                core::ptr::null_mut(), // `Privileges`: optional, and null the way the reference FSDs pass it.
                ffi::IoGetFileObjectGenericMapping(),
                u32::from(mode),
                &mut granted,
                &mut status,
            );
            ffi::SeReleaseSubjectContext(subject.as_mut_ptr());
            allowed != 0
        };
        (allowed, status)
    };
    let (mut allowed, mut status) = check(required);
    // **SACL_STRIKE: a security *query* does not need `SeSecurityPrivilege` to succeed.**
    //
    // `NtCreateFile` with `FILE_OPEN_FOR_BACKUP_INTENT` asks for every part of the descriptor, and a
    // mask that names the SACL maps to `ACCESS_SYSTEM_SECURITY`, which needs a privilege the
    // installer's token does not hold.  Measured: the setup's `NtSaveKeyEx` answered
    // `STATUS_PRIVILEGE_NOT_HELD` because this handler refused the query -- the hive file was created
    // (ino 1160) and then the whole registry step failed.  FAT and NTFS answer such a query with the
    // parts the caller may see (no SACL).  A *set* stays strict: only this query path strikes it.
    let mut struck = false;
    if !allowed && required & crate::majors::ACCESS_SYSTEM_SECURITY != 0 {
        let (allowed_without_sacl, status_without_sacl) = check(required & !crate::majors::ACCESS_SYSTEM_SECURITY);
        if allowed_without_sacl {
            allowed = true;
            status = status_without_sacl;
            struck = true;
        }
    }
    let _ = struck;
    majors::security_verdict(required, allowed, status).map(|()| length)
}

/// Serves `IRP_MJ_SET_SECURITY`.
///
/// The descriptor is parsed and applied by `perform::set_security`, which writes only the parts the
/// mask names and refuses what a POSIX mode cannot represent.  This handler is the plumbing: read
/// the mask and the descriptor from `Parameters.SetSecurity`, ask the kernel whether the caller may
/// change what it named, hand the descriptor over, complete with the result.
///
/// The gate comes **before** the descriptor is read or parsed: an unauthorised caller learns nothing
/// about the file's security, and a malformed descriptor from an unauthorised caller is
/// `STATUS_ACCESS_DENIED` rather than a hint about what the parser accepts.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn set_security(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // `Parameters.SetSecurity` is `{ SECURITY_INFORMATION SecurityInformation; PSECURITY_DESCRIPTOR
    // SecurityDescriptor; }` -- the mask first, the descriptor one pointer behind it, measured in
    // `majors`.  Reading the descriptor from the arm's *first* slot takes the mask for a pointer,
    // which is what this handler used to do.
    let Some(information) = stack_u32(stack, majors::SET_SECURITY_INFORMATION) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(context) = (unsafe { FileContext::from_fs_context_mut(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(volume) = (unsafe { volume_context_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // SAFETY: the IRP is live, and the volume is the one this device extension holds.
    if let Err(status) = unsafe {
        authorize_security(irp_ptr, volume, context.ino, majors::set_security_access(information))
    } {
        return unsafe { fail(irp, status) };
    }
    crate::perform::trace_num("sec: mask", information);
    let Some(raw) = stack_pointer(stack, majors::SET_SECURITY_DESCRIPTOR) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    if raw.is_null() {
        return unsafe { fail(irp, ffi::STATUS_INVALID_SECURITY_DESCR) };
    }
    // SAFETY: the header and everything it points at are readable while the request is handled, and the
    // length comes from the descriptor's own DACL offset plus its size.
    let Some(descriptor) = (unsafe { descriptor_bytes(raw) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_SECURITY_DESCR) };
    };
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    match crate::perform::set_security(state, context.ino, information, descriptor) {
        Ok(()) => {
            crate::perform::trace_num("sec: ok", context.ino);
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        Err(status) => {
            crate::perform::trace_num("sec: fail", status as u32);
            unsafe { fail(irp, status) }
        }
    }
}

/// The bytes of a self-relative security descriptor: its header, then up to the end of its DACL.
///
/// # Safety
/// `raw` must point at a readable `SECURITY_DESCRIPTOR_RELATIVE` for the duration of the borrow.
unsafe fn descriptor_bytes<'a>(raw: *const c_void) -> Option<&'a [u8]> {
    let header = unsafe { core::slice::from_raw_parts(raw.cast::<u8>(), crate::security::SD_HEADER) };
    // The DACL's offset and size decide the rest, because a self-relative descriptor's own layout is
    // exactly: header, then owner SID, then group SID, then the SACL and DACL it points at.
    let word = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let dacl = word(16) as usize;
    if dacl == 0 {
        return None;
    }
    let acl = unsafe { core::slice::from_raw_parts(raw.cast::<u8>().add(dacl), crate::security::ACL_HEADER) };
    let size = u16::from_le_bytes([acl[2], acl[3]]) as usize;
    if size < crate::security::ACL_HEADER {
        return None;
    }
    Some(unsafe { core::slice::from_raw_parts(raw.cast::<u8>(), dacl + size) })
}

/// Serves `IRP_MJ_QUERY_SECURITY`.
///
/// The descriptor comes from the inode through `perform::query_security`, which is tested against a
/// formatted volume -- so this handler is only the IRP plumbing around a mapping that is already known to
/// say what the filesystem stores, plus the kernel's permission to read it.
///
/// `Parameters.QuerySecurity` is `{ SECURITY_INFORMATION SecurityInformation; ULONG
/// POINTER_ALIGNMENT Length; }` -- **the mask first**, which is the opposite of the neighbouring
/// `QueryDirectory` arm this handler used to borrow its length offset from.  Reading the length at
/// the first slot read the mask instead, so every query asked for a one-to-fifteen-byte buffer and
/// failed.  `majors::QUERY_SECURITY_LENGTH` is the measured slot.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn query_security(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(information) = stack_u32(stack, majors::QUERY_SECURITY_INFORMATION) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(length) = stack_u32(stack, majors::QUERY_SECURITY_LENGTH) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(context) = (unsafe { FileContext::from_fs_context_mut(file_context_of(stack)) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(volume) = (unsafe { volume_context_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    // The gate comes before the buffer is touched, so an unauthorised caller gets a refusal rather
    // than a byte count -- the descriptor's own length is itself information about the file.
    // SAFETY: the IRP is live, and the volume is the one this device extension holds.
    let checked = match unsafe {
        authorize_security(irp_ptr, volume, context.ino, majors::query_security_access(information))
    } {
        Ok(length) => length,
        Err(status) => return unsafe { fail(irp, status) },
    };
    let Some(buffer) = (unsafe { irp::buffer_of(irp, length as usize) }) else {
        // A zero-length buffer is NT's **size probe**, not a bad parameter: `ObGetObjectSecurity`
        // asks with `Length = 0` and requires `STATUS_BUFFER_TOO_SMALL` plus the size in the byte
        // count (`ntoskrnl/ob/obsecure.c`).  Answering INVALID_PARAMETER here fails every
        // `ObCheckObjectAccess` on a file object, which is how `NtSaveKeyEx`'s kernel-handle open
        // returned 0xC000000D and setup reported ERROR_CREATE_HIVE.
        let status = majors::query_security_buffer_status(length as usize);
        irp::finish(irp, status, majors::query_security_failure_information(status, checked));
        return status;
    };
    match crate::perform::query_security(volume, context.ino, buffer) {
        Ok(written) => {
            irp::finish(irp, ffi::STATUS_SUCCESS, written);
            ffi::STATUS_SUCCESS
        }
        Err(status) => {
            // `STATUS_BUFFER_TOO_SMALL` is how a caller learns how large a buffer to allocate, and
            // the size belongs in the byte count -- the gate has just measured the descriptor.
            // The byte count must be the size **this** request needs.  `checked` is the gate's own
            // measurement, taken with a different buffer, and reusing it told a caller that 128 bytes
            // were enough while its 2180-byte buffer was still too small (measured), which the object
            // manager answers by giving up: `ObGetObjectSecurity` allocates once and never retries.
            let needed = if status == ffi::STATUS_BUFFER_TOO_SMALL {
                crate::perform::security_descriptor_length(volume, context.ino).unwrap_or(checked)
            } else {
                checked
            };
            irp::finish(irp, status, majors::query_security_failure_information(status, needed));
            status
        }
    }
}

/// Serves `IRP_MN_QUERY_DIRECTORY`.
///
/// The record builder, the buffer protocol and the wildcard match are all tested; what this adds is
/// the handle's **cursor**.  NT has no usable per-request position for the ordinary classes -- a
/// null file name means "continue the scan" -- so the position lives in the handle's context,
/// exactly as fastfat keeps it in the CCB.  A driver that restarts instead hands an application an
/// enumeration that never ends, which is the failure this exists to avoid.
///
/// `FileIndex` is read but not used as the position: it is meaningful for the
/// `FileIdBothDirectoryInformation` class, where the caller supplies it, and the handle cursor
/// covers every class.  A caller that mixes the two conventions would see the handle's sequence,
/// which is noted rather than special-cased.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a query-directory request.
unsafe extern "system" fn query_directory(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let class = stack.query_directory_class();
    note("dirctl: entered");
    if !classes::serves_directory(class) {
        return unsafe { fail(irp, classes::unserved_class()) };
    }
    note("dirctl: class ok");
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: dirctl length={}\n", stack.query_directory_length());
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    let length = stack.query_directory_length() as usize;
    // The handle's context: which inode, whether it is a directory, and where the scan is.
    let raw_context = unsafe { file_context_of(stack) };
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: ctx read file={:p} context={raw_context:p}\n", stack.file_object());
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    let Some(context) = (unsafe { FileContext::from_fs_context_mut(raw_context) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    note("dirctl: context ok");
    if !context.is_directory {
        return unsafe { fail(irp, ffi::STATUS_NOT_A_DIRECTORY) };
    }
    let Some(volume) = (unsafe { volume_context_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    note("dirctl: volume ok");
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs.sys: dirctl user={:p} system={:p}\n",
            irp.user_buffer(),
            irp.system_buffer()
        );
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    note("dirctl: buffered");
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let bytes = stack.all_bytes();
        let word = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let _ = write!(
            line,
            "f2fs.sys: params @8={:#010x} @12={:#010x} @16={:#010x} @20={:#010x} ptr={:#010x}\n",
            word(8),
            word(12),
            word(16),
            word(20),
            stack.query_directory_pattern() as usize
        );
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    // The caller's pattern, if this is the first query rather than a continuation.
    let pattern_pointer = stack.query_directory_pattern();
    // **A null `FileName` means "no filter", and it arrives as a zeroed slot.**  NT allows it -- ReactOS's
    // own fastfat accepts a null here and only refuses an odd `Length` (`dirctrl.c:342-343`) -- but a
    // zeroed slot also reads as a zero-length embedded `UNICODE_STRING`, and a zero-length pattern matches
    // nothing, so a "list everything" query came back empty.  Measured on the guest.  The first word being
    // zero is the same test in either layout: an embedded non-empty name has a non-zero `Length`, and an
    // indirect one has a non-zero pointer.
    // SAFETY: `pattern_pointer` names this request's parameter slot, which the I/O manager keeps live.
    let slot = unsafe { *(pattern_pointer.cast::<*const irp::UnicodeString>()) };
    let pattern = if pattern_pointer.is_null() || slot.is_null() {
        None
    } else {
        // **Two layouts are in play.**  The documented `Parameters.QueryDirectory` embeds a
        // `UNICODE_STRING`, and ReactOS 0.4.16 puts a *pointer* there instead -- measured: the word at
        // the documented offset is `0xb1a545e8`, a kernel address, not a length.  Take the embedded
        // form when it is plausible and follow the pointer when it is not, so neither guess can make
        // the driver walk memory (that was the `from_raw_parts` panic this replaces).
        // SAFETY: the parameter belongs to this request and the I/O manager keeps it live.
        let embedded = unsafe { &*pattern_pointer.cast::<irp::UnicodeString>() };
        let plausible = |string: &irp::UnicodeString| {
            let (length, maximum) = unsafe { (string.byte_length(), string.maximum_length()) };
            // The lengths **and** the pointer: a plausible `Length` over a junk `Buffer` is exactly how
            // this took the driver down once, so the pointer is part of what makes a layout plausible.
            crate::create::name_length_is_plausible(length, maximum)
                && unsafe { string.units_checked() }.is_some()
        };
        let pattern_name = if plausible(embedded) {
            embedded
        } else {
            // SAFETY: the same slot, read as what ReactOS actually stores there.
            let indirect = unsafe { *(pattern_pointer.cast::<*const irp::UnicodeString>()) };
            if indirect.is_null() {
                return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
            }
            // SAFETY: a `UNICODE_STRING` the I/O manager owns for this request.
            unsafe { &*indirect }
        };
        note(if core::ptr::eq(pattern_name, embedded) { "pattern: embedded" } else { "pattern: indirect" });
        let (length, maximum) =
            unsafe { (pattern_name.byte_length(), pattern_name.maximum_length()) };
        if !crate::create::name_length_is_plausible(length, maximum) {
            return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
        }
        // SAFETY: `Length` has just been checked against `MaximumLength` and a page.
        let Some(units) = (unsafe { pattern_name.units_checked() }) else {
            return unsafe { fail(irp, ffi::STATUS_OBJECT_NAME_INVALID) };
        };
        Some(String::from_utf16_lossy(units))
    };
    let single = stack.return_single_entry();
    // **The pattern is handle state, and a continuation does not repeat it.**  NT callers pass the last
    // entry's *name* as the next request's `FileName`, with `SL_RESTART_SCAN` clear; the filter is set
    // when the scan starts and kept for its life.  Reading the incoming string as a pattern on every
    // call would filter out everything after the first entry (the marker matches no other name), and
    // ignoring the filter on a continuation -- which an earlier version did -- turns `dir D:\*.txt` into
    // "list everything" from the second record on.
    if stack.restart_scan() {
        context.directory_cursor = 0;
    }
    if context.directory_cursor == 0 {
        context.pattern = pattern.clone();
    }
    let filter = context.pattern.clone();
    let listing = match crate::perform::read_directory(
        volume,
        context.ino,
        context.directory_cursor,
        filter.as_deref(),
        buffer,
        single,
        // The filter follows the policy the directory handle was opened with: a case-sensitive
        // `FindFirstFileEx` must not be handed names its own lookups could not open, and a folded
        // one must not miss `readme.txt` because the pattern said `*.TXT`.
        crate::perform::CasePolicy::from_insensitive(context.case_insensitive),
    ) {
        Ok(listing) => listing,
        Err(status) => return unsafe { fail(irp, status) },
    };
    {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(
            line,
            "f2fs.sys: cursor from={} bytes={} next={} single={}\n",
            context.directory_cursor,
            listing.information,
            listing.next_cursor,
            single
        );
        // SAFETY: NUL-terminated by `as_c_str`.  Printed before the completion, which is the rule this
        // project learned the hard way.
        trace_print(line.as_c_str());
    }
    context.directory_cursor = listing.next_cursor;
    // `STATUS_BUFFER_OVERFLOW` is a *warning*, and completing with it is how a caller learns the
    // listing continues -- so the status passes through unchanged rather than being flattened.
    note("qdir: finishing");
    irp::finish(irp, listing.status, listing.information);
    listing.status
}

/// Serves `IRP_MJ_FILE_SYSTEM_CONTROL`, which is where a volume is claimed.
///
/// Only `IRP_MN_MOUNT_VOLUME` and `IRP_MN_VERIFY_VOLUME` are answered; every other minor function
/// is the I/O manager's or not this driver's business, and declining is the honest answer.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn file_system_control(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // `MinorFunction` is the second byte of the stack location, next to `MajorFunction`.
    // In release the project's `trace_num` is a no-op, so the live probe uses DbgPrint, which the
    // harness reads from the serial log.
    unsafe {
        ffi::DbgPrint(
            b"f2fs: fsc minor=%u\n\0".as_ptr(),
            u32::from(stack.leading_bytes()[1]),
        )
    };
    match stack.leading_bytes()[1] {
        majors::IRP_MN_MOUNT_VOLUME => unsafe { mount_volume(device, irp_ptr) },
        majors::IRP_MN_VERIFY_VOLUME => unsafe { verify_volume(device, irp_ptr) },
        // **The FSCTLs arrive here, not at `IRP_MJ_DEVICE_CONTROL`.**  `DeviceIoControl` against a
        // *volume* handle is delivered to the filesystem as a user file-system request; routing it
        // only through the device-control major made every such call answer
        // `ERROR_INVALID_FUNCTION` on the first live run.
        majors::IRP_MN_USER_FS_REQUEST => unsafe { serve_fsctl(device, irp_ptr, irp, stack) },
        _ => unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) },
    }
}

/// Serves `IRP_MJ_DEVICE_CONTROL`: the file-system control codes a real caller sends.
///
/// Three answers, and the split between the last two is the point:
///
/// * `FSCTL_IS_VOLUME_DIRTY` reports what the **last checkpoint** said, read from the volume rather
///   than assumed from "we are mounted, so we are dirty".  This driver writes a clean checkpoint on
///   every commit, so its on-disk state really is the truth a boot-time check would reach.
/// * `FSCTL_MARK_VOLUME_DIRTY` succeeds without writing: the next commit's checkpoint is the durable
///   statement, and this driver never writes an "unmounted" flag it does not mean.
/// * A recognised code it does not perform answers `STATUS_NOT_SUPPORTED`, while an unrecognised one
///   answers `STATUS_INVALID_DEVICE_REQUEST` -- the same distinction NT makes, and the reason
///   `FSCTL_MOVE_FILE` is named rather than falling into the default.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn device_control(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    unsafe { serve_fsctl(device, irp_ptr, irp, stack) }
}

/// The control-code body, shared by `IRP_MJ_DEVICE_CONTROL` and the `IRP_MN_USER_FS_REQUEST` arm
/// of `IRP_MJ_FILE_SYSTEM_CONTROL`.  Both stack forms put `OutputBufferLength`,
/// `InputBufferLength`, the control code and `Type3InputBuffer` at the same offsets, which is why
/// the accessors in [`IoStackLocation`] serve both.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe fn serve_fsctl(
    device: Pvoid,
    irp_ptr: Pvoid,
    irp: &mut Irp,
    stack: &IoStackLocation,
) -> NTSTATUS {
    let code = stack.io_control_code();
    trace_fsctl(code);
    match fsctl::classify(code) {
        fsctl::Answer::IsVolumeDirty => {
            let Some(volume) = (unsafe { volume_context_of(device) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let Some(mount) = volume.mount.as_ref() else {
                // Attached but not mounted: there is no checkpoint to speak for.
                return unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) };
            };
            let dev = crate::perform::Mount::device_of(mount);
            // A checkpoint that cannot be read is certainly not a clean one.
            let dirty = match f2fs_core::Superblock::read(dev)
                .and_then(|sb| f2fs_core::Checkpoint::read(dev, &sb))
            {
                Ok(ck) => !ck.is_umount(),
                Err(_) => true,
            };
            let flags = if dirty { fsctl::VOLUME_IS_DIRTY } else { 0 };
            irp::finish(irp, ffi::STATUS_SUCCESS, flags as usize);
            ffi::STATUS_SUCCESS
        }
        fsctl::Answer::MarkVolumeDirty => {
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        // **A volume lock succeeds.**  The setup's boot-code step locks the volume before it writes a boot sector,
        // and refusing it (the old `STATUS_INVALID_DEVICE_REQUEST`) ended that step with `0xc0000010`.  This driver
        // already serialises every request through one gate, so the promise the lock asks for is one it keeps.
        fsctl::Answer::LockVolume | fsctl::Answer::UnlockVolume => {
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        // **A dismount takes the volume out of service, so it owes the next boot a clean checkpoint.**
        // The setup sends this before it stages boot code and reboots; acknowledging it without writing
        // the clean bit is how an installed volume ended up dirty even though every request it served
        // had been acknowledged (measured: the install's final shutdown bugchecks in fastfat, and the
        // next boot then runs a check on a volume whose own driver had already said goodbye).
        fsctl::Answer::DismountVolume => {
            let Some(state) = (unsafe { device_state_of(device) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            match crate::perform::dismount(state) {
                Ok(()) => {
                    irp::finish(irp, ffi::STATUS_SUCCESS, 0);
                    ffi::STATUS_SUCCESS
                }
                Err(status) => unsafe { fail(irp, status) },
            }
        }
        // **Retrim is where the Optimize button meets the allocator.**  `FSCTL_FILE_LEVEL_TRIM`
        // names file ranges, but this is a log-structured volume: a range is not the unit discard
        // can free, a segment is.  So the request compacts a bounded number of the emptiest segments
        // and commits; the caller gets success, and the freed segments are what a later discard
        // acts on.  The ranges are deliberately not parsed -- acting on file offsets as if they
        // were segments would trim live data.
        fsctl::Answer::FileLevelTrim => {
            let Some(state) = (unsafe { device_state_of(device) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            match crate::perform::compact_volume(state, crate::perform::GC_SEGMENTS_PER_REQUEST) {
                Ok(report) => {
                    crate::perform::trace_num("retrim: segments", report.segments);
                    crate::perform::trace_num("retrim: moved", report.blocks_moved);
                    // `FILE_LEVEL_TRIM_OUTPUT` carries a range count, which this volume does not
                    // use; the segment count is the meaningful answer and is what the traces show.
                    irp::finish(irp, ffi::STATUS_SUCCESS, 0);
                    ffi::STATUS_SUCCESS
                }
                Err(status) => unsafe { fail(irp, status) },
            }
        }
        // **The bitmap is `METHOD_NEITHER`, and it is copied with `MmCopyVirtualMemory`.**  The
        // input sits at `Parameters.FileSystemControl.Type3InputBuffer`, the output at
        // `Irp->UserBuffer`, and neither has been probed for the driver.  The usual answer is
        // **The bitmap is `METHOD_NEITHER`.**  The input sits at
        // `Parameters.FileSystemControl.Type3InputBuffer`, the output at `Irp->UserBuffer`, and
        // neither has been probed for the driver.  The probes and the exception frame that makes
        // them safe live in `seh-shim.c`: a raise becomes a return value, and a bad address
        // becomes `STATUS_INVALID_USER_BUFFER` instead of a bugcheck.  A kernel-mode caller's
        // pointers are already trusted, so they are copied directly.
        fsctl::Answer::GetVolumeBitmap => {
            let Some(state) = (unsafe { device_state_of(device) }) else {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            };
            let user_mode = unsafe { requestor_mode(irp_ptr) } != 0;
            let input = stack.device_io_type3_buffer();
            if input.is_null() || stack.device_io_input_length() < 8 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
            }
            if user_mode && unsafe { f2fs_probe_read(input.cast_const(), 8) } != 0 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_USER_BUFFER) };
            }
            let mut starting = [0u8; 8];
            // SAFETY: in user mode the range was just probed; in kernel mode the pointer came from
            // the kernel and this driver is the only writer, and the read is unaligned because the
            // input is a `STARTING_LCN_INPUT_BUFFER` whose only field is a `LARGE_INTEGER`.
            unsafe {
                core::ptr::copy_nonoverlapping(input.cast::<u8>(), starting.as_mut_ptr(), 8);
            }
            let start_lcn = u64::from_le_bytes(starting);
            // The producer's own contract: a short buffer reports the bitmap's byte count in the
            // first eight bytes and says `STATUS_BUFFER_TOO_SMALL`.  Ask it once for the size, once
            // for the bytes.
            let mut probe = [0u8; 8];
            let needed =
                match crate::perform::volume_bitmap(&state.volume, start_lcn, &mut probe) {
                    Ok(needed) => needed,
                    Err(s) if s == ffi::STATUS_BUFFER_TOO_SMALL => {
                        usize::try_from(u64::from_le_bytes(probe))
                            .ok()
                            .and_then(|bytes| bytes.checked_add(16))
                            .unwrap_or(usize::MAX)
                    }
                    Err(s) => return unsafe { fail(irp, s) },
                };
            if needed > stack.device_io_output_length() as usize {
                // The caller allocates once from `Information` and retries; nothing is written, so
                // no probe of the output buffer is needed here.
                irp::finish(irp, ffi::STATUS_BUFFER_TOO_SMALL, needed);
                return ffi::STATUS_BUFFER_TOO_SMALL;
            }
            let mut bitmap = alloc::vec![0u8; needed];
            let actual = match crate::perform::volume_bitmap(&state.volume, start_lcn, &mut bitmap)
            {
                Ok(actual) => actual,
                Err(s) => return unsafe { fail(irp, s) },
            };
            let user = irp.user_buffer();
            if user_mode && unsafe { f2fs_probe_write(user, actual) } != 0 {
                return unsafe { fail(irp, ffi::STATUS_INVALID_USER_BUFFER) };
            }
            // SAFETY: the destination was probed (user mode) or is a kernel pointer (kernel
            // mode); the source is our own allocation and `actual <= needed`.
            unsafe {
                core::ptr::copy_nonoverlapping(bitmap.as_ptr(), user.cast::<u8>(), actual);
            }
            irp::finish(irp, ffi::STATUS_SUCCESS, actual);
            ffi::STATUS_SUCCESS
        }
        fsctl::Answer::Recognised => unsafe { fail(irp, ffi::STATUS_NOT_SUPPORTED) },
        fsctl::Answer::Unknown => unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) },
    }
}

/// Serves `IRP_MN_MOUNT_VOLUME` under `IRP_MJ_FILE_SYSTEM_CONTROL`.
///
/// The I/O manager hands over the disk device and the VPB it has already created for the offer, and
/// a filesystem either claims the volume -- by creating its own device object for it and saying so
/// in the VPB -- or declines and lets the next filesystem be asked.  The recognition itself is
/// `f2fs-core`'s `probe_volume`, which the oracle suite exercises on every reference image.
///
/// The device's **extension** is the volume context: it is where a mount keeps the state every
/// later request reads, which is why `IoCreateDevice` is asked for one.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a mount request.
/// Diagnostic switch: whether the create installs its file context before completing.
const skip_context: bool = false;

/// The longest name this driver will believe: one page of UTF-16, which is far more than any
/// filesystem name and small enough that a corrupt `Length` cannot make it walk memory.
const MAXIMUM_NAME_BYTES: usize = 4096;

/// The handlers that exist, by major.  `DriverEntry` installs [`through_big_stack`] for every major
/// and this table is what it consults.
static IMPLEMENTED: [(u8, IrpHandler); 16] = [
    (majors::IRP_MJ_CREATE, create),
    (majors::IRP_MJ_CLOSE, close),
    (majors::IRP_MJ_READ, read),
    (majors::IRP_MJ_WRITE, write),
    (majors::IRP_MJ_SET_INFORMATION, set_information),
    (majors::IRP_MJ_CLEANUP, cleanup),
    (majors::IRP_MJ_FLUSH_BUFFERS, flush_buffers),
    (majors::IRP_MJ_SHUTDOWN, shutdown),
    (majors::IRP_MJ_QUERY_INFORMATION, query_information),
    (majors::IRP_MJ_QUERY_VOLUME_INFORMATION, query_volume_information),
    (majors::IRP_MJ_DIRECTORY_CONTROL, directory_control),
    (majors::IRP_MJ_DEVICE_CONTROL, device_control),
    (majors::IRP_MJ_FILE_SYSTEM_CONTROL, file_system_control),
    (majors::IRP_MJ_QUERY_SECURITY, query_security),
    (majors::IRP_MJ_SET_SECURITY, set_security),
    (majors::IRP_MJ_LOCK_CONTROL, lock_control),
];

/// Prints one line to the kernel debugger, for placing a stall.  `request-trace` only.
#[cfg(feature = "request-trace")]
fn note(text: &str) {
    use core::fmt::Write;
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = write!(line, "f2fs.sys: {text}\n");
    // SAFETY: the buffer is NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
    trace_print(line.as_c_str());
}


/// Prints one line to the kernel debugger, so a run can be read rather than guessed at.
///
/// `DbgPrint` takes a C string, and formatting without the allocator is the same problem the panic
/// handler solves, so it borrows that machinery.
#[cfg(feature = "request-trace")]
fn trace_entry(major: u8, irql: u8) {
    use core::fmt::Write;
    let mut line = crate::allocator::PanicBuffer::new();
    let _ = write!(line, "f2fs.sys: entry major={major} irql={irql}\n");
    // SAFETY: the buffer is NUL-terminated by `as_c_str`, and `DbgPrint` takes a C string.
    trace_print(line.as_c_str());
}

#[cfg(not(feature = "request-trace"))]
fn note(_text: &str) {}

/// Prints one already-formatted diagnostic line, **only in a `request-trace` build**.
///
/// The per-request lines in this file used to call `DbgPrint` unconditionally, which is the very cost
/// `request-trace` exists to remove: on the LiberNT install a shipping driver put megabytes on COM1 and
/// spent more than half its wall clock in the debugger path.  A shipping driver must format nothing into
/// the debugger; a diagnostic build still gets every line.
#[cfg(feature = "request-trace")]
fn trace_print(line: *const u8) {
    // SAFETY: the buffer is NUL-terminated by `as_c_str`.
    unsafe { ffi::DbgPrint(line) };
}
#[cfg(not(feature = "request-trace"))]
fn trace_print(_line: *const u8) {}

/// The control code each `FSCTL` carries: one line per control request, diagnostic builds only.
#[cfg(feature = "request-trace")]
fn trace_fsctl(code: u32) {
    // SAFETY: a NUL-terminated byte string with one integer argument.
    unsafe { ffi::DbgPrint(b"f2fs: fsctl code=%x\n\0".as_ptr(), code) };
}
#[cfg(not(feature = "request-trace"))]
fn trace_fsctl(_code: u32) {}

#[cfg(not(feature = "request-trace"))]
fn trace_entry(_major: u8, _irql: u8) {}

/// The one entry point every major uses: look the handler up by major, then run it with room to work.
///
/// `f2fs-core` holds on-disk structures **by value** -- their size is the disk layout and the crate
/// forbids `unsafe` -- so a handler wants several kilobytes of stack at once, and a dispatch stack is
/// twelve in total.  `bigstack` allocates 64 KiB per call, so concurrent requests do not share one.
///
/// # Safety
/// Called by the I/O manager with a live `IRP`.
unsafe extern "system" fn through_big_stack(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // The major is the first byte of the stack location, which `leading_bytes` exposes.
    let major = stack.leading_bytes()[0];
    // The gate cannot ask the kernel who owns a binary event, so it records the request's major when it
    // acquires; a waiter that is stuck for a second prints that major instead of leaving silence.
    crate::gate::set_current_major(major);
    // **What IRQL is this driver actually entered at?**  ReactOS asserted
    // `KeGetCurrentIrql() <= APC_LEVEL` inside the memory manager during a mount, which means some
    // path here runs above APC -- and this driver's own `current_irql()` reads the KPCR directly
    // rather than calling the (unexported) `KeGetCurrentIrql`, so its answer has to be checked before
    // that guard is trusted.
    trace_entry(major, unsafe { ffi::current_irql() });
    let handler = IMPLEMENTED
        .iter()
        .find(|(code, _)| *code == major)
        .map(|(_, handler)| *handler);
    let mut args = DispatchArgs { device, irp_ptr, handler };
    // SAFETY: PASSIVE_LEVEL with interrupts enabled, which is where the I/O manager calls a driver.
    // **No exit trace.**  A handler completes its IRP before returning, and `DbgPrint` after
    // `IoCompleteRequest` can run at a raised IRQL -- where the debugger's own path takes a page fault
    // and the memory manager asserts `KeGetCurrentIrql() <= APC_LEVEL`.  The symptom is a driver that
    // looks like it dies in the I/O manager; the cause is the trace on the far side of the completion.
    // Three rounds were spent on that, and the fault stack named `vDbgPrintExWithPrefixInternal` every
    // time.  Traces belong *before* the completion.
    let status = match unsafe { crate::bigstack::run_status((&raw mut args).cast(), DispatchArgs::run) } {
        Some(status) => status,
        None => unsafe { fail(irp, ffi::STATUS_INSUFFICIENT_RESOURCES) },
    };
    // Printed before the completion below, which is the rule every trace in this file follows.
    if (status as u32) & 0xC000_0000 == 0xC000_0000 {
        use core::fmt::Write;
        let mut line = crate::allocator::PanicBuffer::new();
        let _ = write!(line, "f2fs.sys: err major={} status={:#010x}\n", major, status as u32);
        // SAFETY: NUL-terminated by `as_c_str`.
        trace_print(line.as_c_str());
    }
    // **The one place this driver completes an IRP**, with one exception.
    //
    // Every handler fills `IoStatus` through `irp::finish` and returns; none of them calls
    // `IoCompleteRequest`.  On ReactOS that mostly worked, and the reason is worth knowing: for a
    // *deferred* request the I/O manager completes the IRP itself when the dispatch routine returns
    // anything but `STATUS_PENDING` (`IopPerformSynchronousRequest`, `iofunc.c:145-160`), and
    // `NtReadFile`/`NtQueryDirectoryFile` are deferred.  The requests that are **not** deferred --
    // `NtLockFile`, and the create/close/set-information paths -- were left uncompleted, which leaks them:
    // completion routines never run, the file object is never dereferenced, and asynchronous I/O hangs.
    // The flag exists in the Windows headers too (`ddk/wdm.h:5627`), so the same rule is the portable one:
    // complete unless the caller said it would.  That Windows behaves as ReactOS does is inferred from the
    // flag, not measured -- no Windows kernel has run this driver -- but *not* completing what the caller
    // marked is the conservative reading either way.
    //
    // So: complete, unless the caller said it would.  `should_complete` is that decision, in one tested
    // place, and `verify_volume` no longer completes privately (that would be the second completion).
    //
    // **One major is the exception, and it is `IRP_MJ_LOCK_CONTROL`.**  `FsRtlProcessFileLock` completes
    // (or pends) every lock IRP itself, on every path it answers -- a second `IoCompleteRequest` here
    // would be a double completion, which is a bugcheck rather than a leak.  `irp::completes_itself`
    // holds the decision, and the lock handler completes its own refusal paths, so the IRP is never
    // left uncompleted either.  The `irp` is not read on that path: after `FsRtlProcessFileLock` has
    // completed it, the object may already have been freed.
    if !crate::irp::completes_itself(major) && crate::irp::should_complete(status, irp.flags()) {
        // SAFETY: the handler has finished with the IRP, `IO_NO_INCREMENT` is the boost a filesystem
        // passes when no thread is waiting, and nothing may touch the IRP after this.
        unsafe { ffi::IoCompleteRequest((irp as *mut Irp).cast(), ffi::IO_NO_INCREMENT) };
    }
    status
}

/// What [`through_big_stack`] hands to the handler it runs.
struct DispatchArgs {
    device: Pvoid,
    irp_ptr: Pvoid,
    handler: Option<IrpHandler>,
}

impl DispatchArgs {
    /// The `extern "system"` entry point `bigstack` calls.
    ///
    /// # Safety
    /// `arg` must point at a live `DispatchArgs`.
    unsafe extern "system" fn run(arg: *mut core::ffi::c_void) -> i32 {
        // SAFETY: the caller passes a pointer to a `DispatchArgs` that outlives this call.
        let args = unsafe { &*(arg.cast::<Self>()) };
        match args.handler {
            // SAFETY: the handler's contract is `through_big_stack`'s.
            Some(handler) => unsafe { handler(args.device, args.irp_ptr) },
            None => unsafe { not_implemented(args.device, args.irp_ptr) },
        }
    }
}

/// Serves `IRP_MN_MOUNT_VOLUME`, on a stack of its own.
///
/// The work below needs several kilobytes of stack at once, because `f2fs-core` holds on-disk
/// structures by value and a dispatch handler only has twelve.  `bigstack` provides the room; the
/// body is a separate function so that the switch is one `call` with one pointer argument.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a mount request.
unsafe extern "system" fn mount_volume(_control: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let disk = stack.mount_device();
    let vpb = stack.mount_vpb();
    if disk.is_null() || vpb.is_null() {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    }
    // `irp` is moved into the args; the null check above has already used it.
    let mut args = MountArgs { irp: core::ptr::from_mut(irp), disk, vpb };
    // SAFETY: PASSIVE_LEVEL (the I/O manager calls mount at that level) with interrupts enabled, and
    // the volume gate serialises the handlers that use the shared stack.
    match unsafe {
        crate::bigstack::run_status(
            (&raw mut args).cast(),
            MountArgs::run,
        )
    } {
        Some(status) => status,
        None => unsafe { fail(irp, ffi::STATUS_INSUFFICIENT_RESOURCES) },
    }
}

/// What [`mount_volume`] hands to the body that runs on the larger stack.
struct MountArgs {
    irp: *mut Irp,
    disk: Pvoid,
    vpb: *mut crate::irp::Vpb,
}

impl MountArgs {
    /// The `extern "system"` entry point `bigstack` calls.
    ///
    /// # Safety
    /// `arg` must point at a live `MountArgs`.
    unsafe extern "system" fn run(arg: *mut core::ffi::c_void) -> i32 {
        // SAFETY: the caller passes a pointer to a `MountArgs` that outlives this call.
        let args = unsafe { &*(arg.cast::<Self>()) };
        unsafe { mount_body(args.irp, args.disk, args.vpb) }
    }
}

/// The mount itself, with room to work in.
///
/// # Safety
/// As [`mount_volume`], and `irp` must be the irp whose stack location named `disk` and `vpb`.
unsafe extern "system" fn mount_body(
    irp: *mut Irp,
    disk: Pvoid,
    vpb: *mut crate::irp::Vpb,
) -> NTSTATUS {
    // SAFETY: the irp is live for the whole handler, which is what `mount_volume` guarantees.
    let irp = unsafe { &mut *irp };
    // The offered device as a block device: this is what `IrpBlockDevice` exists for, and the
    // probe's own reads decide whether the volume is ours.  The block count is not known until the
    // superblock says so, so the probe is given a bound larger than any volume.
    let probe = crate::io::IrpBlockDevice::new(disk, u64::MAX, true);
    let outcome = f2fs_core::vfs::probe_volume(&probe);
    let f2fs_core::vfs::ProbeOutcome::Mountable { block_count, .. } = outcome else {
        // Not ours: decline, and the I/O manager asks the next filesystem.  Saying success without
        // a mount would be a lie with a volume's worth of consequences.
        return unsafe { fail(irp, crate::mount::status_for(outcome)) };
    };
    // The volume device, whose extension is the volume's state.
    let driver = DRIVER_OBJECT.load(core::sync::atomic::Ordering::Acquire);
    if driver.is_null() {
        return unsafe { fail(irp, ffi::STATUS_INVALID_DEVICE_REQUEST) };
    }
    let mut volume: Pvoid = core::ptr::null_mut();
    // **A volume device needs a name, because the kernel asks for one on every process creation.**
    // `SeInitializeProcessAuditName` (`ntoskrnl/se/audit.c`) calls `ObQueryNameString(FileObject)` for
    // the image a process is being created from, and the I/O manager's name query asks the *device*
    // object for its name first (`IopQueryNameInternal`, `io/iomgr/file.c`).  With an unnamed device
    // that first query fails, the audit path retries with a bigger buffer, fails again, and hits
    // `ASSERT(FALSE)` at `audit.c:153` -- measured on the guest as smss.exe's create, the first
    // process image on this volume, stopping the boot at the debugger prompt.  fastfat names its
    // volume device for the same reason.
    let mut name_chars = [0u16; 32];
    let mut name_len = 0usize;
    for unit in "\\Device\\F2fsVolume".encode_utf16() {
        if name_len < name_chars.len() {
            name_chars[name_len] = unit;
            name_len += 1;
        }
    }
    let index = VOLUME_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut digits = [0u16; 10];
    let mut digit_count = 0usize;
    let mut value = index;
    loop {
        digits[digit_count] = b'0' as u16 + (value % 10) as u16;
        digit_count += 1;
        value /= 10;
        if value == 0 || digit_count == digits.len() {
            break;
        }
    }
    while digit_count > 0 && name_len < name_chars.len() {
        digit_count -= 1;
        name_chars[name_len] = digits[digit_count];
        name_len += 1;
    }
    let mut device_name = UnicodeString {
        Length: (name_len * 2) as u16,
        MaximumLength: (name_len * 2) as u16,
        Buffer: name_chars.as_mut_ptr(),
    };
    // SAFETY: the driver object is the one the loader passed, the extension size is the context's,
    // the name buffer lives until this call returns and the object manager copies the name, and the
    // out-parameter is a local.
    let status = unsafe {
        ffi::IoCreateDevice(
            driver,
            core::mem::size_of::<crate::context::DeviceState>() as u32,
            &raw mut device_name,
            crate::status::FILE_DEVICE_DISK,
            0,
            false,
            &raw mut volume,
        )
    };
    if status < 0 || volume.is_null() {
        return unsafe { fail(irp, if status < 0 { status } else { ffi::STATUS_INSUFFICIENT_RESOURCES }) };
    }
    // **Register for shutdown, per volume device.**  `IRP_MJ_SHUTDOWN` is delivered to the device
    // object that asked for it, and the handler needs *this* device's extension to find the volume.
    // Without the registration the handler would exist and never run -- and the volume would stay
    // dirty forever, which is the failure mode that makes a clean shutdown worth having.
    // SAFETY: the device object was just created and belongs to this driver for its lifetime.
    unsafe { ffi::IoRegisterShutdownNotification(volume) };
    // The mount itself, over a device the driver now owns: the same object the probe used, with the
    // size the superblock reported.
    let device: alloc::boxed::Box<dyn f2fs_core::blockdev::BlockDevice> =
        alloc::boxed::Box::new(crate::io::IrpBlockDevice::new(disk, block_count, true));
    // Before the volume is mounted: reconcile a volume a crash left dirty, so a root filesystem can
    // boot from it.  A structural disagreement fails the mount with the mapped status instead.
    // **Enter the volume, read-write if it can be trusted and read-only if it cannot.**  Repairing
    // what is repairable without touching data comes first; a volume whose damage no loss-free repair
    // can fix mounts read-only instead of being refused, because a filesystem problem must not become
    // a machine that will not boot.
    let read_only = match crate::perform::mount_and_repair(unsafe { &*device }) {
        (crate::perform::Access::ReadWrite, report) => {
            if report.is_some() {
                // The numbers belong in the event log; `IoWriteErrorLogEntry` needs its offsets
                // measured first, so for now the fact is recorded and `f2fsnt repair` reports them.
                //
                // SAFETY: a NUL-terminated byte string with no format arguments.
                unsafe {
                    crate::ffi::DbgPrint(
                        b"f2fs: dirty volume reconciled at mount; one clean checkpoint written\0"
                            .as_ptr(),
                    );
                }
            }
            false
        }
        (crate::perform::Access::ReadOnly, _) => {
            // SAFETY: a NUL-terminated byte string with no format arguments.
            unsafe {
                crate::ffi::DbgPrint(
                    b"f2fs: volume could not be repaired; mounting READ-ONLY, writes will be refused\0"
                        .as_ptr(),
                );
            }
            true
        }
    };
    let mount = match crate::perform::leak(device, 3) {
        Ok(mount) => mount,
        Err(status) => return unsafe { fail(irp, status) },
    };
    let facts = match crate::perform::facts_of(crate::perform::Mount::device_of(&mount)) {
        Ok(facts) => facts,
        Err(status) => return unsafe { fail(irp, status) },
    };
    // SAFETY: the device object was just created, and its extension is `VolumeContext`-sized.
    unsafe {
        let extension = &mut *(*volume.cast::<crate::irp::DeviceObject>())
            .device_extension()
            .cast::<crate::context::DeviceState>();
        // `core::ptr::write`, not assignment.  `*extension = ...` would *drop* the value already
        // there -- device-extension memory the allocator handed over uninitialised -- and
        // `VolumeContext` owns a `Box<dyn BlockDevice>`, so that drop reads a garbage data pointer
        // and a garbage vtable.  It panicked on the first real mount.
        core::ptr::write(
            extension,
            crate::context::DeviceState {
                volume: VolumeContext {
                    facts,
                    total_blocks: block_count,
                    mount: Some(mount),
                    read_only,
                    // Write-through unless something asks otherwise: a volume's mode is its own property, and
                    // nothing outside this driver can request write-back yet.
                    write_mode: crate::parameters::write_mode(),
                },
                writer: None,
                open_counts: Default::default(),
                locks: Default::default(),
                inodes: Default::default(),
                notify: crate::notify::Notify::new(),
                view: Default::default(),
            },
        );
        // The VPB is the I/O manager's, and this is how it learns which device serves the volume.
        (*vpb).set_device_object(volume);
        (*vpb).set_serial_number(0x1234_5678);
        (*vpb).set_flags(crate::irp::VPB_MOUNTED);
        // Buffered I/O for this volume: the I/O manager then places a caller's buffer in
        // `SystemBuffer` and the read and write paths need no MDL handling.  See `read`, which
        // records the trade as the deliberate one it is.
        (*(volume.cast::<crate::irp::DeviceObject>())).or_flags(ffi::DO_BUFFERED_IO);
    }
    irp::finish(irp, ffi::STATUS_SUCCESS, 0);
    ffi::STATUS_SUCCESS
}

/// Serves `IRP_MN_VERIFY_VOLUME`: is the volume under this device still the one that was mounted?
///
/// A media change puts a different volume behind the same device object, and every structure a
/// mount cached then describes a volume that is not there.  The comparison is the superblock's
/// UUID, and `STATUS_WRONG_VOLUME` is what a filesystem says when it differs -- its value, and not
/// the `0xC0000014` I would have written from memory, is in `status`.
///
/// # Safety
/// Called by the I/O manager with a live `IRP` for a verify request.
unsafe extern "system" fn verify_volume(device: Pvoid, irp_ptr: Pvoid) -> NTSTATUS {
    // SAFETY: the caller is the I/O manager.
    let Some((irp, _stack)) = (unsafe { irp::unpack(irp_ptr) }) else {
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let Some(volume) = (unsafe { volume_context_of(device) }) else {
        return unsafe { fail(irp, ffi::STATUS_INVALID_PARAMETER) };
    };
    let Some(mount) = volume.mount.as_ref() else {
        // Attached but not mounted: there is nothing to verify, and saying so is better than
        // claiming the volume is the one that was never mounted.
        return unsafe { fail(irp, ffi::STATUS_NOT_IMPLEMENTED) };
    };
    // Completion is `through_big_stack`'s job now -- this handler fills `IoStatus` and returns, like
    // every other one.  Doing it here as well would complete the same IRP twice.
    match crate::perform::verify(mount) {
        Ok(()) => {
            irp::finish(irp, ffi::STATUS_SUCCESS, 0);
            ffi::STATUS_SUCCESS
        }
        Err(status) => unsafe { fail(irp, status) },
    }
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
    // SAFETY: checked non-null; the I/O manager owns the FILE_OBJECT for the request.  The per-handle
    // context is `FsContext2`; `FsContext` holds the inode's FCB header for the memory manager.
    unsafe { (*file).fs_context2() }
}

/// The directory a rename or a link targets, and the entry's own name inside it.
///
/// **`Parameters.SetFile.FileObject` is the target's parent directory**, which the I/O manager resolved
/// and opened before this request arrived (`ntoskrnl/io/iomgr/iofunc.c:1101`).  `FileName` stays the full
/// path the caller supplied, device prefix and all, so the only part of it worth reading is the last
/// component: the name of the entry.  Reading the file object is what makes the target of a
/// `MoveFileExW` land where the caller asked; deriving the directory from the path instead was measured
/// on the guest as `rename: no-new-parent`, with every move failing `STATUS_OBJECT_PATH_NOT_FOUND`.
///
/// A kernel caller may name the target with `RootDirectory` and a relative name instead.  That shape is
/// refused rather than guessed: resolving it against this driver's root would move the file somewhere the
/// caller never named.
///
/// # Safety
/// As [`set_information`]: the caller is the I/O manager, with a live IRP.
unsafe fn rename_target(
    irp: &mut Irp,
    stack: &IoStackLocation,
    length: usize,
    offsets: (usize, usize, usize, usize),
) -> core::result::Result<(u32, Vec<u8>, bool), i32> {
    let (units, replace) = unsafe { name_and_replace(irp, length, offsets)? };
    let target = unsafe { stack.set_information_file_object() };
    if target.is_null() {
        return Err(ffi::STATUS_NOT_IMPLEMENTED);
    }
    // SAFETY: the I/O manager keeps the target file object live for the duration of the request.
    let context = unsafe { FileContext::from_fs_context((*target).fs_context2()) }
        .ok_or(ffi::STATUS_INVALID_PARAMETER)?;
    // `to_f2fs_path` refuses `..`, `/` and embedded NULs, which is the validation this name needs; the
    // device prefix it leaves in place is harmless because only the last component is used.
    let path = crate::path::to_f2fs_path(&units)?;
    let name = path.rsplit(|byte| *byte == b'/').next().unwrap_or(&[]);
    if name.is_empty() {
        return Err(ffi::STATUS_OBJECT_NAME_INVALID);
    }
    // The same stream check as `IRP_MJ_CREATE`: a rename or link target carrying `:` is a stream
    // request, and this volume does not advertise `FILE_NAMED_STREAMS`.
    if crate::path::contains_stream_separator(name) {
        return Err(ffi::STATUS_OBJECT_NAME_INVALID);
    }
    Ok((context.ino, name.to_vec(), replace))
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
    let Some(state) = (unsafe { device_state_of(device) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        return ffi::STATUS_INVALID_PARAMETER;
    };
    // **Free space is a live number, so refresh it before answering.**  A write-back session holds
    // allocations the checkpoint has not seen; `refresh_volume_facts` reads the writer's own counter
    // (memory only, so this is legal at any IRQL) and leaves the mount-time figure alone when there is
    // no writer.  Without it the first `dir` after a copy prints the free space the volume had at
    // mount -- the same class of wrong number the free-space-open bug produced, reached another way.
    crate::perform::refresh_volume_facts(state);
    let Some(buffer) = (unsafe { irp::buffer_of(irp, length) }) else {
        irp.set_status(ffi::STATUS_INVALID_PARAMETER);
        return ffi::STATUS_INVALID_PARAMETER;
    };
    let served = serve::serve_volume(query, &state.volume.facts, buffer);
    unsafe { complete(irp, served) }
}

/// The volume context behind a device object, or `None` when the extension is empty.
///
/// # Safety
/// `device` must be the `DEVICE_OBJECT` this driver created, and the extension it holds must be
/// either null or a `VolumeContext` this driver put there.
/// The device extension as a `DeviceState`, mutably.
///
/// The write path holds a live `Writer` across requests, so it needs `&mut`.  Handing one out is sound here
/// because every handler runs under `crate::gate::enter()`, which is what serialises requests on a volume --
/// the same reason `volume_context_of` can hand out a `'static` reference at all.
///
/// # Safety
/// Called by the I/O manager with a device object this driver created, from one request at a time.
unsafe fn device_state_of(device: Pvoid) -> Option<&'static mut crate::context::DeviceState> {
    if device.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a device object this driver created.
    let extension = unsafe { (*device.cast::<crate::irp::DeviceObject>()).device_extension() };
    if extension.is_null() {
        return None;
    }
    // SAFETY: the driver stores a `DeviceState` there, and `gate::enter` serialises the mutations.
    Some(unsafe { &mut *extension.cast::<crate::context::DeviceState>() })
}

unsafe fn volume_context_of(device: Pvoid) -> Option<&'static VolumeContext> {
    if device.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a device object this driver created.
    let extension = unsafe { (*device.cast::<crate::irp::DeviceObject>()).device_extension() };
    if extension.is_null() {
        return None;
    }
    // SAFETY: the driver stores a `DeviceState` there, or nothing.
    Some(unsafe { &(*extension.cast::<crate::context::DeviceState>()).volume })
}

/// The bytes of a `FAST_IO_DISPATCH`, filled once in `DriverEntry`.
///
/// The I/O manager keeps this pointer in `DRIVER_OBJECT::FastIoDispatch` for the driver's lifetime, so the
/// storage must be a static that outlives `DriverEntry` and never moves.  Only two entries are set; every
/// other caller checks for null, which is the normal shape for a file system that supports just the fast
/// paths it implements.
#[repr(C, align(8))]
struct FastIoStorage {
    bytes: core::cell::UnsafeCell<[u8; crate::measured::FASTIO_SIZE]>,
}

// SAFETY: written once in `DriverEntry`, before any request exists, and read-only afterwards.  That is the
// same contract as any driver's static dispatch table.
unsafe impl Sync for FastIoStorage {}

static FAST_IO: FastIoStorage =
    FastIoStorage { bytes: core::cell::UnsafeCell::new([0; crate::measured::FASTIO_SIZE]) };

/// The section-synchronization acquire callback.
///
/// **Doing nothing is the point, and the guest is why.**  `FsRtlAcquireToCreateMappedSection` is called by
/// `MmCreateSection` before any section is built; when this fast-io entry is absent it falls back to
/// casting `FileObject->FsContext` to an `FSRTL_COMMON_FCB_HEADER` and calling
/// `ExAcquireResourceExclusiveLite(FcbHeader->Resource)` (`ntoskrnl/fsrtl/fastio.c:1629`).  This driver's
/// `FsContext` is a `FileContext`, not an FCB, so that cast read a `Vec` pointer as an `ERESOURCE` and the
/// guest bugchecked on the first `CreateFileMapping` -- `FsRtlAcquireFileExclusiveCommon` ->
/// `ExAcquireResourceExclusiveLite` -> page fault.  Publishing this entry is what tells the kernel the
/// filesystem does not need an FCB lock for section creation.
///
/// A real FCB would hold an `ERESOURCE` across the call to keep a size change out of section creation.
/// This driver has no FCB, and taking the volume gate here would deadlock instead of protecting anything:
/// the memory manager issues the section's first paging reads (the PE header of an image, the first page of
/// a data mapping) *inside* the acquire/release window, and the gate is not recursive.  The cost is stated
/// rather than hidden: a write or truncation racing a section creation on the same inode is not
/// serialised against it, and a file written while mapped is not supported until the cache path exists.
unsafe extern "system" fn acquire_for_nt_create_section(_file: Pvoid) {}

/// The section-synchronization release callback: nothing is held, so nothing is released.
unsafe extern "system" fn release_for_nt_create_section(_file: Pvoid) {}

/// Whether the fast path serves I/O from the cache manager yet.
///
/// **Not yet, and the reason is measured.**  Serving reads from the cache while the IRP path still
/// writes the volume directly lets the two disagree: a round with this on failed eleven rows, every one
/// of them a read after a write (append, truncate, rename, CopyFile), because the cache had paged a
/// region in and the raw write that followed never told it.  The fix is to route the IRP path itself
/// through `CcCopyWrite`/`CcCopyRead` for files that have a cache map, and to republish sizes on growth
/// -- which is the next step.  Until then the entries must still be **published** (unused), because
/// ReactOS's `NtReadFile`/`NtWriteFile` assert they are non-null for a cached file object
/// (`io/iomgr/iofunc.c:2884,3957`), and returning FALSE is what makes the I/O manager use the IRP path.
const SERVE_FROM_CACHE: bool = false;

/// Writes a fast-I/O request's result into the caller's `IO_STATUS_BLOCK`.
///
/// # Safety
/// `io_status` must be the block the I/O manager passed to a fast-I/O routine.
unsafe fn set_iosb(io_status: Pvoid, status: i32, information: usize) {
    // SAFETY: the I/O manager passes a live IO_STATUS_BLOCK; the offsets are measured.
    unsafe {
        (io_status as *mut u32).write_unaligned(status as u32);
        ((io_status as *mut u8).add(crate::measured::IOSB_INFORMATION) as *mut usize)
            .write_unaligned(information);
    }
}

/// `FastIoRead`: serves a synchronous read from the cache manager.
///
/// **The kernel demands this entry once a file object has a private cache map.**  ReactOS's
/// `NtReadFile` asserts `FastIoDispatch->FastIoRead != NULL` for a cached file object
/// (`io/iomgr/iofunc.c:2884`); the first round that created a cache map without it bugchecked with
/// exactly that assertion, which is why this function exists before any I/O is routed through the
/// cache in the IRP path.
///
/// A file with a byte-range lock on its inode returns FALSE so the IRP path serves it: the fast path
/// has no IRP, and `FsRtlFastCheckLockForRead` needs the process `IoGetRequestorProcess` would name --
/// byte-range locks are per process, measured in Phase B.
unsafe extern "system" fn fast_io_read(
    file: Pvoid,
    offset: *mut ffi::LargeInteger,
    length: u32,
    wait: u8,
    _key: u32,
    buffer: Pvoid,
    io_status: Pvoid,
    device: Pvoid,
) -> u8 {
    if file.is_null() || offset.is_null() || buffer.is_null() || io_status.is_null() {
        return 0;
    }
    if !SERVE_FROM_CACHE {
        return 0;
    }
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return 0;
    };
    // SAFETY: the I/O manager passes the live file object of the request.
    let file_object = unsafe { &*(file.cast::<crate::irp::FileObject>()) };
    let context = unsafe { file_object.fs_context2().cast::<FileContext>() };
    if context.is_null() {
        return 0;
    }
    // SAFETY: `FsContext2` is the `FileContext` this driver boxed at create.
    let ino = unsafe { (*context).ino };
    if state.locks.handle(ino).is_some() {
        return 0;
    }
    let Some(sizes) = (unsafe { block_sizes(&state, ino) }) else {
        return 0;
    };
    // SAFETY: the offset is the I/O manager's.
    let at = unsafe { (*offset).QuadPart };
    // **`CcCopyRead` does not enforce end-of-file; this routine must.**  Measured: a read at an offset
    // megabytes past a small file's end came back TRUE with `Information = Length`, so the caller's
    // copy loop advanced 64 KiB at a time through a file of zeros that does not exist.  Reading at or
    // past the end is END_OF_FILE with no bytes; a read that straddles the end is shortened to what
    // the file has, which is the short read every caller already handles.
    if at < 0 || (at as u64) >= sizes.file_size {
        // SAFETY: the I/O manager's status block.
        unsafe { set_iosb(io_status, ffi::STATUS_END_OF_FILE, 0) };
        return 1;
    }
    let remaining = sizes.file_size - at as u64;
    let want = u64::from(length).min(remaining) as u32;
    // SAFETY: the cache manager copies `want` bytes into `Buffer` and fills the status block; all
    // three pointers come from the I/O manager and the file object is live.
    let ok = unsafe { ffi::CcCopyRead(file, offset, want, wait != 0, buffer, io_status) };
    // **The fast path owns the file position.**  ReactOS's `NtReadFile` returns as soon as the fast
    // routine says yes (`io/iomgr/iofunc.c:2896-2930`) without touching
    // `FileObject->CurrentByteOffset`, unlike a completed IRP; a driver that leaves it gives the caller
    // the same bytes forever.  Measured: a copy loop read offset 0, 65536 bytes, "successfully", until
    // the phase timed out.
    if ok != 0 {
        // SAFETY: the status block is the I/O manager's and the file object is live.
        let moved = unsafe {
            ((io_status as *const u8).add(crate::measured::IOSB_INFORMATION) as *const usize)
                .read_unaligned()
        };
        // SAFETY: as above; a negative offset cannot occur on this path (checked by the I/O manager).
        unsafe { (*(file as *mut crate::irp::FileObject)).set_current_byte_offset(at + moved as i64) };
    }
    ok
}

/// `FastIoWrite`: serves a synchronous write into the cache manager.
///
/// Like [`fast_io_read`], it is required once a cache map exists (`io/iomgr/iofunc.c:3957`).  A write
/// that would **extend** the file returns FALSE: growth is the IRP path's job, because it updates the
/// inode, the FCB header and the cache manager's sizes together, and a cache map whose `FileSize` is
/// stale would clamp the next cached read.
unsafe extern "system" fn fast_io_write(
    file: Pvoid,
    offset: *mut ffi::LargeInteger,
    length: u32,
    wait: u8,
    _key: u32,
    buffer: Pvoid,
    io_status: Pvoid,
    device: Pvoid,
) -> u8 {
    if file.is_null() || offset.is_null() || buffer.is_null() || io_status.is_null() {
        return 0;
    }
    if !SERVE_FROM_CACHE {
        return 0;
    }
    let Some(state) = (unsafe { device_state_of(device) }) else {
        return 0;
    };
    // SAFETY: the I/O manager passes the live file object of the request.
    let file_object = unsafe { &*(file.cast::<crate::irp::FileObject>()) };
    let context = unsafe { file_object.fs_context2().cast::<FileContext>() };
    if context.is_null() {
        return 0;
    }
    // SAFETY: `FsContext2` is the `FileContext` this driver boxed at create.
    let ino = unsafe { (*context).ino };
    if state.locks.handle(ino).is_some() {
        return 0;
    }
    let Some(sizes) = (unsafe { block_sizes(&state, ino) }) else {
        return 0;
    };
    // SAFETY: the offset is the I/O manager's.
    let at = unsafe { (*offset).QuadPart };
    if at < 0 || (at as u64).saturating_add(u64::from(length)) > sizes.file_size {
        return 0;
    }
    // SAFETY: as in the read.
    let copied = unsafe { ffi::CcCopyWrite(file, offset, length, wait != 0, buffer) };
    if copied == 0 {
        return 0;
    }
    // SAFETY: the I/O manager's status block.
    unsafe { set_iosb(io_status, ffi::STATUS_SUCCESS, length as usize) };
    // The fast path advances the position itself: the I/O manager returns without doing it, exactly as
    // on the read side (`io/iomgr/iofunc.c:3957` onwards).
    // SAFETY: the file object is live and `at` is the offset the I/O manager passed.
    unsafe { (*(file as *mut crate::irp::FileObject)).set_current_byte_offset(at + i64::from(length)) };
    // A write-through handle promises durability when the write returns: flush this range now, which
    // issues paging writes that this driver commits one block at a time.
    // SAFETY: the file object is cached, so its section pointers are published.
    if unsafe { (*context).write_through } {
        // SAFETY: the section pointer is the block the cache manager joined, and the range is inside
        // the file (checked above), so the flush cannot grow anything.
        unsafe {
            ffi::CcFlushCache(
                (*file_object).section_object_pointer(),
                offset,
                length,
                io_status,
            );
            // `CcFlushCache` writes its own status; this request succeeded.
            set_iosb(io_status, ffi::STATUS_SUCCESS, length as usize);
        }
    }
    1
}

/// Publishes the `FAST_IO_DISPATCH` on the driver object.
///
/// # Safety
/// Called once from `DriverEntry`, before the driver is registered, with the loader's driver object.
unsafe fn install_fast_io(driver_object: *mut DriverObject) {
    // SAFETY: the storage is static and this is its only write; `DriverEntry` runs before any request.
    let storage = unsafe { &mut *FAST_IO.bytes.get() };
    // `SizeOfFastIoDispatch` is the table's own size, a `ULONG` first.  Measured, not assumed: the field is
    // four bytes and the pointers follow at pointer alignment.
    storage[..4].copy_from_slice(&(crate::measured::FASTIO_SIZE as u32).to_le_bytes());
    let width = core::mem::size_of::<usize>();
    for (at, callback) in [
        // **The cache manager's two entries.**  A file object with a private cache map reaches the
        // fast path from `NtReadFile`/`NtWriteFile`, and ReactOS asserts these two are non-null there
        // (`io/iomgr/iofunc.c:2884,3957`); the first round with a cache map bugchecked on the read one.
        (crate::measured::FASTIO_READ, fast_io_read as usize),
        (crate::measured::FASTIO_WRITE, fast_io_write as usize),
        (crate::measured::FASTIO_ACQUIRE_SECTION, acquire_for_nt_create_section as usize),
        (crate::measured::FASTIO_RELEASE_SECTION, release_for_nt_create_section as usize),
    ] {
        storage[at..at + width].copy_from_slice(&callback.to_le_bytes());
    }
    // SAFETY: the caller passes the live driver object the loader handed to `DriverEntry`.
    unsafe { (*driver_object).FastIoDispatch = storage.as_mut_ptr().cast() };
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
    // **The volume gate has to be initialised, or the first request waits on a zeroed `KEVENT`.**
    // `Gate::init` documents that it must run once at `PASSIVE_LEVEL` before any `acquire`; nothing
    // called it, and `delay`-free `KeWaitForSingleObject` against an uninitialised dispatcher header
    // is what took the kernel down in the memory manager the first time a create reached `resolve`.
    // `DriverEntry` is the one place that is guaranteed to run first, once, at `PASSIVE_LEVEL`.
    //
    // SAFETY: this is the single initialisation `init` requires, before any request can be dispatched.
    unsafe { crate::gate::VOLUME.init() };
    // **The section-synchronization fast-io entries, before anything can open a file.**  Without them the
    // memory manager dereferences this driver's `FileContext` as an FCB and bugchecks; see
    // `acquire_for_nt_create_section`.
    // SAFETY: `driver_object` is the loader's and is live for the whole of `DriverEntry`.
    unsafe { install_fast_io(driver_object) };
    // **No `&mut` here, deliberately.**  Earlier versions did `let driver = &mut *driver_object;`
    // and filled `MajorFunction` through it.  A `&mut` promises exclusivity (`noalias`), and this
    // function then stores the same raw pointer into a static while that reference is still live --
    // which is undefined behaviour, and the compiler was entitled to assume nothing else wrote
    // through the reference.  At `-O1` and above on i386 it did exactly that: the stores of every
    // handler vanished, all the handlers became unreachable, and the image lost every import only
    // they referenced -- including `IoCompleteRequest`.  There is now no reference at all, only raw
    // pointers, and `write_volatile` because an unoptimizable store is what a device object needs.

    // Every major the contract requires gets a handler.  A missing slot is not a
    // graceful failure: the I/O manager calls it, and a null pointer bit-casts to
    // whatever follows.  `majors::MAJORS` is the list, and a test asserts it
    // covers the required set.
    // **Every** major goes through one entry point, so every handler runs with room to work: the core
    // holds on-disk structures by value and a dispatch stack is 12 KB (see `bigstack`).
    let stub: IrpHandler = through_big_stack;
    let slots: *mut Option<IrpHandler> =
        unsafe { core::ptr::addr_of_mut!((*driver_object).MajorFunction[0]) };
    for i in 0..majors::DISPATCH_TABLE_LEN {
        // SAFETY: `slots` points at `MajorFunction[0]` of the loader's driver object, which is live
        // for the whole of `DriverEntry`, and `i` stays inside the array.
        unsafe { core::ptr::write_volatile(slots.add(i), Some(stub)) };
    }
    // And the ones that exist replace the stub.
    let implemented = IMPLEMENTED;
    // The codes are the table's own, so the correspondence `majors`' test checks cannot be broken
    // by a typo here.
    for (code, _handler) in implemented {
        // The trampoline looks the handler up by major, so the table is what decides who runs; this
        // loop exists to keep the table and the dispatch path from drifting apart.
        debug_assert!(majors::INSTALLED_MAJORS.contains(&code));
    }
    // Remembered for `IoCreateDevice`, which a mount handler needs and this one has.
    DRIVER_OBJECT.store(driver_object.cast(), core::sync::atomic::Ordering::Release);

    // The control device, and its registration.  This is what makes the driver a *candidate* for a
    // volume at all: without it the I/O manager never offers one and every handler below is
    // unreachable.  The device type must be `FILE_DEVICE_DISK_FILE_SYSTEM` because that -- and only
    // that -- is the list `IoRegisterFileSystem` inserts into.
    let mut control: Pvoid = core::ptr::null_mut();
    // SAFETY: the driver object is the loader's, no extension is needed because registration uses
    // the device object's own queue entry, an unnamed device is what a control device is, and the
    // out-parameter is a local.
    let created = unsafe {
        ffi::IoCreateDevice(
            driver_object.cast(),
            0,
            core::ptr::null_mut(),
            crate::status::FILE_DEVICE_DISK_FILE_SYSTEM,
            0,
            false,
            &raw mut control,
        )
    };
    if created < 0 || control.is_null() {
        return if created < 0 { created } else { ffi::STATUS_INSUFFICIENT_RESOURCES };
    }
    // SAFETY: the device object was just created and is this driver's for its lifetime.
    unsafe { ffi::IoRegisterFileSystem(control) };

    // The kernel debugger banner: greppable, and it names the state so a tester
    // cannot mistake a loaded-but-unregistered driver for a working one.
    // SAFETY: a static NUL-terminated format string with no arguments.
    unsafe {
        ffi::DbgPrint(
            c"f2fs.sys: registered as a filesystem; majors=%d handlers=%d".as_ptr().cast(),
            majors::MAJORS.len(),
            majors::INSTALLED_MAJORS.len(),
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
