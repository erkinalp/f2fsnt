# `uf2fs.dll` — the NT-side entry points

`fmifs.dll` loads a filesystem provider by name and decides what it is from its exports: `FormatEx` makes it a
formatter, `ChkdskEx` a checker, and `format`, `chkdsk` and Disk Management all reach the filesystem through
that one DLL.

This crate exists to be those exports and **deliberately contains no checking logic**.  A second implementation
of the checker would be a second thing to be wrong; there is exactly one, in `f2fs-core`, and the CLI and this
shim both call it (`f2fs_cli::check`).

## Why this is a separate workspace — and why that was not enough

The main workspace carries kernel link flags for `i686-pc-windows-gnu` — `--entry,DriverEntry@8`, `-nostdlib`,
`-lntoskrnl` — because `f2fs-nt` is a driver, and cargo has no per-package `rustflags`.  A user-mode DLL needs
the opposite of every one of those, so it gets its own workspace with a path dependency on the crates it reuses.

A separate workspace is **not sufficient**, and that is the whole of this crate's build story.  Cargo discovers
`.cargo/config.toml` from the current directory **and every ancestor**, so a build started in `nt-shim/` also
reads `../.cargo/config.toml` — the driver's — and inherits its `[target.i686-pc-windows-gnu] rustflags`.  They
cannot be switched off from here, because Cargo **joins** the `rustflags` of every matching `target.<triple>`
entry instead of letting the nearer file replace the further one, and target rustflags are the highest-priority
source (`build.rustflags` is ignored once they exist, and `RUSTFLAGS` is *mutually exclusive* with them rather
than added to them).  Measured, not read: a `rustflags` list added to this workspace's config appeared on the
rustc command line **next to** the driver's, not instead of it.

So the flags are removed one level lower, in the linker invocation, by `link-user-mode.sh`, which
`.cargo/config.toml` selects as the linker.  Read that file for the full account; the rest of this section is
what it established.

## The link failure, and what it actually was

The symptom was `undefined reference to atexit`, reported against `libstd`'s thread-local destructor guard
(`std/sys/thread_local/guard/windows.rs:163`).  The earlier guess in this file was link resolution — order,
`--as-needed`, or the wrong library — and that guess was **wrong in every part**:

