# `uf2fs.dll` — the NT-side entry points

`fmifs.dll` loads a provider DLL by name, decides it is a provider by **counting how many of five
well-known names resolve** (`dll/win32/fmifs/init.c:104-113`: anything above zero), and then calls
`Format` and `Chkdsk` on it (`init.c:51,54`; the `FormatEx`/`ChkdskEx` bindings there are commented
out).  That is how `format`, `chkdsk` and Disk Management reach a filesystem, and it is what this DLL
now honours.

This crate exists to be those exports and **deliberately contains no checking or formatting logic of its own**.
A second implementation of either would be a second thing to be wrong; there is exactly one of each, and the
CLI and this shim both call them (`f2fs_cli::check`, `f2fs_cli::format::run` → `f2fs_core::format`).

It exports the real `fmifs` names, implements the callback protocol, and refuses — through that callback —
the parameters F2FS cannot honour. **No `fmifs.dll` has ever loaded it**: the only caller is the host `.exe` in
`host/`, under Wine 9.0. That is the first line of [What is not verified](#what-is-not-verified) and it is the
most important sentence here.

## What it exports, and which ABI each name carries

`fmifs.dll` loads a provider DLL and calls it.  The two directions of that relationship use the same
*names* with different *signatures*, and one name cannot honour both -- so the plain names carry the one
fmifs actually calls on us, and the other shape is exported beside it under a prefixed name:

| export | shape | where the shape comes from |
| --- | --- | --- |
| `Format` | `BOOLEAN NTAPI (PUNICODE_STRING, PFMIFSCALLBACK, BOOLEAN, BOOLEAN, MEDIA_TYPE, PUNICODE_STRING, ULONG)` — 7 args, symbol `_Format@28` | `fmifs.h:232-240` (`PULIB_FORMAT`) |
| `Chkdsk` | `BOOLEAN NTAPI (PUNICODE_STRING, PFMIFSCALLBACK, BOOLEAN ×4, PVOID ×4, PULONG)` — 11 args, symbol `_Chkdsk@44` | `fmifs.h:216-228` (`PULIB_CHKDSK`) |
| `f2fs_uf2fs_fmifs_format` | `VOID NTAPI (PWCHAR, FMIFS_MEDIA_FLAG, PWCHAR, PWCHAR, BOOLEAN, PFMIFSCALLBACK)` — 6 args | `fmifs.h:149-157` |
| `f2fs_uf2fs_fmifs_formatex` | the same plus `ULONG ClusterSize` — 7 args | `fmifs.h:159-168` |
| `f2fs_uf2fs_fmifs_chkdsk` | `VOID NTAPI (PWCHAR, PWCHAR, BOOLEAN ×4, PVOID ×2, PFMIFSCALLBACK)` — 9 args | `fmifs.h:109-120` |
| `f2fs_uf2fs_fmifs_chkdskex` | the same nine arguments | `fmifs.h:122-133` |
| `f2fs_uf2fs_check` | `F2fsVerdict (const char *)` — this crate's own, prefixed | `src/lib.rs` |

`FormatEx` and `ChkdskEx` are **not exported under those names** — only their fmifs-API shapes, prefixed, are.
Their *provider*-side shape is not declared
anywhere -- `fmifs.h:230` and `:242` are the words `// FIXME:` -- so there is no provider ABI for those
two names that could be honoured with evidence, and exporting a guessed one is the failure this whole
file exists to avoid.  `fmifs.dll` only *counts* names when it classifies a provider
(`init.c:104-113`: anything above zero), and ReactOS binds only `Format` and `Chkdsk` (`init.c:51,54`;
the `FormatEx`/`ChkdskEx` bindings there are commented out), so two is enough.  Measured:
`classify` reports `ProcCount=2`, with `ChkdskEx`, `Extend` and `FormatEx` **NOT FOUND**.

All ReactOS paths are relative to the `/var/tmp/reactos` checkout this work was measured against.

## Why the plain names carry the provider ABI — and what got it wrong first

`sdk/include/reactos/libs/fmifs/fmifs.h` declares **two different things**, and reading one as the other
is an easy mistake to make.  This crate made it, in the first version of `entry.rs`, and the report that
caught it is worth keeping:

* **what `fmifs.dll` exports** — `Chkdsk`, `ChkdskEx`, `Format`, `FormatEx` taking `PWCHAR`s
  (`fmifs.h:109-168`; `fmifs.spec:1,7,8` declares `Chkdsk`, `Format` and `FormatEx` `stdcall`, while
  `ChkdskEx` is a `stub` on line 2).  This is the surface `chkdsk.exe` and `format.com` call *on fmifs*.
* **what a provider DLL must export** — the header says so itself: `/* Functions provided by u*.dll */`
  (`fmifs.h:214`), then `PULIB_CHKDSK` (`:216-228`) and `PULIB_FORMAT` (`:232-240`), taking
  `PUNICODE_STRING`s, an extra `ExitStatus`/`ClusterSize`, and returning `BOOLEAN`.

Four independent measurements say the second is the one fmifs calls on a provider:
`dll/win32/fmifs/init.c:51,54` casts `GetProcAddress(hMod, "Chkdsk"/"Format")` to `PULIB_CHKDSK` /
`PULIB_FORMAT`; `chkdsk.c:74-84` pushes 11 arguments and `format.c:120-126` pushes 7; and the separate
provider headers agree — `fslib/vfatlib.h:15-37` (`VfatChkdsk`/`VfatFormat`) and `ext2lib.h:13-37`
(`Ext2Chkdsk`/`Ext2Format`) are the same two shapes.

The first version of this crate had it the other way round — the documented `PWCHAR` shapes on the plain
names — which would have been an export that does not honour its contract, with arithmetic attached: a
caller pushing 11 arguments into a 9-argument `ret 36` callee leaves the caller's frame 8 bytes off, and
7 into 6 leaves it 4 off.  That is not a wrong answer, it is stack corruption in the caller, and it would
have been ours.  The binding was flipped on 2026-10-28; `src/entry.rs`'s module doc records the reasoning
and the arithmetic, and the epilogue counts below are the measurement that the flip landed.

### The callback

```c
typedef BOOLEAN (NTAPI *PFMIFSCALLBACK)(CALLBACKCOMMAND Command, ULONG SubAction, PVOID ActionInfo);
```
`fmifs.h:102-107`. `NTAPI` is stdcall; `BOOLEAN` is **one byte** (`typedef BYTE BOOLEAN`,
`/usr/i686-w64-mingw32/include/winnt.h:637`), which is why the Rust side types it `u8` rather than `i32` — a
4-byte return would corrupt every message after it.

`CALLBACKCOMMAND` (`fmifs.h:81-100`) is transcribed **whole**, in order, because the numbers and not the names
are the ABI. `cargo test` asserts each value (`numeric_values_match_the_header`), so a tidy-up that drops a
member fails instead of silently renumbering `OUTPUT` to `DONE`:

| value | member | value | member | value | member |
| --- | --- | --- | --- | --- | --- |
| 0 | `PROGRESS` | 6 | `INSUFFICIENTRIGHTS` | 12 | `UNKNOWNC` |
| 1 | `DONEWITHSTRUCTURE` | 7 | `FSNOTSUPPORTED` | 13 | `UNKNOWND` |
| 2 | `UNKNOWN2` | 8 | `VOLUMEINUSE` | 14 | `OUTPUT` |
| 3 | `UNKNOWN3` | 9 | `UNKNOWN9` | 15 | `STRUCTUREPROGRESS` |
| 4 | `UNKNOWN4` | 10 | `UNKNOWNA` | 16 | `CLUSTERSIZETOOSMALL` |
| 5 | `UNKNOWN5` | 11 | `DONE` | | |

Which commands this DLL sends, and what `ActionInfo` points at:

| command | sent for | `SubAction` | `ActionInfo` | source of that meaning |
| --- | --- | --- | --- | --- |
| `OUTPUT` (14) | every message | 1 | `TEXTOUTPUT *` = `{ ULONG Lines; PCHAR Output; }` | struct: `fmifs.h:30-34`. The mapping "one message per call, `Lines`=1, `Output` NUL-terminated ASCII" is **ours** — the header names the fields and says no more |
| `PROGRESS` (0) | coarse stages | percentage | NULL | **inferred**: the header associates no structure with `PROGRESS` (`fmifs.h:83`). Stage markers only (0/10/90/100), never an interpolated estimate |
| `DONE` (11) | final result, documented-shape calls only | exit status | `BOOLEAN *` (success) | **measured**: `chkdsk.c:95` `Callback(DONE, Status, &Success)` and `format.c:137` `Callback(DONE, 0, &Success)` |
| `FSNOTSUPPORTED` (7) | not an F2FS request | 0 | NULL | command name from `fmifs.h:90` |
| `CLUSTERSIZETOOSMALL` (16) | cluster size below one F2FS block | 4096 (the size that would work) | NULL | command name from `fmifs.h:99` |

Never sent, because nothing in the ReactOS tree defines what they would mean and no code path here produces
them: `DONEWITHSTRUCTURE`, `STRUCTUREPROGRESS`, `INSUFFICIENTRIGHTS`, `VOLUMEINUSE`, and the `UNKNOWN*`
members. (Measured: `grep` for those names across `/var/tmp/reactos` finds only the enum declarations.)

Two behaviours of the callback are **ours, inferred**, and stated as such rather than measured:

* **A `FALSE` return stops the operation.** Once the callback says stop, nothing further is sent — not even
  `DONE` — and the call reports failure. The transcript has rows for it (`-x`: a stop before anything is
  written; `-x3`: a stop after the audit ran), and the late-stop case needed a fix — see §2. The header types the
  return and does not document its meaning.
* **A NULL callback is tolerated**: the work still happens, there is just nobody to tell.

## Per entry point, per parameter

The table below is the **fmifs-API shape** (`f2fs_uf2fs_fmifs_format` / `…_formatex`), because that is the
shape whose parameter list a reader of `fmifs.h` expects.  In that shape `Format` is `FormatEx` with
`ClusterSize = 0` — literally what `fmifs.dll` does (`format.c:27-33`).  The **provider** shape (`Format`) has
no file-system-name parameter (fmifs already chose the DLL: `init.c:43`), takes `PUNICODE_STRING`s instead of
`PWCHAR`s, and adds `BackwardCompatible`; the rows whose text says so are the ones that differ.

| parameter | what happens |
| --- | --- |
| `DriveRoot` | fmifs shape: NUL-terminated UTF-16 (bounded at 8192 units → `None`). Provider shape: a `PUNICODE_STRING`, read through its `Length` and never through a terminator (`ndk/umtypes.h:143-148`). Either way it becomes a path, opened with `f2fs_host::FileDevice`. Null / unterminated / invalid UTF-16 ⇒ `OUTPUT` naming it, `DONE` failure. **A raw volume path (`\\.\X:`, `\??\C:`) is untested and would open the volume only if the OS maps it as a file.** |
| `MediaFlag` / `MediaType` | recorded in an `OUTPUT` line and **not acted on**: an F2FS layout does not depend on the media type, and the reference `mkfs.f2fs` has no such option. Named from `fmifs.h:51-78` (`FMIFS_FLOPPY`=8, `FMIFS_REMOVABLE`=11, `FMIFS_HARDDISK`=12) in the fmifs shape and from `winioctl.h:339-366` in the provider shape — two different enums that coincide at 11/12, which is why the code keeps them apart (`MediaParam`). |
| `Format` (the FS name) | fmifs shape only: must be `F2FS`, case-insensitive. Anything else ⇒ `FSNOTSUPPORTED` + `DONE` failure, and **nothing is opened or written**. |
| `BackwardCompatible` | provider shape only (`fmifs.h:236`). `fmifs.dll` sets it for FAT12/16 (`format.c:93-95`); F2FS has one format version, so there is nothing to vary, and an `OUTPUT` line says so rather than dropping it silently. |
| `Label` | passed to `FormatOptions.label`. NULL ⇒ the empty name (legal). Invalid UTF-16 or longer than `MAX_VOLUME_NAME` (`crates/f2fs-core/src/layout.rs:32`, 512 UTF-16 units) ⇒ refusal, because `f2fs_core::format` would otherwise truncate it silently (`format.rs:549`, `.take(MAX_VOLUME_NAME)`) and the truncation would be invisible afterwards. |
| `QuickFormat` | **reported, not varied**: the F2FS formatter has one behaviour (superblock, both checkpoint packs, root inode, rest zeroed). The `OUTPUT` line says so instead of pretending something was skipped. It cannot be honoured differently without reimplementing `f2fs_core::format`, which this crate refuses to do. |
| `ClusterSize` (`FormatEx` only) | **the honest answer is "F2FS has no cluster size"** (`docs/roadmap.md` §2: `mkfs.f2fs` has no such option; the analogous knob is `-s`, segments-per-section, a different parameter with a different on-disk effect). `0` = default ⇒ proceed; `4096` = the one granularity F2FS has ⇒ proceed; `< 4096` ⇒ `CLUSTERSIZETOOSMALL` (sub-action 4096) + failure; anything else ⇒ `FSNOTSUPPORTED` + failure. Every refusal returns before the first `open`, which is why the untouched-image check below is not a promise but a measurement. |
| `ClusterSize` on the provider shape | identical policy (`PULIB_FORMAT` carries it too, `fmifs.h:240`). |

`Chkdsk`: `Unused2`/`Unused3` are named unused by the header (`fmifs.h:118-119`) and are not read; the provider
shape's four trailing `PVOID`s are `pUnknown1..4` (`fmifs.h:224-227`), which ReactOS fills with `NULL`
(`chkdsk.c:80-83`), and are likewise not read.

| parameter | what happens |
| --- | --- |
| `DriveRoot` (and `Format` in the fmifs shape) | as above. The volume is opened **read-only** — there is no writable handle anywhere in `chkdsk_cmd.rs`, so "repair" cannot happen by accident. |
| `CorrectErrors` (`FixErrors`) | no repair path is wired here, and the volume handle is read-only. If the audit finds **no** problems, the call succeeds — there was nothing to correct. If it finds problems, the problem lines are still reported, then an `OUTPUT` line says repair was requested and **not** performed, and the call reports **failure**. Silently reporting success would be the lie. This is measured rather than assumed-unimplementable: the project's own `f2fsnt repair` **refuses the same volumes** — `root-inode-links` ⇒ "2 structural problem(s); refusing to repair a volume whose structure is in doubt", `sit-valid-map` and `checkpoint-body` ⇒ "the volume cannot be checked, so it will not be repaired", image byte-identical afterwards in all three. Wiring repair in would have changed no observed refusal and added a write path to `chkdsk`. |
| `Verbose` | forwards every line the checker produced; without it, one line says how many problems were found and how many checker lines were withheld. The difference is countable in the transcript (1 `OUTPUT` vs 4 for the same image). |
| `CheckOnlyIfDirty` | implemented from the checkpoint's own flags: dirty = not cleanly unmounted (`Checkpoint::is_umount`), or `CP_ERROR_FLAG` (`is_error_state`), or `CP_FSCK_FLAG`/`CP_DISABLED_FLAG` (`needs_fsck`) — `crates/f2fs-core/src/checkpoint.rs:170-215`. Clean ⇒ the audit is **skipped** and said to be skipped; dirty ⇒ it runs and the flags are printed. If the checkpoint cannot be read, the audit runs anyway rather than skipping a damaged volume. Mapping NT's "dirty bit" onto F2FS's checkpoint flags is **our** choice; the flags are measured, the equivalence is not. |
| `ScanDrive` | reads **every block** of the device once and reports how many; a read error fails the call. It is a surface read, not a bad-sector repair, and the wording says so. |

The fmifs-API-shaped exports (`f2fs_uf2fs_fmifs_*`) emit a final `DONE`; the two provider-shaped exports
(`Format`, `Chkdsk`) **do not**, because the caller emits it
(`format.c:137`, `chkdsk.c:95`) and a second one would be a message the contract never promised. They return
`BOOLEAN` instead, and `provider_chkdsk` writes `*ExitStatus` with the same triple as `f2fs_uf2fs_check`
(0 clean, 1 problems, 2 uncheckable). The typedef calls that parameter `ExitStatus` (`fmifs.h:228`), so an
exit-status vocabulary is the reading taken; note that ReactOS then passes it into `DONE`'s `SubAction`, which
it types as an `NTSTATUS` (`chkdsk.c:95`), so on ReactOS a `1` would print as status `0x1`. That collision is
theirs and is written down rather than papered over.

## What is verified now

### 1. It still links, as a user-mode image — and the export table has the real names

```sh
cd /home/erkinalp/f2fsnt/nt-shim        # must be inside nt-shim/ — see §"Build must start inside nt-shim/"
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/var/tmp/tgt-fmifs
cargo build --target i686-pc-windows-gnu --release -j1
```

```
warning: linker stderr: uf2fs-link: dropped the driver link flags inherited from ../.cargo/config.toml:
  -Wl,--as-needed -nostdlib -Wl,--entry,DriverEntry@8 -Wl,--subsystem,native -Wl,--disable-dynamicbase
  -L.cargo/importlibs-i686 -lntoskrnl
         /usr/bin/i686-w64-mingw32-ld.bfd: resolving _Chkdsk by linking to _Chkdsk@44
...
         /usr/bin/i686-w64-mingw32-ld.bfd: resolving _Format by linking to _Format@28
    Finished `release` profile [optimized] target(s) in 5.65s     # a cold build; incremental is ~0.4 s
```

(The six `resolving … by linking to …@NN` lines are ld's stdcall fixups; two are shown, the other four are the
prefixed exports. They matter — see the naming paragraph below — so they are quoted rather than elided.)

`i686-w64-mingw32-objdump -p uf2fs.dll`:

```
	[   0] +base[   1]  0000 Chkdsk
	[   1] +base[   2]  0001 Format
	[   2] +base[   3]  0002 f2fs_uf2fs_check
	[   3] +base[   4]  0003 f2fs_uf2fs_fmifs_chkdsk
	[   4] +base[   5]  0004 f2fs_uf2fs_fmifs_chkdskex
	[   5] +base[   6]  0005 f2fs_uf2fs_fmifs_format
	[   6] +base[   7]  0006 f2fs_uf2fs_fmifs_formatex
```

The names are **undecorated**, which on i386 is not free: an `extern "system"` function's symbol carries its
stdcall decoration (`_Chkdsk@44`, i.e. 44 argument bytes), while `GetProcAddress(hMod, "Chkdsk")` looks for
`Chkdsk`. What resolves this is `#[export_name = "Chkdsk"]` **plus** ld's stdcall fixup: the export directive
names `Chkdsk`, ld finds no such symbol, applies the fixup quoted above, and defines `_Chkdsk` as an alias of
`_Chkdsk@44` — both at the same address, which `nm` shows:

```
$ i686-w64-mingw32-nm uf2fs.dll | grep -E " (T|t) _(Chkdsk|Format)$"
10001470 T _Chkdsk
10001590 T _Format
```

The export *table* below uses the undecorated names, and §2's `GetProcAddress` lines prove the loader resolves
them by name. (The pre-fixup message is a warning, not an error: it is the mechanism, not a defect.)

**Calling convention, measured from the image rather than assumed.** `ret $N` means the callee pops `N` bytes,
which is what stdcall means; a cdecl function ends in a bare `ret`. First `ret` in each export's own block:

```
$ i686-w64-mingw32-objdump -d --no-show-raw-insn uf2fs.dll | awk '…'   # first ret after each label
  _Chkdsk@44                     ret $0x2c     # 44 = 11 arguments, PULIB_CHKDSK
  _Format@28                     ret $0x1c     # 28 =  7 arguments, PULIB_FORMAT
  _f2fs_uf2fs_check              ret (bare)    # cdecl: one const char*
  _f2fs_uf2fs_fmifs_chkdsk@36    ret $0x24     # 36 =  9 arguments (fmifs API)
  _f2fs_uf2fs_fmifs_chkdskex@36  ret $0x24     # 36 =  9 arguments
  _f2fs_uf2fs_fmifs_format@24    ret $0x18     # 24 =  6 arguments (fmifs API)
  _f2fs_uf2fs_fmifs_formatex@28  ret $0x1c     # 28 =  7 arguments
```

Each byte count equals the declared argument list.  The two plain names carry the *provider* shapes -- 44 and
28 -- and the prefixed ones carry fmifs's own API -- 36 and 24 -- which is the arithmetic behind "Why the plain
names carry the provider ABI" above, and the reason the first binding was wrong.

**The image is not byte-reproducible, and a hash is therefore not a source fingerprint.** Two builds of the
same source, in the same target directory, with no change in between, differ in **3 bytes out of 1,765,234**:
the COFF `TimeDateStamp` (file offset 0x88), the PE `CheckSum` that covers it (0xD8), and the export
directory's own time stamp (which mirrors the build time). Everything else — every instruction — is identical.
So the sha256 in `evidence/*.log` identifies *the build that produced that transcript*, and a different hash
means "different build", not "different source".

`FormatEx` and `ChkdskEx` have no line here because they are not exported; the fmifs-API shapes we do keep
are the prefixed ones, and the `@36` on those is what a caller of fmifs's own API would push.

### 2. The contract, exercised — under wine-9.0, by `host/fmifs-host.c`

The host does what `fmifs.dll` does — `LoadLibraryA` (`init.c:43`), `GetProcAddress` (`init.c:51-55`),
`GetProcAddress` on all five names to classify (`init.c:104-113`) — and passes a `PFMIFSCALLBACK` that prints
every message with its numeric command, its `ActionInfo`, and, for `OUTPUT`/`DONE`, the payload behind it. It
contains no F2FS knowledge: every number in the transcript either came out of the DLL or is a parameter it was
told to pass.

```sh
i686-w64-mingw32-gcc -O2 -Wall -Wextra -o run/fmifs-host.exe nt-shim/host/fmifs-host.c
cp /var/tmp/tgt-fmifs/i686-pc-windows-gnu/release/uf2fs.dll run/
P="/media/erkinalp/SteamLibrary/steamapps/common/Proton 9.0 (Beta)"
export WINEPREFIX=/var/tmp/pfx-uf2fs     # must exist and be owned by you
"$P/files/bin/wine" run/fmifs-host.exe format 'Z:\var\tmp\fmifs-work\img\fmt.img'
```

Classification, first, because it is the thing `init.c` does to decide a DLL is a provider at all:

```
loaded uf2fs.dll at 7b9d0000
GetProcAddress("Chkdsk") -> 7b9d1470
GetProcAddress("ChkdskEx") -> 00000000   NOT FOUND
GetProcAddress("Extend") -> 00000000   NOT FOUND
GetProcAddress("Format") -> 7b9d1590
GetProcAddress("FormatEx") -> 00000000   NOT FOUND
classification: ProcCount=2 (init.c:104-113); a provider is anything above 0
```

The addresses are the PE export RVAs plus the image base (`0x1470`, `0x1590`), i.e. `GetProcAddress` found the
exports the export table lists, by name.  The three `NOT FOUND` lines are the design: `FormatEx`/`ChkdskEx` have
no documented provider ABI (above) and `Extend` is not a filesystem operation this provider has.

**Success, and a failure, side by side.** Format writes 64 MiB and reports 16 messages — 12 `OUTPUT`, 3
`PROGRESS`, 1 `DONE`; a refusal reports 3 and stops. Verbatim from
`evidence/fmifs-wine9-verify.log`, with the `loaded`/`GetProcAddress` lines elided after the first block.
Two elisions, both marked: the host's own explanatory sub-line under each `PROGRESS`
(`[cb]   PROGRESS percentage=…`) is dropped for width, and `ActionInfo` is a pointer to a stack temporary, so
those addresses — and only those — differ between runs.  Everything else is the text the DLL sent.

```
### f2fs_uf2fs_fmifs_format, fresh 64 MiB image   (fmifs's own API shape; it emits DONE)
loaded uf2fs.dll at 7b9d0000
calling Format("Z:\var\tmp\fmifs-work\img\fmt.img", FMIFS_HARDDISK, "F2FS", "fmifs-host", quick=1, cluster=0)
GetProcAddress("f2fs_uf2fs_fmifs_format") -> 7b9d36b0
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: cluster size 0 accepted (F2FS allocates in 4096-byte blocks; 0 means default and 4096 is that granularity)"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: QuickFormat is set, but the F2FS formatter has one behaviour: it writes the superblock, both checkpoint packs and the root inode, and zeroes the rest of the device. Nothing is skipped"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: FMIFS media flag 12 (FMIFS_HARDDISK); an F2FS layout does not depend on the media type, so it is recorded and not acted on"
...
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: formatted 16384 blocks, 16777216 usable"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: blocks written : 16408"
[cb] cmd=PROGRESS(0) sub=90 actioninfo=00000000
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: done — the volume reads back as F2FS"
[cb] cmd=PROGRESS(0) sub=100 actioninfo=00000000
[cb] cmd=DONE(11) sub=0 actioninfo=0064fe0c
[cb]   DONE status=0 success=1
exit 0 (DONE success=1 status=0)

### FormatEx cluster=512 (< 4096): CLUSTERSIZETOOSMALL + DONE success=0, nothing written
calling FormatEx("Z:\var\tmp\fmifs-work\img\fmt-e.img", FMIFS_HARDDISK, "F2FS", "fmifs-host", quick=1, cluster=512)
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc9c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: cluster size 512 is smaller than an F2FS block (4096); refusing, nothing written"
[cb] cmd=CLUSTERSIZETOOSMALL(16) sub=4096 actioninfo=00000000
[cb] cmd=DONE(11) sub=1 actioninfo=0064fe30
[cb]   DONE status=1 success=0
exit 3 (DONE success=0 status=1)
```

The checker, on a CLI-corrupted image, with `Verbose` so the checker's own lines are forwarded — and **with no
duplicate summary**, because the forwarded text already carries one:

```
### Chkdsk -v on the corrupted image
calling Chkdsk("Z:\var\tmp\fmifs-work\img\corrupt.img", "F2FS", correct=0, verbose=1, only_if_dirty=0, scan=0)
[cb] cmd=PROGRESS(0) sub=0 actioninfo=00000000
[cb] cmd=PROGRESS(0) sub=10 actioninfo=00000000
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: problem: /: inode 3 has no links"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: problem: root: link count is 0, the tree implies 2"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: checked 4 inodes, 12346 bytes, 7 live blocks in 24 segments"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: 2 problem(s) found"
[cb] cmd=PROGRESS(0) sub=100 actioninfo=00000000
[cb] cmd=DONE(11) sub=1 actioninfo=0064fe30
[cb]   DONE status=1 success=1
exit 1 (DONE success=1 status=1)
```

`CorrectErrors` on the same image — the parameter that would be a lie if it were ignored:

```
### Chkdsk -f on the corrupted image
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: 2 problem(s) found; 4 checker line(s) withheld, Verbose would print them"
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064e354
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: 2 problem(s) found and CorrectErrors was requested, but this provider has no repair path — the volume is opened read-only and f2fs_cli::check never writes. Nothing was changed. Reporting failure rather than claiming a repair"
[cb] cmd=DONE(11) sub=1 actioninfo=0064fe30
[cb]   DONE status=1 success=0
exit 3 (DONE success=0 status=1)
```

`CheckOnlyIfDirty`, both branches — a clean volume is skipped, and a volume made dirty by the project's own
writer (as a crash would leave it) is audited:

```
### Chkdsk -d on a cleanly-unmounted volume
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: the volume is cleanly unmounted and carries no error or fsck flag, so CheckOnlyIfDirty skips the audit. Nothing was checked"
[cb]   DONE status=0 success=1

### Chkdsk -d on the dirty-but-consistent volume
[cb]   OUTPUT.Lines=1 OUTPUT.Output="chkdsk: the volume is dirty (cleanly_unmounted=false, error_flag=false, needs_fsck=false), so the audit runs"
[cb]   DONE status=0 success=1
```

The dirty fixture is produced by `cargo build --features fixtures --bin mkfixture` then
`mkfixture dirty <copy-of-clean.img>`: `Writer::checkpoint(false)` clears `CP_UMOUNT_FLAG`
(`crates/f2fs-core/src/mutate.rs:2245-2255`) and commits, so the volume is consistent *and* unmounted-dirty.
`f2fsnt check` passes on it, which is the point — it is not damage, it is a flag.

The provider ABI, where there is deliberately no `DONE`:

```
### provider-shaped Format (PUNICODE_STRING, PULIB_FORMAT)
calling provider Format(PUNICODE_STRING "Z:\var\tmp\fmifs-work\img\fmt-d.img", cb, quick=1, backward=0, MediaType=FixedMedia(12), PUNICODE_STRING "provider-format", cluster=0)
...
provider Format returned 1 (success)
summary: pformat messages=15 done=none (expected: the provider shape lets fmifs emit DONE)

### provider-shaped Chkdsk, corrupted image
provider Chkdsk returned 1 (success) and wrote ExitStatus=1
summary: pchkdsk messages=4 done=none (expected: the provider shape lets fmifs emit DONE)

### provider-shaped Chkdsk, garbage image
provider Chkdsk returned 0 (failure) and wrote ExitStatus=2
summary: pchkdsk messages=3 done=none (expected: the provider shape lets fmifs emit DONE)
```

And the callback's veto, in both forms. `-x` answers `FALSE` to the **first** message, before anything is
written; `-x3` answers `FALSE` to the third, i.e. **after** the audit has run and its report is being forwarded:

```
### Format with a callback that returns FALSE on the first message
[cb] cmd=OUTPUT(14) sub=1 actioninfo=0064fc7c
[cb]   OUTPUT.Lines=1 OUTPUT.Output="format: cluster size 0 accepted (F2FS allocates in 4096-byte blocks; 0 means default and 4096 is that granularity)"
[cb] returning FALSE on message 1: the caller asks the DLL to stop
summary: format messages=1 done=none (the DLL sent no DONE at all)
--- exit 72

### chkdsk -v -x3 on the corrupted image (fmifs API shape): the stream stops, and no DONE
[cb] returning FALSE on message 3: the caller asks the DLL to stop
summary: chkdsk messages=3 done=none (the DLL sent no DONE at all)
--- exit 72

### pchkdsk -x3 on the corrupted image (provider shape): the BOOLEAN return must say failure
provider Chkdsk returned 0 (failure) and wrote ExitStatus=2
summary: pchkdsk messages=3 done=none (expected: the provider shape lets fmifs emit DONE)
--- exit 1
```

**The third row is a fix, and here is how it was falsified.** The first version tested `stopped()` only at the
points where the request could still be abandoned, so a stop that arrived while the audit's own lines were being
forwarded was recorded but not honoured: the provider still returned success. Disabling the late check and
rebuilding the same source turns the row above into

```
provider Chkdsk returned 1 (success) and wrote ExitStatus=1
```

— a caller that asked the DLL to stop was told the request had been carried out. With the check in place
(`chkdsk_cmd.rs`, `format_cmd.rs`: `if cb.stopped() { … success: false }` before the success return) it answers
failure. A stop that arrives *after* the formatter ran cannot undo the format; the call still reports failure,
and that is stated rather than glossed: "failure" here means "the request was not carried through to a reported
end", not "nothing was written" — the `-x` row, where nothing was written, is the one that measures that.

Every row of the matrix, one line each. `messages` counts callback invocations; `DONE` is
`(status, success)`; `exit` is the host's code, derived from `DONE` — `0` = success and status 0 (clean), `1` =
success and status 1 (the audit ran and found problems), `3` = `DONE` said failure (which includes "could not
check": the status is 2 and the call reports failure, because the request was not fulfilled), `72` = no `DONE`
at all.  The `fmifs API shape` rows call `f2fs_uf2fs_fmifs_*`; the `provider` rows call `Format`/`Chkdsk`:

| call | messages | `DONE` | exit |
| --- | --- | --- | --- |
| `classify` (no call, just `GetProcAddress`) | – | – | 0 |
| fmifs API `Format` on a fresh 64 MiB image | 16 | (0, 1) | 0 |
| fmifs API `Format`, FS name `NTFS` | 3 | (1, 0) + `FSNOTSUPPORTED` | 3 |
| fmifs API `FormatEx` cluster=512 | 3 | (1, 0) + `CLUSTERSIZETOOSMALL` | 3 |
| fmifs API `FormatEx` cluster=8192 | 3 | (1, 0) + `FSNOTSUPPORTED` | 3 |
| fmifs API `FormatEx` cluster=4096 | 16 | (0, 1) | 0 |
| fmifs API `Format` on a 4 KiB image | 9 | (1, 0) | 3 |
| fmifs API `Format` on a 4 MiB image | 9 | (1, 0) | 3 |
| fmifs API `Format` on a missing path | 7 | (2, 0) | 3 |
| fmifs API `Format` with a stopping callback (`-x`) | 1 | none | 72 |
| provider `Format` (fresh image) | 15 | none (returns 1) | 0 |
| fmifs API `Chkdsk` clean | 5 | (0, 1) | 0 |
| fmifs API `Chkdsk -v` clean | 6 | (0, 1) | 0 |
| fmifs API `Chkdsk` corrupted | 5 | (1, 1) | 1 |
| fmifs API `Chkdsk -v` corrupted | 8 | (1, 1) | 1 |
| fmifs API `Chkdsk -v -x3` corrupted (late stop) | 3 | none | 72 |
| fmifs API `Chkdsk` 64 MiB of random bytes | 4 | (2, 0) | 3 |
| fmifs API `Chkdsk -f` corrupted | 6 | (1, 0) | 3 |
| fmifs API `Chkdsk -f` clean | 6 | (0, 1) | 0 |
| fmifs API `Chkdsk -d` clean | 4 | (0, 1) | 0 |
| fmifs API `Chkdsk -d` dirty | 6 | (0, 1) | 0 |
| fmifs API `Chkdsk -d` on the corrupted (but cleanly-unmounted) image | 4 | (0, 1) | 0 |
| fmifs API `Chkdsk -s` clean | 6 | (0, 1) | 0 |
| fmifs API `ChkdskEx` corrupted | 5 | (1, 1) | 1 |
| fmifs API `Chkdsk`, FS name `NTFS` | 3 | (2, 0) + `FSNOTSUPPORTED` | 3 |
| provider `Chkdsk` clean | 4 | none (returns 1, `ExitStatus`=0) | 0 |
| provider `Chkdsk` corrupted | 4 | none (returns 1, `ExitStatus`=1) | 0 |
| provider `Chkdsk` garbage | 3 | none (returns 0, `ExitStatus`=2) | 1 |
| provider `Chkdsk -x3` corrupted (late stop) | 3 | none (returns 0, `ExitStatus`=2) | 1 |

### 3. What the DLL actually wrote, checked from the other side

A callback transcript proves messages were sent; it does not prove a volume was formatted. So the Linux CLI —
the same `f2fs_cli::check` — reads the images back:

```
-- fmt.img (fmifs API Format wrote it):
   checked 1 inodes, 4096 bytes, 2 live blocks in 24 segments
   no problems found
   f2fsnt check exit=0
   fsck.f2fs -f exit=0
     [FSCK] valid_block_count matching with CP             [Ok..] [0x2]
     ...
     [FSCK] fixing SIT types
     [FSCK] other corrupted bugs                           [Ok..]
     Done: 0.045382 secs
-- fmt-b.img (FormatEx cluster=4096 wrote it):   no problems found, exit 0
-- fmt-d.img (provider-shaped Format wrote it):  no problems found, exit 0
-- dirty.img (the mkfixture volume):             no problems found, exit 0
-- fmt-c.img (the -x "stop" run):   identical to 64 MiB of zeros: NOTHING WAS WRITTEN
-- fmt-e.img, fmt-e2.img (the cluster-size refusals): identical to 64 MiB of zeros: NOTHING WAS WRITTEN
-- small4m.img (too small to hold a volume):          identical to 4 MiB of zeros: NOTHING WAS WRITTEN
```

`fmt.img` was 64 MiB of zeros before the call and is a volume `fsck.f2fs` accepts after it — so the success was
not hardcoded. `fmt-c.img`, `fmt-e.img`, `fmt-e2.img` and `small4m.img` are `cmp`-identical to a fresh zero file
afterwards — so "nothing written" is measured, not asserted. And the volume name in the transcript
(`fmifs-host`, `cluster-4096` in the earlier log, `provider-format`) is read back out of the superblock by the
formatter's own post-write probe, so the `Label` parameter demonstrably reached the disk rather than being
printed and dropped. (`dump.f2fs` in this version does not print the volume name, so the read-back is
`f2fs_core`'s, not an independent decoder's.)

**`[FSCK] fixing SIT types` is fsck's own pass, not a repair of our output — measured against a control.** That
line is alarming enough that it needs the comparison: `fsck.f2fs -f` on a volume built by **`mkfs.f2fs`** itself
prints the same line at the same place, with the same `[Ok..]` on every invariant (`valid_block_count`,
`valid_node_count` ×2, `valid_inode_count`, `free_segment_count`, `next block offset`). `-f` means "force to fix
corruption"; the pass runs unconditionally. So the row above is "fsck accepts the volume and has nothing to
report", and both volumes' exit status is 0. What *would* have failed: any `[Fail]`, a repair that changes a
counter, or a nonzero exit — none of which appears.

### 4. The pre-existing `f2fs_uf2fs_check` evidence still passes

Same five images, same host `.exe` from the earlier session, against the DLL built now:

| image | `uf2fs-host.exe` under wine-9.0 | exit |
| --- | --- | --- |
| `clean.img` | `status=0 (clean) problems=0` | 0 |
| `corrupt.img` (`corrupt --class=root-inode-links`) | `status=1 (problems found) problems=2` | 1 |
| `symlink.img` (`--class=symlink-target`) | `status=1 (problems found) problems=1` | 1 |
| `ckptbody.img` (`--class=checkpoint-body`) | `status=2 (could not be checked) problems=0` | 2 |
| `garbage.img` (64 MiB of `/dev/urandom`) | `status=2 (could not be checked) problems=0` | 2 |

### 5. Rust unit tests, on the host target

`cargo test` inside `nt-shim/` runs eleven tests over the parts that are pure logic — every enum value against
the header, struct layout rules, the cluster-size policy, the two media enumerations, the bounded wide-string
readers, and the callback itself (a recording `PFMIFSCALLBACK` shows that `OUTPUT` really carries the text in a
`TEXTOUTPUT`, that `DONE` really carries a `BOOLEAN *`, that a `FALSE` return stops everything including
`DONE`, and that a **NULL** callback is silence rather than a veto — the first version conflated the two and
turned every NULL-callback call into a no-op, which is what that test was written after).

They run on the *host* (`x86_64`), so they pin rules, not the i386 ABI. The i386 sizes are pinned by the host
program's `_Static_assert`s, which are compiled for the ABI the DLL is; those agree with the Rust side only
because the *behaviour* across the boundary is right. **These tests are not evidence that the ABI is right** —
§1 and §2 are.

### How each claim could fail

* An always-success DLL contradicts the four refusal rows (`FSNOTSUPPORTED`, `CLUSTERSIZETOOSMALL`, the 4 KiB
  image, the missing path) and the corrupt-image `DONE status=1`.
* An always-failure DLL contradicts the clean rows and the two formatted volumes.
* A DLL that answered `DONE` without doing the work still passes §2's transcript and fails §3 — the images
  would be zeros.
* A DLL that ignored `Verbose`, `CorrectErrors`, `CheckOnlyIfDirty` or `ScanDrive` produces identical messages
  for both settings of each. The rows differ instead: `Verbose` 5 vs 6 messages, `-f` on the corrupted image 6
  vs 5 (and `DONE` success 0 vs 1), `-d` 4 vs 6 with a different decision line, `-s` 6 vs 5 with a scan line.
* A DLL that emitted `DONE` from the provider exports would make `messages` 16 and 5 instead of 15 and 4.
* A DLL that took the callback's `FALSE` as decoration would contradict the `-x` and `-x3` rows: the first shows
  the stream stopping before anything is written, the second shows a stop that arrives after the audit reaching
  the provider's `BOOLEAN` return (`0`) and `*ExitStatus` (`2`), and the before/after rebuild above is that row's
  own falsification.
* If the calling convention were `extern "C"`, the epilogues in §1 would be bare `ret`; if an argument were
  missing, the pop count would not equal 4 × the argument count. The host calling through `WINAPI` typedefs and
  getting correct field values on both sides is the second, independent check.

## What is not verified

* **`fmifs.dll` itself was never exercised.** No Windows `fmifs.dll` ever loaded this DLL, no drive letter was
  ever formatted, and the only caller is `host/fmifs-host.c`, which this repository wrote. What §2 shows is
  that the entry points, the callback protocol and the argument handling work when called the way `fmifs.dll`
  calls a provider — not that `fmifs.dll` would call them that way, or that anything would find and register
  this DLL.
* **Which shape a real loader would call is still unmeasured.** The plain names carry the provider ABI
  (`PULIB_*`) and the documented `fmifs.h:109-168` shapes sit beside them under `f2fs_uf2fs_fmifs_*`. That is a
  reading of `init.c:51-55`, `format.c:120-126`, `chkdsk.c:74-84` and `fslib/*.h`; no ReactOS `fmifs.dll` (and no
  Windows one) ever loaded this DLL, so which name it would resolve, and with which arguments it would call it,
  remains an inference from source rather than an observation.
* **`ChkdskEx` and `FormatEx` are not exported under those names**, because their *provider*-side shape is a
  `// FIXME:` in the header (`fmifs.h:230,242` names `PULIB_CHKDSKEX`/`PULIB_FORMATEX` without defining them) and
  a guessed stdcall shape is the failure this crate is arranged against. The measurement that makes the omission
  safe is `init.c:104-113` + `:116-117`: a provider is anything with a count above **zero**, and ReactOS binds
  only `Format` and `Chkdsk` (`init.c:51,54`; `:52,55` are commented out; `fmifs.spec:2,9` declares `ChkdskEx`
  and `FormatEx2` `stub`). Whether Windows' `fmifs.dll` would *prefer* a `ChkdskEx` we do not export, and fall
  back to `Chkdsk` when it is absent, is untested — that fallback is the behaviour the omission relies on.
* **Raw volumes.** Every path here is an image file. `\\.\X:` and the `\??\C:` form `fmifs.dll` actually builds
  (`chkdsk.c:66-70`) were never passed; whether `std::fs` would open one, and what `block_count()` would then
  report, is untested. On a real volume the `Label`/`Format` handling would be the same; the *device* would not.
* **Real Windows NT.** Everything above ran under Wine 9.0's loader and Wine's `kernel32`/`msvcrt`. A PE32 image
  with a CRT entry point loading through Wine is evidence that the toolchain produces a loadable DLL, not that
  `ntdll`'s loader on NT accepts it, and nothing here has touched a Windows kernel.
* **The `PROGRESS` and `OUTPUT` payload conventions are ours.** The header gives `OUTPUT` a `TEXTOUTPUT` struct
  and no semantics; it gives `PROGRESS` no struct at all. A caller that expects a percentage in `ActionInfo`
  rather than in `SubAction`, or that counts the lines in `TEXTOUTPUT.Output`, would disagree. Nothing in the
  ReactOS tree consumes either message, so there is no reference to check against.
* **`FALSE` from the callback meaning "stop"** is inferred from the type, not documented, and the `-x`/`-x3` rows
  are the only evidence for our reading of it. A caller that treats the return as "message received" rather than
  "continue" would still see the same messages; what it would not see is the early exit this DLL performs.
* **`ScanDrive`'s failure path** (an I/O error part-way through the scan) is unexercised; only the
  all-blocks-readable path ran. Nothing here reads a bad sector, retries it, or maps a spare.
* **Nothing here repairs anything.** `CorrectErrors`/`FixErrors` is refused when there is something to correct.
  `f2fsnt repair` exists (`crates/f2fs-cli/src/lib.rs:317`) and rebuilds derived state, but it is not wired to
  this DLL, and it refused all three corruption classes tried (`root-inode-links`, `sit-valid-map`,
  `checkpoint-body`), leaving each image byte-identical. A `chkdsk /f` that actually repaired a volume was never
  run, and no fixture here was ever damaged-then-fixed.
* **`QuickFormat` cannot be honoured**: the reference formatter has one behaviour and `f2fs_core::format`
  reimplements exactly that one. The DLL says so in an `OUTPUT` line instead of pretending.
* **`ClusterSize` has no F2FS meaning**, and the analogous knob (`segs_per_sec`, `mkfs.f2fs -s`) is *not* wired
  from it. `FormatOptions.segs_per_sec` exists (`crates/f2fs-core/src/format.rs:83-91`) and `f2format` exposes
  it, so a future `FormatEx`-adjacent entry point could offer it **as itself**; mapping a cluster size onto it
  would be a different lie.
* **`Extend`** is not exported (`GetProcAddress` returns NULL, above), so ReactOS counts **2** of the 5 names —
  enough, because `init.c:116-117` only requires the count to be above zero.
* **Only `i686-pc-windows-gnu`.** The `x86_64` target was not built; it has a different flag list in the main
  config (`-C link-self-contained=no` is absent there) and a different startfile situation.
* **Concurrency, long paths, and the DLL's own robustness**: two callers at once, a 4000-unit path, a label that
  is exactly `MAX_VOLUME_NAME`, an image that is being written while it is checked — all unexercised. The
  argument readers are bounded and refusable, but that is a reading of the code, not a test.

## Why this is a separate workspace — and why that was not enough

The main workspace carries kernel link flags for `i686-pc-windows-gnu` — `--entry,DriverEntry@8`, `-nostdlib`,
`-lntoskrnl` — because `f2fs-nt` is a driver, and cargo has no per-package `rustflags`. A user-mode DLL needs
the opposite of every one of those, so it gets its own workspace with a path dependency on the crates it reuses.

A separate workspace is **not sufficient**, and that is the whole of this crate's build story. Cargo discovers
`.cargo/config.toml` from the current directory **and every ancestor**, so a build started in `nt-shim/` also
reads `../.cargo/config.toml` — the driver's — and inherits its `[target.i686-pc-windows-gnu] rustflags`. They
cannot be switched off from here, because Cargo **joins** the `rustflags` of every matching `target.<triple>`
entry instead of letting the nearer file replace the further one, and target rustflags are the highest-priority
source (`build.rustflags` is ignored once they exist, and `RUSTFLAGS` is *mutually exclusive* with them rather
than added to them). Measured, not read: a `rustflags` list added to this workspace's config appeared on the
rustc command line **next to** the driver's, not instead of it.

So the flags are removed one level lower, in the linker invocation, by `link-user-mode.sh`, which
`.cargo/config.toml` selects as the linker. Read that file for the full account; the rest of this section is
what it established.

## The link failure, and what it actually was

The symptom was `undefined reference to atexit`, reported against `libstd`'s thread-local destructor guard
(`std/sys/thread_local/guard/windows.rs:163`). The earlier guess in this file was link resolution — order,
`--as-needed`, or the wrong library — and that guess was **wrong in every part**:

| hypothesis | verdict | how it was settled |
| --- | --- | --- |
| `libmsvcrt.a` defines `atexit` (seven times) | **false** | `nm --defined-only /usr/i686-w64-mingw32/lib/libmsvcrt.a` finds no `atexit` at all; it has `__crt_atexit`, `__imp___crt_atexit`, `__register_thread_local_exe_atexit_callback`, and an *undefined* `_atexit` of its own |
| `libstd` does not reference it | **false** | `nm libstd-*.rlib` reports `U _atexit` |
| link order / `--as-needed` | **false** | rustc already passes `-nodefaultlibs` and names every CRT library explicitly (`-lmsvcrt -lmingwex -lmingw32 -lgcc …`), all **after** the rlibs and therefore in the right order; removing `-Wl,--as-needed` from the failing command changed nothing |
| a missing library | **false** | `_atexit` lives in a *startfile*, not in a library: every archive under `/usr/i686-w64-mingw32/lib` was searched and none defines it, while `crt1.o crt1u.o crt2.o crt2u.o dllcrt1.o dllcrt2.o` do |
| the inherited `-nostdlib` | **true** | it implies `-nostartfiles`, which drops the startfile. A three-line C file that calls `atexit` links normally with no flags, fails with exactly this diagnostic under `-nostdlib`, and links again when the shim removes the flag (restoring `dllcrt2.o`). Adding `crt2.o` by hand is *not* a fix — it is the executable startfile, and the link then fails on `_imp__Sleep@4`, `__native_startup_lock` and `__native_startup_state` from `crtexe.c`, which is how the DLL startfile was identified as the one that matters. (ld's PE target prints i386 symbols without the leading underscore, which is why the diagnostic says `atexit` while the symbol is `_atexit` — that decoration is what made the message look like a different problem.) |

The other inherited flags, measured one at a time on a DLL link: `-Wl,--entry,DriverEntry@8` **silently produces
a broken image** — ld only warns `cannot find entry symbol DriverEntry@8; not setting start address` and the DLL
ends up with `AddressOfEntryPoint 0`, i.e. no CRT entry point at all — while `-lntoskrnl` (which does resolve:
mingw ships a `libntoskrnl.a`), `-L.cargo/importlibs-i686` (a directory that does not exist),
`-Wl,--as-needed`, `-Wl,--subsystem,native` and `-Wl,--disable-dynamicbase` are inert in this link. All seven
are dropped anyway, because a user-mode DLL should not carry a single one of them.

**Falsify the fix with one command** — override the shim with the plain linker and the old error comes back:

```sh
cd nt-shim
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/var/tmp/tgt-shim cargo build --target i686-pc-windows-gnu --release \
  --config 'target.i686-pc-windows-gnu.linker="i686-w64-mingw32-gcc"'
# error: linking with `i686-w64-mingw32-gcc` failed: exit status: 1
#   … thread_local/guard/windows.rs:163: undefined reference to `atexit'
```

`-C link-self-contained=no` is inherited too and the shim cannot see it (it is a rustc flag, not a linker
argument), so this crate links the **system** mingw CRT rather than the copy rustc bundles in
`lib/rustlib/i686-pc-windows-gnu/lib/self-contained/`. Both provide `dllcrt2.o` and `_atexit`, and both
produced DLLs that load and return a correct verdict.

## The build must start inside `nt-shim/`

Measured: `cargo build --manifest-path nt-shim/Cargo.toml` from the repository root does **not** read
`nt-shim/.cargo/config.toml`, so the driver's flags come back and the link fails with the original error. The
durable fix is to stop applying kernel link flags tree-wide — emit them from `crates/f2fs-nt/build.rs` as
`cargo::rustc-link-arg`, which is per-package — but that file is outside this crate's scope and the workaround
lives in `link-user-mode.sh` for that reason.

## `F2fsVerdict`, unchanged

`#[repr(C)] { status: c_int, problems: u64 }`. On i386 the C host declares the same 12-byte shape and both sides
pass it back through a hidden pointer; the two sides agree because the verdicts are correct for images the host
never looks at, not because the declarations look alike. `path` is a `*const u8` NUL-terminated string —
**ASCII**, truncated at 4096 bytes, and not the UTF-16 a real Win32 caller would hand over. No allocation
crosses the boundary.

## The raw transcript

Three transcripts: the current re-verification, the run that flipped the binding, and the first run, which is
the record of what was wrong.

* `evidence/fmifs-wine9-verify.log` — **the current one** (2026-10-28, after the late-stop fix): the whole matrix
  from a fresh build, 30 sections, every command echoed above its output. `classify` reports `ProcCount=2`;
  `format`/`formatex` write volumes the Linux CLI and `fsck.f2fs` accept; cluster 512 and 8192 are refused by
  name; `chkdsk` gives 0/1/2 on clean/corrupt/unreadable; `-f` refuses to repair and says so; `-d` skips a clean
  volume and audits a dirty one; `-s` reads every block; the provider shapes return `BOOLEAN` and write
  `ExitStatus`, with no `DONE`; `-x` and `-x3` stop the stream (and, in the provider shape, the return value).
  §2's blocks are quoted from this file, and it ends by re-running the old `f2fs_uf2fs_check` host on the five
  images from the earlier session.
* `evidence/fmifs-wine9-provider-abi.log` — the run that flipped the binding (same behaviour, before the
  late-stop fix, so it has no `-x3` row). Kept because it is the first transcript with the provider ABI on the
  plain names, and the export table it lists is the same seven names.
* `evidence/fmifs-wine9.log` — the first run, against the binding that put fmifs's own API on the plain names.
  Kept as history: it is the measurement that produced the argument in "Why the plain names carry the provider
  ABI", including the epilogue counts `36`/`24` for the two shapes that must not be bound that way.

The script that produced the current log lives outside the repository (it drives tools and fixtures under
`/var/tmp`); §"Reproducing all of it" lists every command it runs, in order.

## Reproducing all of it

```sh
# 1. the DLL
cd /home/erkinalp/f2fsnt/nt-shim
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/var/tmp/tgt-fmifs
cargo build --target i686-pc-windows-gnu --release -j1
cargo test -j1                                    # the 11 host-side unit tests

# 2. the fixtures: 64 MiB zeroed images (fmt, fmt2, fmt-b, fmt-c, fmt-d, fmt-e, fmt-e2: one is
#    formatted, one takes the "not F2FS" refusal, one is formatted through FormatEx at 4096, one is the
#    -x stop test, one is provider-formatted, two collect the cluster-size refusals), a 4 KiB image, a
#    4 MiB image, and a dirty-but-consistent volume made by the project's own writer.  Recreate them on
#    every run: a second Format of fmt.img takes the "overwriting the existing F2FS volume" path instead.
cargo build --features fixtures --bin mkfixture -j1
for f in fmt fmt2 fmt-b fmt-c fmt-d fmt-e fmt-e2; do dd if=/dev/zero of=/var/tmp/fmifs-work/img/$f.img bs=1M count=64; done
dd if=/dev/zero of=/var/tmp/fmifs-work/img/tiny4k.img bs=4096 count=1
dd if=/dev/zero of=/var/tmp/fmifs-work/img/small4m.img bs=1M count=4
cp clean.img /var/tmp/fmifs-work/img/dirty.img && /var/tmp/tgt-fmifs/debug/mkfixture dirty /var/tmp/fmifs-work/img/dirty.img
#    corrupt.img / symlink.img / ckptbody.img / garbage.img: scripts/fsck-differential.sh's recipe, i.e.
#    `f2fsnt corrupt --class=...` on a copy of an mkfs.f2fs+sload.f2fs image

# 3. the host caller
i686-w64-mingw32-gcc -O2 -Wall -Wextra -o /var/tmp/fmifs-work/run/fmifs-host.exe nt-shim/host/fmifs-host.c
cp /var/tmp/tgt-fmifs/i686-pc-windows-gnu/release/uf2fs.dll /var/tmp/fmifs-work/run/

# 4. the matrix (each row prints every callback message)
P="/media/erkinalp/SteamLibrary/steamapps/common/Proton 9.0 (Beta)"
export WINEPREFIX=/var/tmp/pfx-uf2fs
H=/var/tmp/fmifs-work/run/fmifs-host.exe
"$P/files/bin/wine" $H classify
"$P/files/bin/wine" $H format   'Z:\var\tmp\fmifs-work\img\fmt.img'
"$P/files/bin/wine" $H formatex 'Z:\var\tmp\fmifs-work\img\fmt-e.img' 512
"$P/files/bin/wine" $H chkdsk   'Z:\var\tmp\fmifs-work\img\corrupt.img' -v
"$P/files/bin/wine" $H chkdsk   'Z:\var\tmp\fmifs-work\img\corrupt.img' -v -x3
"$P/files/bin/wine" $H pchkdsk  'Z:\var\tmp\fmifs-work\img\corrupt.img' -x3
#    … and the rest of the table: -f, -d, -s, chkdskex, pformat, pchkdsk, and the refusal rows

# 5. the other side: what was written, and whether the refusals wrote anything
/var/tmp/tgt-fmifs/release/f2fsnt check /var/tmp/fmifs-work/img/fmt.img
cp /var/tmp/fmifs-work/img/fmt.img /var/tmp/fmifs-work/fsck-copy.img && fsck.f2fs -f /var/tmp/fmifs-work/fsck-copy.img
#    and the control that makes "[FSCK] fixing SIT types" interpretable: the same command on an
#    mkfs.f2fs image prints the same line
```
