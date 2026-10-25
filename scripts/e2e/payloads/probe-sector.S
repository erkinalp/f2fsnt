; SPDX-License-Identifier: GPL-2.0-only
;
; A 512-byte real-mode "boot sector file" payload for the E2E boot harness.
;
; FreeLoader loads this with BootType=BootSector + BootSectorFile=: it opens the file
; *on the partition named by BootPath*, reads exactly 512 bytes to 0000:7C00, checks for
; the 0xAA55 signature, returns to real mode and jumps to 7C00 with DL = BIOS drive
; number.  So this file's only job is to announce, on COM1, that control reached a file
; that lived on the second partition.  That is the assertion the harness makes, and it
; cannot be produced by the loader printing its own progress: the marker exists only
; inside the payload.
;
; Deliberately freestanding: no BIOS interrupts, no assumptions about the stack, no
; return.  It drives the UART itself so the marker appears even if the loader left the
; BIOS data area in an unusual state.
;
; Build: nasm -f bin -o probe-sector.bin probe-sector.S

    BITS 16
    ORG 0x7C00

start:
    cli
    xor     ax, ax
    mov     ds, ax
    mov     es, ax
    mov     ss, ax
    mov     sp, 0x7C00
    sti
    mov     [boot_dl], dl        ; save it: DX is reused for the UART below

    ; 115200 8N1 on COM1; QEMU's 16550 accepts the writes immediately.
    mov     dx, 0x3FB
    mov     al, 0x80            ; DLAB on
    out     dx, al
    mov     dx, 0x3F8
    mov     al, 1               ; divisor 1 -> 115200
    out     dx, al
    mov     dx, 0x3F9
    xor     al, al
    out     dx, al
    mov     dx, 0x3FB
    mov     al, 0x03            ; 8N1, DLAB off
    out     dx, al

    mov     si, msg_prefix
    call    puts
    mov     al, [boot_dl]        ; BIOS drive number the loader booted from
    call    puthex8
    mov     si, msg_suffix
    call    puts

hang:
    hlt
    jmp     hang

; SI = ASCIZ string
puts:
    lodsb
    test    al, al
    jz      .done
    mov     dx, 0x3F8
    out     dx, al
    jmp     puts
.done:
    ret

; AL = byte, printed as two lowercase hex digits
puthex8:
    push    ax
    mov     cl, al
    shr     al, 4
    call    .nibble
    mov     al, cl
    and     al, 0x0F
    call    .nibble
    pop     ax
    ret
.nibble:
    cmp     al, 10
    jb      .digit
    add     al, 'a' - 10
    jmp     .out
.digit:
    add     al, '0'
.out:
    mov     dx, 0x3F8
    out     dx, al
    ret

boot_dl:    db 0
msg_prefix: db "E2E:PAYLOAD:ALIVE dl=0x", 0
msg_suffix: db 13, 10, "E2E:PAYLOAD:END", 13, 10, 0

    times 510 - ($ - $$) db 0
    dw 0xAA55
