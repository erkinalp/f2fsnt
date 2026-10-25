; SPDX-License-Identifier: GPL-2.0-only
;
; Setup half of a bzImage-protocol probe payload (the only part the loader *executes*).
;
; FreeLoader's BootType=Linux reads a whole file: the first 512 bytes are the boot sector (it
; checks 0xAA55 at 0x1FE, reads SetupSectors from 0x1F1), the next 512*SetupSectors bytes are
; the setup, and everything after that is the "kernel" image, which is read at
; 0x100000 (`Code32Start`, when LoadFlags has LOAD_HIGH) and relocated there.  It then enters
; *this* code in real mode at 0x9020:0000 with DS/ES/FS/GS = 0x9000 and SS:SP = 0x9000:0x9000
; (linux.S: `push 0000; push 9020; ...`).
;
; Two things are asserted from here, and neither can be faked by loader progress output:
;
;   E2E:F2FS:PAYLOAD:ALIVE            control arrived in a payload that came off partition 2
;   E2E:F2FS:PAYLOAD:CHECKSUM:OK      the >11.56 MiB image arrived byte-perfect
;
; The checksum is why this exists rather than a one-instruction stub: "the marker ran" would
; still pass if the reader returned the right bytes for the first cluster and garbage for the
; rest.  Unreal mode (a flat 4 GiB data descriptor kept in FS across the return to real mode)
; is the cheapest way to read above 1 MiB from 16-bit code.
;
; Build: see linux-probe.py, which supplies the two macros and assembles this with nasm.

%ifndef PROBE_KERNEL_SIZE
%error "PROBE_KERNEL_SIZE must be defined (bytes of kernel image to checksum)"
%endif
%ifndef PROBE_EXPECTED_SUM
%error "PROBE_EXPECTED_SUM must be defined (32-bit sum the host computed)"
%endif

    BITS 16
    ORG 0                       ; copied to 0x90200 and entered at 0x9020:0000

    jmp     short setup_start   ; offset 0..1: the header's JumpInstruction
    times   0x30 - ($ - $$) db 0
    ; Linux header fields at 0x02..0x2F are written by linux-probe.py (HdrS, Version,
    ; LoadFlags, Code32Start, ...).  Code must therefore start at exactly 0x30.

setup_start:
    cli
    cld                         ; FreeLoader enters the payload with DF *set* (its own string
                                ; ops run backwards); without this, `lodsb` walks the marker
                                ; string backwards one byte at a time and prints garbage.
    mov     ax, 0x9000          ; our own stack segment, as the loader left it
    mov     ss, ax
    mov     sp, 0x9000
    mov     ax, 0x9020          ; DS = the segment this code lives in, so that
    mov     ds, ax              ; [label] and lgdt [gdt_desc] mean 0x90200+offset
    xor     ax, ax
    mov     es, ax
    ; Interrupts stay DISABLED.  The loader hands control back in real mode without
    ; guaranteeing that the BIOS interrupt vectors are installed (it installs its own 16-bit
    ; handlers for its int386 machinery), so the first timer tick after an `sti` can jump into
    ; a handler that is no longer valid -- a triple fault with nothing on the serial port.

    mov     si, msg_alive
    call    puts

    ; --- unreal mode: load FS with a flat 4 GiB data descriptor, return to real mode ------
    lgdt    [gdt_desc]
    mov     eax, cr0
    or      al, 1
    mov     cr0, eax            ; protected mode, CS cache still the real-mode descriptor
    mov     bx, 0x08            ; selector for gdt_flat (index 1); 0x10 would be past the GDT
    mov     fs, bx
    mov     eax, cr0
    and     al, 0xFE
    mov     cr0, eax            ; back to real mode; FS keeps its 4 GiB limit

    ; --- checksum the loaded image, dword at a time, in place --------------------------------
    ; Each dword is folded with its own address before being added, so the sum is sensitive to
    ; data landing at the *wrong* offset.  A plain additive sum is not: swapping two whole
    ; blocks leaves it unchanged, which is exactly the failure this must detect (a reader that
    ; maps indirect-level blocks to the wrong place).
    mov     esi, 0x100000
    mov     ecx, PROBE_KERNEL_SIZE / 4
    xor     ebx, ebx
.sum:
    mov     eax, [fs:esi]       ; 16-bit mode + fs override + 32-bit address: reads above 1 MiB
    xor     eax, esi
    add     ebx, eax
    add     esi, 4
    dec     ecx
    jnz     .sum

    mov     eax, ebx
    cmp     eax, PROBE_EXPECTED_SUM
    jne     .bad

    mov     si, msg_ok
    call    puts
    mov     eax, ebx
    call    puthex32
    jmp     .halt

.bad:
    mov     si, msg_bad
    call    puts
    mov     eax, ebx
    call    puthex32
    mov     si, msg_want
    call    puts
    mov     eax, PROBE_EXPECTED_SUM
    call    puthex32

.halt:
    mov     si, crlf
    call    puts
.done:
    hlt
    jmp     .done

; ---------------------------------------------------------------------------------------
; output: COM1, 115200 8N1.  QEMU's 16550 accepts the writes immediately.
; ---------------------------------------------------------------------------------------
puts:
    lodsb
    test    al, al
    jz      .p_done
    mov     dx, 0x3F8
    out     dx, al
    jmp     puts
.p_done:
    ret

; EAX printed as 8 lowercase hex digits
puthex32:
    push    eax
    push    ecx
    mov     ecx, 8
.next:
    rol     eax, 4
    mov     dx, ax
    and     dl, 0x0F
    add     dl, '0'
    cmp     dl, '9'
    jbe     .out
    add     dl, 'a' - '9' - 1
.out:
    push    eax
    mov     al, dl
    mov     dx, 0x3F8
    out     dx, al
    pop     eax
    dec     ecx
    jnz     .next
    pop     ecx
    pop     eax
    ret

; ---------------------------------------------------------------------------------------
; data (addresses are 0x90200 + label because DS = 0x9020)
; ---------------------------------------------------------------------------------------
msg_alive: db "E2E:F2FS:PAYLOAD:ALIVE", 13, 10, 0
msg_ok:    db "E2E:F2FS:PAYLOAD:CHECKSUM:OK sum=0x", 0
msg_bad:   db "E2E:F2FS:PAYLOAD:CHECKSUM:FAIL sum=0x", 0
msg_want:  db " want=0x", 0
crlf:      db 13, 10, 0

    align 8
gdt_start:
    dq 0x0000000000000000       ; null
gdt_flat:
    dw 0xFFFF, 0x0000           ; base 0, limit 0xFFFFF, G=1, D/B=1: 4 GiB flat data
    db 0x00, 0x92, 0xCF, 0x00
gdt_end:
gdt_desc:
    dw gdt_end - gdt_start - 1
    dd 0x90200 + gdt_start      ; lgdt wants the LINEAR address in real mode
