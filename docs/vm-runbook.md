# Running the driver in a VM: the recipe and its traps

Everything here was established by doing it, and each trap cost a cycle, so it is written down rather
than remembered.

## What works

ReactOS **0.4.16-i386** boots a **live environment** under QEMU with KVM, reaching a desktop with a
command prompt.  That is the first NT-family system this project has run on, and it is enough to load a
driver and to read a volume.

```sh
# the boot CD (release zip, sha256 e5851510cf5b79ef51a76b8155dd5ef7faca1155f44d0a1d41c35b77ece4ce2a)
unzip -o ReactOS-0.4.16-i386.zip          # -> ReactOS-0.4.16-i386.iso

qemu-system-i386 -enable-kvm -M pc -m 1024 -smp 1 \
  -cdrom ReactOS-0.4.16-i386.iso \
  -hda f2fs.img \
  -drive file=drv.iso,media=cdrom,if=ide,index=3 \
  -boot d -serial file:serial.log -display none \
  -vnc 127.0.0.1:2 -monitor unix:mon.sock,server=on,wait=off -no-reboot
```

The boot CD's own `freeldr.ini` has `DefaultOS=LiveImg` and `TimeOut=3`, so it boots the live
environment by itself.  Then: `ret` on the language dialog, `ret` on "Run ReactOS Live CD", and wait
about 100 s for the desktop.

Its menu also has `LiveImg_Debug`, which sends kernel debug to COM1 — the way to see `DbgPrint` output.
It is the sixth entry after the default, so `meta_l-r`-style driving is not needed: four `Down` presses
and `ret`.

## Driving the guest

`tools/nt-run/f2test.rs` is the in-VM probe.  For the VM itself, screenshots over the QEMU monitor and
`sendkey` for input are enough; `docs`-adjacent helper scripts live in the run directory:

* `screendump <file>` produces a **Netpbm**, whatever the extension says — convert before reading it;
* `sendkey` takes one key name per call, so typing is a script: letters and digits map to themselves,
  and `:` `\` `=` `"` need `shift-semicolon`, `backslash`, `equal`, `shift-apostrophe`.

## Traps, in the order they cost time

1. **Any pattern kill of qemu kills *every* QEMU on the box, including another round's VM.**  Two separate
   problems, and the second one is the dangerous one:
   * `pkill -f qemu-system-i386` also kills the job that launched QEMU, because the job's own command line
     contains the pattern, and `pkill -x` does not solve it (the process name is 17 characters and `pkill -x`
     matches at most 15);
   * anchoring it -- `pkill -9 -f '^qemu-system-i386'` -- fixes that and **does not fix the other**: measured
     2026-10-28, that exact command, run by a round doing its own cleanup, very likely killed a second
     round's VM on another VNC display mid-boot.  The loss masquerades as a guest flake: it dies by signal,
     the serial log stops normally, and there is no panic.
   **Shut down through the QEMU monitor's `quit`, or `kill` the pid you recorded.**  This trap has now been
   wrong twice, in two different ways, both times before anyone measured it.
2. **Remastering the boot CD breaks FreeLoader.**  Replacing `/freeldr.ini` with `xorriso -boot_image any
   replay` produces an ISO that boots to "Error opening freeldr.ini/boot.ini" — its own reader cannot
   find the file in the rebuilt filesystem.  Boot the original CD and use the menu instead.
3. **A batch file must be CRLF.**  An LF-only `.cmd` makes cmd report "Bad command or filename" for
   every line, including commands that work when typed interactively — which is a very misleading way to
   discover a line-ending problem.
4. **The second CD is not `ide1-cd0`.**  With `-cdrom` plus `-drive index=3`, the *boot* CD takes
   `ide1-cd0` and the data CD `ide1-cd1`, so `change ide1-cd0 file.iso` swaps ReactOS out from under the
   running guest.  Ask the monitor with `info block` rather than assuming.
5. **`f2test.exe` can block the console.**  Opening `\\.\PhysicalDriveN` triggers a mount probe, and if
   that never completes the console stops accepting input — the screen looks frozen while the VM is
   perfectly healthy.  Run it last, and from a window you can afford to lose.
