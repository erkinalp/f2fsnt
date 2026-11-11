// SPDX-License-Identifier: GPL-2.0-only
//
// seh-shim.c -- the two probes the METHOD_NEITHER FSCTL path needs, with the exception frame
// written out by hand.
//
// `FSCTL_GET_VOLUME_BITMAP` gives the driver raw caller pointers.  The safe sequence is
// `ProbeForWrite` / `ProbeForRead` and then the copy; what makes it safe is catching the raise the
// probe performs on a bad address.  This driver has no SEH frame in Rust, and the kernel it runs on
// (LiberNT's ntoskrnl) does not export `MmCopyVirtualMemory`, so the frame is built here, for i386,
// exactly as the ABI describes: link a record into `fs:[0]`, let the handler catch the raise, and
// resume at a recovery label with the stack pointer restored.
//
// On any other architecture the functions answer "unsupported" (2); the caller then refuses the
// control rather than touching the pointer.  That is a capability difference, and it is visible.
#include <stddef.h>

typedef unsigned long DWORD;
typedef unsigned long SIZE_T;

extern void __stdcall ProbeForRead(const void *address, SIZE_T length, DWORD alignment);
extern void __stdcall ProbeForWrite(void *address, SIZE_T length, DWORD alignment);

#if defined(__i386__)

struct f2fs_exrec {
    struct f2fs_exrec *prev;
    void *handler;
    DWORD frame;   /* the record's own address, restored into Esp */
    DWORD recover; /* where the handler resumes */
};

// CONTEXT (i386): Eax 0x9C, Eip 0xB8, Esp 0xC4.  The handler sets all three and resumes, which is
// how a probe failure becomes a return value instead of a bugcheck.
static long __cdecl f2fs_exhandler(void *exception, void *frame, unsigned char *context,
                                  void *dispatcher)
{
    struct f2fs_exrec *rec = (struct f2fs_exrec *)frame;
    (void)exception;
    (void)dispatcher;
    *(DWORD *)(context + 0xB0) = 1;  /* Eax: failure */
    *(DWORD *)(context + 0xB8) = rec->recover;
    *(DWORD *)(context + 0xC4) = rec->frame;
    return 0; /* ExceptionContinueExecution */
}

#define F2FS_ENTER_FRAME(rec)                                                    \
    do {                                                                         \
        __asm__ __volatile__(                                                    \
            "movl %%esp, %%eax\n\t"                                              \
            "subl $16, %%eax\n\t"                                                \
            "movl %%eax, %0\n\t"                                                 \
            "pushl %1\n\t"                                                       \
            "pushl %0\n\t"                                                       \
            "pushl %2\n\t"                                                       \
            "pushl %%fs:0\n\t"                                                   \
            "movl %%esp, %%fs:0\n\t"                                             \
            : "+m"((rec).frame)                                                  \
            : "r"((rec).recover), "r"(f2fs_exhandler)                            \
            : "eax", "memory");                                                  \
    } while (0)

#define F2FS_LEAVE_FRAME()                                                       \
    __asm__ __volatile__("movl (%%esp), %%eax\n\t"                               \
                         "movl %%eax, %%fs:0\n\t"                                \
                         "addl $16, %%esp\n\t"                                   \
                         :                                                       \
                         :                                                       \
                         : "eax", "memory")

long __stdcall f2fs_probe_read(const void *address, SIZE_T length)
{
    struct f2fs_exrec rec;
    rec.recover = (DWORD)(SIZE_T)&&recovered;
    F2FS_ENTER_FRAME(rec);
    ProbeForRead(address, length, 1);
    F2FS_LEAVE_FRAME();
    return 0;
recovered:
    F2FS_LEAVE_FRAME();
    return 1;
}

long __stdcall f2fs_probe_write(void *address, SIZE_T length)
{
    struct f2fs_exrec rec;
    rec.recover = (DWORD)(SIZE_T)&&recovered;
    F2FS_ENTER_FRAME(rec);
    ProbeForWrite(address, length, 1);
    F2FS_LEAVE_FRAME();
    return 0;
recovered:
    F2FS_LEAVE_FRAME();
    return 1;
}

#else

long __stdcall f2fs_probe_read(const void *address, SIZE_T length)
{
    (void)address;
    (void)length;
    return 2;
}

long __stdcall f2fs_probe_write(void *address, SIZE_T length)
{
    (void)address;
    (void)length;
    return 2;
}

#endif