| hypothesis | verdict | how it was settled |
| --- | --- | --- |
| `libmsvcrt.a` defines `atexit` (seven times) | **false** | `nm --defined-only /usr/i686-w64-mingw32/lib/libmsvcrt.a` finds no `atexit` at all; it has `__crt_atexit`, `__imp___crt_atexit`, `__register_thread_local_exe_atexit_callback`, and an *undefined* `_atexit` of its own |
| `libstd` does not reference it | **false** | `nm libstd-*.rlib` reports `U _atexit` |
| link order / `--as-needed` | **false** | rustc already passes `-nodefaultlibs` and names every CRT library explicitly (`-lmsvcrt -lmingwex -lmingw32 -lgcc …`), all **after** the rlibs and therefore in the right order; removing `-Wl,--as-needed` from the failing command changed nothing |
| a missing library | **false** | `_atexit` lives in a *startfile*, not in a library: every archive under `/usr/i686-w64-mingw32/lib` was searched and none defines it, while `crt1.o crt1u.o crt2.o crt2u.o dllcrt1.o dllcrt2.o` do |
| the inherited `-nostdlib` | **true** | it implies `-nostartfiles`, which drops the startfile.  A three-line C file that calls `atexit` links normally with no flags, fails with exactly this diagnostic under `-nostdlib`, and links again when the shim removes the flag (restoring `dllcrt2.o`).  Adding `crt2.o` by hand is *not* a fix — it is the executable startfile, and the link then fails on `_imp__Sleep@4`, `__native_startup_lock` and `__native_startup_state` from `crtexe.c`, which is how the DLL startfile was identified as the one that matters.  (ld's PE target prints i386 symbols without the leading underscore, which is why the diagnostic says `atexit` while the symbol is `_atexit` — that decoration is what made the message look like a different problem.) |

The other inherited flags, measured one at a time on a DLL link: `-Wl,--entry,DriverEntry@8` **silently produces
a broken image** — ld only warns `cannot find entry symbol DriverEntry@8; not setting start address` and the DLL
ends up with `AddressOfEntryPoint 0`, i.e. no CRT entry point at all — while `-lntoskrnl` (which does resolve:
mingw ships a `libntoskrnl.a`), `-L.cargo/importlibs-i686` (a directory that does not exist),
`-Wl,--as-needed`, `-Wl,--subsystem,native` and `-Wl,--disable-dynamicbase` are inert in this link.  All seven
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
`lib/rustlib/i686-pc-windows-gnu/lib/self-contained/`.  Both provide `dllcrt2.o` and `_atexit`, and both
produced DLLs that load and return a correct verdict — both were run, on the two fixture sets this session
built, and both said `status=0` for a clean image and `status=1`/`2` for corrupt ones.

## What is verified now

### 1. It links, as a user-mode image

```sh
cd /home/erkinalp/f2fsnt/nt-shim
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/var/tmp/tgt-shim
cargo build --target i686-pc-windows-gnu --release -j1
```

```
   Compiling f2fs-cli v0.1.0 (/home/erkinalp/f2fsnt/crates/f2fs-cli)
   Compiling uf2fs v0.0.0 (/home/erkinalp/f2fsnt/nt-shim)
warning: linker stderr: uf2fs-link: dropped the driver link flags inherited from ../.cargo/config.toml:
  -Wl,--as-needed -nostdlib -Wl,--entry,DriverEntry@8 -Wl,--subsystem,native -Wl,--disable-dynamicbase
  -L.cargo/importlibs-i686 -lntoskrnl
    Finished `release` profile [optimized] target(s) in 5.86s
```

The shim announces what it removed, so an inherited flag cannot disappear silently.  The artifact is
`/var/tmp/tgt-shim/i686-pc-windows-gnu/release/uf2fs.dll` (1,717,028 bytes with this source; the image is not
byte-reproducible across target directories, so no hash is quoted) and `cargo build -v` shows cargo resolving
`linker=/home/erkinalp/f2fsnt/nt-shim/./link-user-mode.sh`: the relative path in the config is resolved against
the workspace root, not against the cwd.

`i686-w64-mingw32-objdump -p uf2fs.dll` says `AddressOfEntryPoint 000011f0` (the CRT's `DllMainCRTStartup`,
not a null entry and not `DriverEntry`), `Subsystem 00000003 (Windows CUI)`, imports `KERNEL32.dll`,
`msvcrt.dll`, `ntdll.dll`, `USERENV.dll`, `WS2_32.dll`, `bcryptprimitives.dll` and
`api-ms-win-core-synch-l1-2-0.dll`, **zero** references to `ntoskrnl`, and exports exactly one symbol:
`f2fs_uf2fs_check`.

### 2. It loads, and returns a real verdict — under wine-9.0

The caller is `host/uf2fs-host.c`, a 72-line mingw program that does what `fmifs.dll` would:
`LoadLibraryA("uf2fs.dll")`, `GetProcAddress(…, "f2fs_uf2fs_check")`, call it with a path from `argv[1]`, print
the three fields.  It contains no format knowledge — if it printed a verdict, the verdict came out of the DLL.

```sh
i686-w64-mingw32-gcc -O2 -Wall -Wextra -o run/uf2fs-host.exe nt-shim/host/uf2fs-host.c   # PE32 i386
cp /var/tmp/tgt-shim/i686-pc-windows-gnu/release/uf2fs.dll run/    # LoadLibraryA finds it beside the .exe
P="/media/erkinalp/SteamLibrary/steamapps/common/Proton 9.0 (Beta)"
export WINEPREFIX=/var/tmp/pfx-uf2fs            # must exist and be owned by you: Wine refuses to
mkdir -p "$WINEPREFIX"                          # create a config dir inside /var/tmp otherwise
"$P/files/bin/wine" --version                   # wine-9.0
"$P/files/bin/wine" run/uf2fs-host.exe 'Z:\var\tmp\shim-work\final2\clean.img'
```

Images come from the project's own recipe (`scripts/fsck-differential.sh`, unmodified): a 64 MiB file,
`mkfs.f2fs -q -f`, then `sload.f2fs -f` of a seed tree holding `child.txt`, an 8192-byte `data.bin` and a
`link` symlink.  Corruptions are applied by the CLI, never by hand:

```sh
CLI=/var/tmp/tgt-shim/release/f2fsnt          # CARGO_TARGET_DIR=/var/tmp/tgt-shim cargo build --release -p f2fs-cli
cp base.img clean.img; cp base.img c-root-inode-links.img
"$CLI" corrupt --class=root-inode-links c-root-inode-links.img
```

`corrupt` has no help text of its own — `f2fsnt corrupt --help` answers `corrupt: --class=<name> is required`
and exits 1 — and its classes are the arms in `crates/f2fs-cli/src/lib.rs`: `sit-valid-map`, `checkpoint-body`,
`root-inode-block`, `root-inode-links`, `dentry-hash`, `symlink-target`, `block-address-past-end`, `truncate`.
Each one measures its own precondition on the image and refuses rather than corrupting the wrong field, which is
why the fixture's shape matters.

The two runs that matter, verbatim:

```
$ "$P/files/bin/wine" run/uf2fs-host.exe 'Z:\var\tmp\shim-work\final2\clean.img'
loaded uf2fs.dll at 7b9e0000
f2fs_uf2fs_check at 7b9e1670, checking Z:\var\tmp\shim-work\final2\clean.img
verdict: status=0 (clean) problems=0
$ echo $?    # 0

$ "$P/files/bin/wine" run/uf2fs-host.exe 'Z:\var\tmp\shim-work\final2\c-root-inode-links.img'
loaded uf2fs.dll at 7b9e0000
f2fs_uf2fs_check at 7b9e1670, checking Z:\var\tmp\shim-work\final2\c-root-inode-links.img
verdict: status=1 (problems found) problems=2
$ echo $?    # 1
```

and the whole set side by side, against the same checks on the Linux side:

| image | `f2fsnt check` (Linux CLI, same `f2fs_cli::check`) | `fsck.f2fs --dry-run` | `uf2fs-host.exe` under wine-9.0 |
| --- | --- | --- | --- |
| `clean.img` | `no problems found`, exit 0 | no `[Fail]` | `status=0 (clean) problems=0`, exit 0 |
| `corrupt --class=root-inode-links` | 2 problems (`inode 3 has no links`; `root: link count is 0, the tree implies 2`), exit 1 | `[Fail]` | `status=1 (problems found) problems=2`, exit 1 |
| `corrupt --class=symlink-target` | 1 problem (`inode 6 claims 3489 inline bytes, but the inline area holds at most 3488`), exit 1 | `[Fail]` | `status=1 (problems found) problems=1`, exit 1 |
| `corrupt --class=checkpoint-body` | errors: `loss-free repair available: SIT total disagrees with the checkpoint after replaying its journal`, exit 1 | `[Fail]` | `status=2 (could not be checked) problems=0`, exit 2 |
| 64 MiB of `/dev/urandom` | errors: `no superblock copy carries the F2FS magic`, exit 1 | — | `status=2 (could not be checked)`, exit 2 |

The `problems` count is the same number the CLI prints, which is the point of routing both through one
implementation: 2, 1 and 0 are three different values produced by the checker, not a constant.  The
`checkpoint-body` row is the one place the DLL is *more* informative than the CLI: the CLI collapses "found
problems" and "could not check this volume at all" into one nonzero exit, while the verdict struct separates
them (1 vs 2).

Falsification, in the sense this repository means it: every row above can fail.  A DLL that always answered 0
would contradict rows 2–4; one that always answered 2 would contradict rows 1–3; one that returned the clean
verdict without reading the file would still pass row 1 and fail the random-image row.  The counts 2, 1, 2 and 0
also rule out `problems` being a constant.

### 3. What the verdict struct is

`#[repr(C)] { status: c_int, problems: u64 }`.  On i386 the C host declares the same 12-byte shape and both
sides pass it back through a hidden pointer; the two sides agree because the verdicts are correct for images the
host never looks at, not because the declarations look alike.  `path` is a `*const u8` NUL-terminated string —
**ASCII**, truncated at 4096 bytes, and not the UTF-16 a real Win32 caller would hand over.  No allocation
crosses the boundary.

## What is not verified

* **Real Windows NT.**  Everything above ran under Wine 9.0's loader and Wine's `kernel32`/`msvcrt`.  A PE32
  image with a CRT entry point loading through Wine is good evidence that the *toolchain* produces a loadable
  DLL, not that `ntdll`'s loader on NT accepts it, and nothing here has touched a Windows kernel.
* **The fmifs protocol.**  Nothing is claimed about it: the real `FormatEx`/`ChkdskEx` take a
  `PFMIFSCALLBACK` and a message/format/callback triple, and translating progress and errors through it is not
  written.  The exported name here is this crate's own and prefixed for that reason — a DLL exporting
  `FormatEx` without honouring its contract would be worse than one exporting nothing, because `fmifs.dll`
  would believe it.  Whether `fmifs.dll` would even look at `uf2fs.dll` is untested.
* **The build must start inside `nt-shim/`.**  Measured: `cargo build --manifest-path nt-shim/Cargo.toml` from
  the repository root does **not** read `nt-shim/.cargo/config.toml`, so the driver's flags come back and the
  link fails with the original error.  The durable fix is to stop applying kernel link flags tree-wide — emit
  them from `crates/f2fs-nt/build.rs` as `cargo::rustc-link-arg`, which is per-package — but that file is
  outside this crate's scope and the workaround lives in `link-user-mode.sh` for that reason.
* **Only `i686-pc-windows-gnu`.**  The `x86_64` target was not built, and nothing here says anything about it:
  it has a different flag list in the main config (`-C link-self-contained=no` is absent there, with a comment
  explaining that the `__main` problem is i386-only) and a different startfile situation.
* **The DLL's own robustness:** non-ASCII and long paths (the boundary takes ASCII and 4096 bytes), UNC and
  `\\?\` paths, raw volume paths (`\\.\X:`) rather than image files, concurrent calls, and the thread-local
  machinery the link now does include — the one `atexit` reference that started all this — are all unexercised.
  The check is stateless and read-only, but that is a reading of the code, not a test.
* **The counts are only as good as the checker.**  A DLL and a CLI agreeing is not agreement with the format:
  `fsck.f2fs --dry-run` is the only oracle here, and it was used for the five images above, not for a corpus.
