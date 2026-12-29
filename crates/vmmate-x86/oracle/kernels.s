# Benchmark kernels (x86-64, AT&T syntax, Windows x64 calling convention: rcx, rdx, r8, r9).
# Assembled into the oracle (Rosetta AOT path) and, for the emulator, by clang -arch x86_64.
# Only assembler-local labels (L*, 1:) are branch targets so the extracted bytes need no
# relocation.
    .text

# u64 mvk_intloop(u64 n): xorshift/multiply hash chain, n iterations.
    .globl _mvk_intloop
    .p2align 4
_mvk_intloop:
    movabs $0x9E3779B97F4A7C15, %rax
    mov $1, %edx
1:  mov %rax, %r8
    shl $13, %r8
    xor %r8, %rax
    mov %rax, %r8
    shr $7, %r8
    xor %r8, %rax
    add %rdx, %rax
    imul $31, %rdx, %rdx
    lea 1(%rdx), %rdx
    dec %rcx
    jnz 1b
    ret

# u64 mvk_copy(dst, src, n bytes): 8-byte load/store loop (memcpy-like, no REP MOVS).
    .globl _mvk_copy
    .p2align 4
_mvk_copy:
    xor %eax, %eax
1:  mov (%rdx,%rax), %r9
    mov %r9, (%rcx,%rax)
    add $8, %rax
    cmp %r8, %rax
    jb 1b
    ret

# u64 mvk_sse(dst, a, b, n floats): dst[i] += a[i] * b[i], 4 lanes at a time.
    .globl _mvk_sse
    .p2align 4
_mvk_sse:
    xor %eax, %eax
    shl $2, %r9
1:  movups (%rdx,%rax), %xmm0
    movups (%r8,%rax), %xmm1
    mulps %xmm1, %xmm0
    movups (%rcx,%rax), %xmm2
    addps %xmm2, %xmm0
    movups %xmm0, (%rcx,%rax)
    add $16, %rax
    cmp %r9, %rax
    jb 1b
    ret

# u64 mvk_fib(n): naive recursion (call/ret heavy).
    .globl _mvk_fib
    .p2align 4
_mvk_fib:
Lfib:
    cmp $2, %rcx
    jb 2f
    push %rbx
    push %rsi
    sub $40, %rsp
    mov %rcx, %rbx
    lea -1(%rcx), %rcx
    call Lfib
    mov %rax, %rsi
    lea -2(%rbx), %rcx
    call Lfib
    add %rsi, %rax
    add $40, %rsp
    pop %rsi
    pop %rbx
    ret
2:  mov %rcx, %rax
    ret

# u64 mvk_sieve(buf, n): primes below n (byte sieve; REP STOSB clear).
    .globl _mvk_sieve
    .p2align 4
_mvk_sieve:
    push %rdi
    mov %rcx, %rdi
    mov %rdx, %r8
    mov %rdx, %rcx
    xor %eax, %eax
    rep stosb
    sub %r8, %rdi
    xor %r9d, %r9d
    mov $2, %r10d
1:  cmp %r8, %r10
    jae 4f
    cmpb $0, (%rdi,%r10)
    jne 3f
    inc %r9
    mov %r10, %r11
    imul %r10, %r11
2:  cmp %r8, %r11
    jae 3f
    movb $1, (%rdi,%r11)
    add %r10, %r11
    jmp 2b
3:  inc %r10
    jmp 1b
4:  mov %r9, %rax
    pop %rdi
    ret