6. **`X:` is the read-only live CD**, so a driver cannot be copied there; it loads from the data CD
   (`D:`) by path.  `sc` and `reg` both exist in ReactOS 0.4.16 and `sc` works when typed.
7. **A trap that was real and is now gone: `GetFileAttributes` used to page-fault in a clean boot** -- a
   kernel fault in `IopParseDevice` (`reactos file.c:1274`) on `18564fc`, reproduced from a fresh boot so
   it was not taint.  It **returns on the current driver** (ninth round, `docs/vm-evidence.md`): `0x20`
   for a file, `0x10` for a directory, `NtQueryAttributesFile` giving a fully-written
   `FILE_BASIC_INFORMATION`, and `GetFileAttributesExA` giving the size as well.  Call it.
   The trap is kept because of what it cost: for five rounds every probe **routed around** the call on
   the strength of this line, so a fixed crash stayed on the books as a live one.  The mechanism of the
   old fault was never established, and the suspect -- a garbage IRP `Information` making
   `ReturnLength` huge -- is a shape, not a finding.
8. **The drive letters differ between the live CD and an installed system.**  Live: `X:` is the CD,
   `D:` the data CD.  Installed: `C:` the system, `D:` the F2FS disk, **`E:` the data CD** -- so
   `copy D:\f2fs.sys ...` fails with "volume does not contain a recognized file system", which is the
   driver working correctly, not a broken CD.  Run probes from `E:`.
