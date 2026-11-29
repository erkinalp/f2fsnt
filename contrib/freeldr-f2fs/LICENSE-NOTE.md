# License of the boot-stage reader

`f2fs_boot.c`, `f2fs_boot.h` and `host_main.c` are `GPL-2.0-or-later`.  They were `GPL-2.0-only` until
2026-11-29; the "or later" was added so the same code can be carried into the LiberNT boot loader
(`bootloader/`, GPL-3.0-or-later) — a bare GPL-2.0-only file cannot be combined with GPLv3 code, while
`GPL-2.0-or-later` permits it.  The rest of this project, and the rest of this directory (the FreeLoader
glue patch, the image builders and the relocation-model scripts), stays under the project's GPL-2.0-only.

The port is a derived work: `bootloader/lib/f2fs.c` in LiberNT is distributed under GPL-3.0-or-later, which
the "or later" clause above allows.
