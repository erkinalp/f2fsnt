# `uf2fs.dll` for ReactOS 0.4.16: the renamed provider and its three shims

Copy **all four DLLs in this directory** into `system32/` on the medium:

| file | what it is |
| --- | --- |
| `uf2fs.dll` | the fmifs provider — the same binary as `../uf2fs.dll`, with four import descriptors renamed so nothing it imports is a DLL the 0.4.16 image lacks |
| `k32f2fs.dll` | the `KERNEL32` stand-in: 109 forwarders to `KERNEL32` plus implementations of the 13 NT 6 entry points the provider imports (`CompareStringOrdinal`, `CreateSymbolicLinkW`, `CreateWaitableTimerExW`, `DeleteProcThreadAttributeList`, `GetFileInformationByHandleEx`, `GetFinalPathNameByHandleW`, `GetSystemTimePreciseAsFileTime`, `InitOnceBeginInitialize`, `InitOnceComplete`, `InitializeProcThreadAttributeList`, `IsThreadAFiber`, `SetFileInformationByHandle`, `UpdateProcThreadAttribute`) |
| `wf2fs.dll` | the `WS2_32` stand-in: 25 forwarders to `WS2_32` plus `GetHostNameW`, which NT 5.2 only has in its ANSI form |
| `f2fsshim.dll` | `WaitOnAddress` / `WakeByAddressSingle` / `WakeByAddressAll` over an address-keyed table of manual-reset events (with the documented compare-and-return semantics), and `ProcessPrng` over advapi32's `SystemFunction036` |

## Why this directory exists (measured)

The plain provider in `../uf2fs.dll` imports NT 6 APIs that ReactOS 0.4.16 does not export, and the loader
refuses the image before any of the provider's code runs:

```
(ntdll/ldr/ldrpe.c:1034) Failed to snap kernel32.dll!CompareStringOrdinal for uf2fs.dll
```

and the installer shows an **"Entry Point Not Found"** MessageBox.  The imports that cause it are
`kernel32.dll!CompareStringOrdinal` (and twelve more NT 6 entry points), `ws2_32.dll!GetHostNameW`,
`api-ms-win-core-synch-l1-2-0.dll` (the wait/wake pair) and `bcryptprimitives.dll!ProcessPrng`.  ReactOS
0.4.16 does ship `kernel32_vista.dll` for the ordinal comparison, but an import names `kernel32` explicitly,
so nothing can redirect it after the fact — and placing a DLL *at* an `api-ms-win-core-*` name does not work
either, because ReactOS resolves those names through its apiset schema.

What does work, and is what the measurement medium used, is to rename the **imports** to DLLs the medium
carries.  That is all the renamed `uf2fs.dll` is: the same binary, with five import descriptors' name strings
rewritten in place (`kernel32.dll` and `KERNEL32.dll` both name the KERNEL32 shim).

## How these files were produced

```sh
# the provider, built for NT 6+ (the nt-shim workspace)
cargo build --target i686-pc-windows-gnu --release

# rewrite the four names in the copy that ships here; every replacement must be equal or shorter than the
# name it replaces, because a PE import name is a NUL-terminated string in place and a longer one would
# shift the rest of .idata (that is how an earlier rename tool emptied five descriptors)
python3 scripts/phase-e/pe-rename-imports.py uf2fs.dll

# the shims
i686-w64-mingw32-gcc -shared -O2 -o k32f2fs.dll  scripts/phase-e/k32f2fs.c  scripts/phase-e/k32f2fs.def
i686-w64-mingw32-gcc -shared -O2 -o wf2fs.dll    scripts/phase-e/ws2f2fs.c scripts/phase-e/ws2f2fs.def -lws2_32
i686-w64-mingw32-gcc -shared -O2 -o f2fsshim.dll scripts/phase-e/f2fsshim.c scripts/phase-e/f2fsshim.def
```

(`wf2fs.dll` is built from `ws2f2fs.c`/`.def`; the file is named `wf2fs.dll` because the replacement for
`ws2_32.dll` has to be no longer than ten bytes.  Its internal export name still reads `ws2f2fs.dll` from the
`.def`; the loader resolves by the file name in the import descriptor, not by that string.)

`scripts/pe-check-provider.py` is the check the release runs over the result: the renamed provider must import
none of `kernel32.dll`, `ws2_32.dll`, `bcryptprimitives.dll` or `api-ms-win-core-*`, and every function it
imports from a shim must be exported by that shim.

## If you are not on ReactOS 0.4.16

Use the plain `../uf2fs.dll`.  It is the NT 6+ build and does **not** depend on these shims; do not copy this
directory's `uf2fs.dll` onto a system that can resolve the real imports, and do not mix the two variants.

## Limits

* These shims are the mechanism the measurement medium used (`docs/vm-evidence.md`, "the provider now LOADS
  and RUNS on the image"), not a general portability layer.  They exist for one image's missing exports.
* `ProcessPrng` forwards to advapi32's `SystemFunction036` and falls back to a PRNG when that is unavailable.
  That is enough to seed a hash map; it is not claimed to be a CSPRNG.
* `GetHostNameW` converts the ANSI host name, because the image has no wide form to call.
* The shims forward everything else to `KERNEL32` / `WS2_32`; a name missing from those forwarder lists would
  fail at the first call, which is why the release parses both import and export tables instead of trusting
  the lists.
