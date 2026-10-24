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

1. **`pkill -f qemu-system-i386` kills the job that launched QEMU**, because the job's own command line
   contains the pattern.  Use `pkill -x`, or the process name will match the shell that started it.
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

## The remaining step

The batch never reached `sc start f2fs` — it failed on its first command (trap 3) and then blocked
inside the probe (trap 5).  So the driver has **not** yet been loaded by ReactOS.  Next: boot with the
CRLF installer, run `reg` and `sc` interactively first to confirm the service is created, and keep
`f2test.exe` for last.
