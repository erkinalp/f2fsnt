# `uf2fs.dll` — the NT-side entry points

`fmifs.dll` loads a filesystem provider by name and decides what it is from its exports: `FormatEx` makes it a
formatter, `ChkdskEx` a checker, and `format`, `chkdsk` and Disk Management all reach the filesystem through
that one DLL.

This crate exists to be those exports and **deliberately contains no checking logic**.  A second implementation
of the checker would be a second thing to be wrong; there is exactly one, in `f2fs-core`, and the CLI and this
shim both call it (`f2fs_cli::check`).

## Why this is a separate workspace

The main workspace carries kernel link flags for `i686-pc-windows-gnu` -- `--entry,DriverEntry`, `-nostdlib`,
`-lntoskrnl` -- because `f2fs-nt` is a driver, and cargo has no per-package `rustflags`.  Anything built for that
target from there inherits them, which is what made the first attempt fail with `undefined reference to atexit`.
A user-mode DLL needs the opposite of every one of those flags, so it gets its own workspace with a path
dependency on the crates it reuses.

## What is verified, and what is not

**Verified:** a mingw DLL builds and **runs** here.  A toy `toy.dll` exporting `F2fsProbe()` was loaded by a
host `.exe` under **Proton 9.0 (Beta)** and returned 42.  So the toolchain and the runtime for a native DLL both
exist -- the earlier conclusion that there was no Wine was wrong, because it only checked for `wine` in `PATH`
and missed the Proton runtimes under `~/.dsh/wine` and the Steam library.

**Not verified, and the current blocker:** this crate does not **link**.  `i686-w64-mingw32-ld` reports
`undefined reference to atexit` from `std`'s `thread_local` guard.  `libmsvcrt.a` does define `atexit` (seven
times), and `libstd` does not itself reference it, so this is a link-resolution problem in the `windows-gnu`
`std` path rather than a missing symbol -- the kind of thing that is usually link order or `--as-needed`, and
that wants a proper look rather than another guess.

Nothing is claimed about the fmifs callback protocol either: the real `FormatEx`/`ChkdskEx` take a
`PFMIFSCALLBACK` and a message/format/callback triple, and translating progress and errors through it is not
written.  The exported names here are this crate's own and prefixed for that reason -- a DLL exporting
`FormatEx` without honouring its contract would be worse than one exporting nothing, because `fmifs.dll` would
believe it.