9. **`dir D:\` used to kill the console, and that is now a regression test rather than a trap.**  ReactOS
   asserted `DirInfo.FullDirInfo->NextEntryOffset == 0` (`kernel32/client/file/find.c:902`) because the
   driver ignored `ReturnSingleEntry`; fixed in `16c8425`/`e709304` and `dir` now lists the volume.  If it
   asserts again, the console can be recovered with `i` (Ignore) and the round still finishes -- but the
   assertion means the directory protocol regressed, so it is worth stopping for.

## Where the load actually stands

The registry keys go in cleanly (`reg: The operation completed successfully`, four times) and
`reg query` then shows `Type=2`, `Start=3`, `ErrorControl=1`, `ImagePath=D:\f2fs.sys` under **both**
`CurrentControlSet` and `ControlSet001`.  The driver still does not load, and the reason is a property of
ReactOS's live environment rather than of the driver:

| call | result |
| --- | --- |
| `sc start f2fs` | `ERROR 1060: the specified service does not exist` |
| `net start f2fs` | `ERROR 1060` |
| `NtLoadDriver(...\CurrentControlSet\Services\f2fs)` | `0xC000003A` STATUS_OBJECT_PATH_NOT_FOUND |
| `NtLoadDriver(...\ControlSet001\Services\f2fs)` | `0xC000003A` |
| **`NtLoadDriver(...\CurrentControlSet\Services\Null)`** | **`0xC000010E` STATUS_IMAGE_ALREADY_LOADED** |

The control is what makes this readable: a service that existed **at boot** resolves through the same
path form and gets as far as reporting the image already loaded, while one added afterwards answers
path-not-found.  So the path form, the privilege (`SeLoadDriverPrivilege` enables) and `NtLoadDriver`
itself are all fine, and the service database the loader consults is the one built at boot.

**The conclusion is that a driver cannot be loaded on demand into ReactOS's live environment.**  The
fix is not a trick: install ReactOS to a disk so the service key exists before boot, or add the driver
to the boot-time set.  That is the next step, and it needs the installer, which is interactive.

`sc` cannot be used even after a correct key, because the SCM shares that boot-time view.

## Two more traps found on the way

10. **Rust `std` does not run on ReactOS 0.4.16.**  A `std` binary dies at startup with *"The procedure
   entry point WaitOnAddress could not be located in api-ms-win-core-synch-l1-2-0.dll"* — ReactOS does
   not implement that Windows-8 synchronisation primitive.  The driver under test is `no_std` and
   unaffected, but every harness has to be **C**, or `no_std` Rust.
11. **Copy images with `dd`, never `cp`, on this host.**  With the root filesystem full, GNU `cp` on its
    f2fs root **reproducibly drops two bytes** from a 255 MB image (`0x10` at offsets 206,290,016 and
    206,293,152 becomes `0x00`, with or without `--sparse=always`); `dd` and a Python copy are faithful.
    A `cp` copy can therefore differ from its source, which shows up as a changing hash on an unchanged
    file, or as a checker complaining about a volume the driver never touched.  Also: `f2fsnt check` is
    read-only, and `fsck.f2fs -f` **rewrites its input when it fixes something** -- on a clean volume it
    changes nothing (measured: boot 1's volume was byte-identical before and after), so a changed hash
    means it found something and an unchanged one does not mean the run did not happen.
12. **A raw-disk `ReadFile` needs a sector-aligned *buffer*, not just an aligned offset.**  Reading 8
   bytes at 1024 out of a stack array failed with `ERROR_INVALID_PARAMETER`; the same read into a
   `__attribute__((aligned(4096)))` buffer returns the F2FS magic `10 20 f5 f2`.  `\\.\PhysicalDrive0`
   opens fine on ReactOS, which is how that was found.

## What has been proved in the VM so far

This list is from the first round, when the progress was "the volume can be read at all".  It is kept
because the order things became true is worth having; the **current** state is `STATUS.md` and the
evidence is `docs/vm-evidence.md`, round by round.

* ReactOS 0.4.16 boots the live environment under QEMU/KVM and runs a command prompt;
* the F2FS disk attached as `ide0-hd0` is readable through `\\.\PhysicalDrive0`, and **its superblock
  at 1024 carries the F2FS magic** — checked by the guest, not by this host;
* no drive letter was assigned to it, which was exactly right at the time: nothing had claimed
the volume yet.  A later round's driver does claim it, and the volume gets a letter.

## Why the live environment cannot load a driver, and what was tried

Beyond the four statuses in the table, the loader's view was probed further:

* `Ext2fs` and `Cdfs` are listed by `sc query type= driver state= inactive` as
  **TYPE 2 FILE_SYSTEM_DRIVER, STOPPED** -- services that exist in the boot database -- and pointing
  `Ext2fs`'s `ImagePath` at `D:\f2fs.sys` and calling `NtLoadDriver(...\Services\Ext2fs)` still
  answers `0xC000003A`.  So it is not "file system drivers are special" and not "the image path is
  unreadable";
* the only key that resolved was `Null`, which was already loaded.

That is consistent with the loader consulting a **list of what is already running** rather than the
registry, which is why an install is the answer and not a trick.

## Installing ReactOS from the live CD

The FreeLoader menu cannot be driven by `sendkey` in practice: it appears about three seconds in with a
three-second countdown, and keys sent while the countdown is at zero are ignored, so the boot always
takes the default (`LiveImg`).  What does work is the live desktop's own installer:

```sh
python3 vm.py type 'X:\setup.exe'      # from a command prompt on the live desktop
```

That opens the Welcome dialog; **Enter there hits Exit and closes it**, so the "Install ReactOS" row has
to be clicked.  The wizard then runs: Install type (default is right) -> basic devices (defaults are
VESA 800x600x32 and XT/AT) -> partition page.

On the partition page, of a 2 GB QEMU disk:

1. select the unpartitioned space, **Create**, accept 2047 MB / FAT / Quick format;
2. the partition appears but its status stays **"New (Unformatted)"**, and **Next stays disabled** --
   which is the wizard telling you the format did not take;
3. select the partition row and use **Format** explicitly, accept the same defaults, and wait.

`vm.py` drives the mouse with `mouse_move <dx> <dy>` and `mouse_button`, which are **relative** -- so
every click is a delta from wherever the pointer happens to be, and the pointer position has to be read
off a screenshot before each one.  That is the awkward part of the whole procedure and the reason the
install is scripted in small steps rather than in one batch.
