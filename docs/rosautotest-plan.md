# Reusing LiberNT/ReactOS's test suites against the F2FS driver

`rosautotest` and the `kmtests`/`apitests` trees already contain file tests written by people who had a
working filesystem to test against.  This file maps **what is in LiberNT's tree** to what this driver does,
so the reusable parts are found instead of rewritten -- and so the parts that would prove nothing are not run
and counted as coverage.

Everything below was read from `modules/rostests/` in `/var/tmp/libernt-src` (the checkout used for PR #103),
not from memory.  Nothing here has been run against an F2FS volume: the inventory is real, the execution is
owed.

## What exists, and what it is actually for

| suite | what it tests | usable for F2FS? |
|---|---|---|
| `kmtests/ntos_io/IoFilesystem.c` | an FSD, through the kernel API: the `FILE_ALL_INFORMATION` matrix, relative names, query-attributes-missing, and three cache-manager cases | **the one worth adapting** -- but it currently *skips* a third filesystem (below) |
| `kmtests/ntos_io/IoCreateFile.c` | `IoCreateFile`/object-manager path parsing against the system volume | partly; it is about name parsing, not about a foreign volume |
| `apitests/kernel32/FindFiles.c` | `FindFirstFile`/`FindNextFile` **path and pattern validity**, on `C:` | **no, not as it stands**: it `SetCurrentDirectory("C:\\")` in its own bodies (20 calls) and assumes the OS directory is "of the form `C:\OSDir`" |
| `apitests/kernel32/LockFileEx.c` | `IRP_MJ_LOCK_CONTROL` | yes, and it will fail: byte-range locks are not implemented |
| `apitests/kernel32/{GetTempFileName,GetModuleFileName}.c` | Win32 helpers, little FSD surface | marginal |
| `kmtests/ntos_fsrtl`, `novp_fsrtl` | `FsRtl*` library routines | **no** -- kernel library, not an FSD |
| `kmtests/fltmgr` | the filter manager | **no** -- we are not a filter |
| `kmtests/npfs` | the named-pipe filesystem | **no** as a test; **yes as a model** (a third-party FSD in the same tree) |
| `kmtests/kernel32/kernel32_drv.c` | IRP filtering on a *device* (`TestDirectoryControl`, `TestQueryInformation`, `TestSetInformation`) | **no** |

## `IoFilesystem.c`: the closest thing to an FSD test, and why it skips

1,068 lines, by Thomas Faber.  Its entry point is five calls, and the second line is the one that matters:

```c
if (skip(!IsWinPE(), "…requires an installed OS, not WinPE\n"))  return;
TestAllInformation();          /* also detects the filesystem */
if (skip(g_Filesystem != Unknown, "…requires a FAT32 or NTFS SystemRoot backing store\n")) return;
TestRelativeNames();
TestQueryAttributesMissing();
TestSharedCacheMap();
TestReadAfterSmallWrites();
TestCachedReadCleanup();
```

`g_Filesystem` is set by probing `\SystemRoot\system32\ntoskrnl.exe` and classifying it as `NTFS`, `FAT32`
or `Unknown`.  **`Unknown` is the skip**, so an F2FS root would run exactly one function and then retire.
Pointing it at this driver means three changes, in increasing order of honesty:

1. classify F2FS (a `FSType` member and a branch in the detection), and
2. decide what `Unknown` means -- it exists because the *path matrix* expectations differ per filesystem, not
   because F2FS is unknown;
3. accept that the last three cases are **cache manager** tests (`TestSharedCacheMap`,
   `TestReadAfterSmallWrites`, `TestCachedReadCleanup`) and this driver has no cache manager: it is
   write-through with no `Cc` involvement.  Those cases should be studied for what they assert and then
   *declared inapplicable*, not silently passed.

That leaves two functions that are worth more than anything we would write ourselves:

* **`TestAllInformation`** (line 108) -- queries one file, `\SystemRoot\system32\ntoskrnl.exe`, for the whole
  `FILE_ALL_INFORMATION`, and is also where the filesystem is classified: it asks
  `FileFsAttributeInformation` and compares `FileSystemName` against `L"NTFS"` (8 bytes) then `L"FAT32"`
  (10 bytes), falling through to `Unknown`.  This is the class-coverage surface where two of the night's bugs
  lived (`FileAttributeTagInformation` for `DeleteFile`, class 7 for free space).
* **`TestRelativeNames`** (line 388) -- and it is **not** a relative-name smoke test: it holds the *path
  matrix*, 51 `C:` strings and 46 `\SystemRoot` ones across the file, with expected statuses per entry
  (`IoFilesystem.c:422` has `C:\` + `\` -> `STATUS_OBJECT_NAME_INVALID`; `:456` has `C:` + `\` ->
  `STATUS_OBJECT_PATH_NOT_FOUND`).  That is the name-resolution surface, and it is the one this driver is
  weakest on.

**The test volume is the system volume, and that is the real obstacle.**  It is not "an FSD test that takes a
path": it opens `\SystemRoot` throughout, because what it encodes is *system-volume* semantics -- which differ
from a data volume's (`\SystemRoot` resolution, the root directory's own name rules, the boot-critical files a
checker may find).  Pointing it at an F2FS `D:` therefore means either booting ReactOS from F2FS -- which is
what `contrib/freeldr-f2fs/` and PR #103 are for -- or parameterising the volume *and* splitting the
expectations, which is a change to the test's meaning and not to a constant.

Our driver does already report the name a classifier needs: `FileFsAttributeInformation` returns `"F2FS"`
(`perform.rs:971`), four UTF-16 units, so the `>= 8` length test and an 8-byte compare would match.  That is
the easy half.

### `TestRelativeNames` would find a hole on its first run

`IRP_MJ_CREATE` with a non-null `RelatedFileObject` is **refused today**:

```rust
// crates/f2fs-nt/src/dispatch.rs:159
if !related.is_null() {
    // A relative name means "relative to the directory this handle is open on", and this
    // driver does not track that yet.  Resolving it against the volume root instead would
    // open a different file than the caller named.
    return unsafe { fail(irp, ffi::STATUS_NOT_IMPLEMENTED) };
}
```

So this is not a test that *might* find something: it is a documented refusal that no guest probe has ever
pressed on, because the probes all used absolute DOS paths.  It is also the reason `FileRenameInformation`
refuses a non-null `RootDirectory` (`26c0908`): the same missing feature, reached from the other side.

## The honest answer to "which of these test our driver": none

Read the suites' own bodies and the pattern is the same as `IoFilesystem`'s: **they target the system volume.**
`FindFiles.c` changes the current directory to `C:\` in its own test functions (20 calls: `:132`, `:177`,
`:323`, and the wide variants), and its assertions are largely a *path and pattern validity* matrix --
`C:\foobar\system32\..\*`, `\nul\*`, `\system32\..\*` -- rather than an enumeration of a volume it was handed.
`LockFileEx.c` needs a file it creates where it runs.  `IoFilesystem.c` opens `\SystemRoot` throughout.

So a pass from any of them today is a statement about **NTFS on `C:`**, and counts as no evidence about this
driver.  That is not a criticism of the tests -- a suite in a tree with one volume tests that volume -- but it
does mean "reuse the existing file tests" is not a matter of pointing them somewhere.

**The way it *does* work is the other direction:** make F2FS the *system* volume, and every one of these suites
becomes a test of it without an edit.  That is exactly what `contrib/freeldr-f2fs/` and PR #103 are for -- a
boot-stage F2FS reader so an install can live on F2FS.  The test suite we want to reuse is, by construction, a
test of the boot volume, which makes the boot reader the prerequisite for using it rather than an unrelated
deliverable.

If someone would rather parameterise a suite instead, it is a per-test edit (the volume is baked into the
bodies, not into a variable), and the expectations have to be re-derived for a data volume rather than copied.

What we can say about the directory work from 2026-10-28 is therefore still what our own probes say: eight
hand-written ones, recorded in `docs/vm-evidence.md`, not a maintained suite.  That is a weaker footing, and
the plan should not pretend otherwise.

`LockFileEx.c` will fail, and should: byte-range locks are `IRP_MJ_LOCK_CONTROL`, not implemented, and
`docs/nt-integration.md` lists it as an unimplemented major.

## How to point them at an F2FS volume

Both suites want a *path*, and both currently get it implicitly:

* the kmtest reads `\SystemRoot` and `C:\` as constants (e.g. the name matrix at `IoFilesystem.c:422`, `:456`);
* the apitests use whatever directory they are invoked in, with `TestDirectory` as the override used by
  `apitests/sandbox/helper.c` and `kmtests/kernel32/kernel32_drv.c`.

So the smallest honest change is to parameterise the kmtest's volume (`C:` and `\SystemRoot` become variables
set from a test parameter) and to run the apitests with `TestDirectory=D:\`.  That is a change to *their*
tree, which is a conversation with LiberNT rather than something to do unilaterally -- and it is the right
kind of contribution to offer, because it turns our eight probes into their maintained suite.

## What this plan does not claim

Nothing here has been executed against F2FS.  The inventory and the code references are from the tree; the
"would find" statements are about code paths that are *refused in the source*, which is a weaker and safer
claim than a test result.  When any of it runs, the results belong in `docs/vm-evidence.md` as a dated round.
