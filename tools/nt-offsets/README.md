# Measuring the NT structures

`off.c` is compiled by mingw-w64 for a target, and `measure.py` reads the `sizeof`/`offsetof`
constants the compiler emits into the generated assembly.  Run it like this:

```sh
for arch in i686 x86_64; do
  $arch-w64-mingw32-gcc -S -O0 -o off-$arch.s off.c \
      -I/usr/share/mingw-w64/include/ddk -I/usr/share/mingw-w64/include \
      -I/usr/$arch-w64-mingw32/include
done
./measure.py off-x86_64.s off-i686.s
```

The numbers it prints are what `crates/f2fs-nt/src/irp.rs` holds, selected by `target_pointer_width`.
Nothing in that file is remembered: `Tail.Overlay.CurrentStackLocation` moved from 184 on x86-64 to
the 32-bit value on i386, and `IRP`'s size with it, because a pointer is four bytes rather than
eight.  `STATUS_WRONG_VOLUME` is `0xC0000012` -- not the `0xC0000014` that looked right --
`FILE_DEVICE_DISK` is 7, and the create parameters' two `USHORT`s are two bytes apart rather than
four.  Each of those was a measurement this tool made, and each of them was wrong in a first draft.
