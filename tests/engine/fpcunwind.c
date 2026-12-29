/* fpcunwind: a Free Pascal style local unwind (lane ecunwind). x64 only.
 *
 * Free Pascal's x64 try/finally and Exit-from-try call fpc_local_unwind(frame, target), which keeps a
 * CONTEXT for RtlUnwindEx at rsp+0x30 in a 0x4a8-byte frame: the 0x4d0-byte CONTEXT runs 0x50 bytes
 * past its own frame into its caller's (the target frame's locals, saved rbp and return address).
 * Windows (and x86_64 Wine) only write back what the unwind changes, so those bytes survive. ARM64EC
 * ntdll rebuilt the x64 context from the ARM64 one with a memset per EC frame and copied all of it
 * back: the target frame read 0 for its saved rbp and return address (PeaZip 11.4, exit 1).
 *
 * target_fn reproduces the frame shapes byte for byte (PeaZip 0x10028f9f0 and 0x100019500): it fills
 * its frame with patterns, local-unwinds to its own label with ReturnValue 0x5a5a, and checks there
 * that the frame, rbx, the saved rbp and the return address are intact. Its unwind handler must see
 * the target unwind once. Prints "fpcunwind: OK" and exits 0; exit 1 lists what was wrong.
 * Second case: an intermediate frame mid_fn sits between target2_fn and local_unwind, so the
 * CONTEXT's last 0x30 bytes are target2_fn's locals; mid_fn's unwind handler writes a marker into one of
 * them while RtlUnwindEx runs. Windows copies only the unwound registers back to the caller's CONTEXT, so
 * the marker survives; a whole-context copy-back after mid_fn's frame puts back the bytes RtlUnwindEx saw
 * before the handler ran (ARM64EC ntdll before patches-arm64ec 0028).
 * Built by scripts/engine-probes.py: fpcunwind.exe (x86_64 engines), fpcunwindx64.exe (ARM64EC). */
#include <windows.h>
#include <stdio.h>

unsigned long long g_retval, g_saved_rbp, g_saved_ret, g_saved_rbx, g_bad;
static int handler_calls, handler_target;
static ULONG64 handler_frame;

EXCEPTION_DISPOSITION target_handler(EXCEPTION_RECORD *rec, void *frame, CONTEXT *ctx, void *dispatch)
{
    (void)ctx; (void)dispatch;
    handler_calls++;
    handler_frame = (ULONG64)frame;
    if (rec->ExceptionFlags & EXCEPTION_TARGET_UNWIND) handler_target++;
    return ExceptionContinueSearch;
}

unsigned long long target_fn(void);
unsigned long long target2_fn(void);

#define MARK 0x6d61726b6d61726bull
unsigned long long g2_retval, g2_saved_rbp, g2_saved_ret, g2_bad;
unsigned long long *g2_mark_addr;
static int mid_calls, mid_target;

EXCEPTION_DISPOSITION mid_handler(EXCEPTION_RECORD *rec, void *frame, CONTEXT *ctx, void *dispatch)
{
    (void)frame; (void)ctx; (void)dispatch;
    mid_calls++;
    if (rec->ExceptionFlags & EXCEPTION_TARGET_UNWIND) mid_target++;
    else if (g2_mark_addr) *g2_mark_addr = MARK;  /* a live local of target2_fn inside the CONTEXT */
    return ExceptionContinueSearch;
}

/* g_bad bits: 1 local [rbp-8], 2 other locals, 4 rbx/[rbp-0x20], 8 saved rbp, 16 return address,
 * 32 not unwound (RtlUnwindEx returned). The frame is repaired from the globals before returning. */
__asm__(
    ".text\n"
    ".globl local_unwind\n"
    ".def local_unwind; .scl 2; .type 32; .endef\n"
    ".seh_proc local_unwind\n"
    "local_unwind:\n"
    "    leaq -0x4a8(%rsp), %rsp\n"
    "    .seh_stackalloc 0x4a8\n"
    "    .seh_endprologue\n"
    "    movq %rcx, %rax\n"
    "    movq $0, 0x28(%rsp)\n"          /* HistoryTable */
    "    leaq 0x30(%rsp), %rcx\n"
    "    movq %rcx, 0x20(%rsp)\n"        /* ContextRecord: rsp+0x30 .. rsp+0x500, frame ends at rsp+0x4b0 */
    "    movq %rax, %rcx\n"              /* TargetFrame */
    "    movl $0x5a5a, %r9d\n"           /* ReturnValue */
    "    xorl %r8d, %r8d\n"              /* ExceptionRecord */
    "    call RtlUnwindEx\n"
    "    nop\n"
    "    leaq 0x4a8(%rsp), %rsp\n"
    "    ret\n"
    ".seh_endproc\n"

    ".globl target_fn\n"
    ".def target_fn; .scl 2; .type 32; .endef\n"
    ".seh_proc target_fn\n"
    "target_fn:\n"
    "    pushq %rbp\n"
    "    .seh_pushreg %rbp\n"
    "    movq %rsp, %rbp\n"
    "    leaq -0x40(%rsp), %rsp\n"
    "    .seh_stackalloc 0x40\n"
    "    movq %rbx, 0x20(%rsp)\n"
    "    .seh_savereg %rbx, 0x20\n"
    "    .seh_handler target_handler, @unwind\n"
    "    .seh_endprologue\n"
    "    movq %rbx, g_saved_rbx(%rip)\n"
    "    movabsq $0x0123456789abcdef, %rbx\n"  /* live in rbx across the unwind */
    "    movq (%rbp), %rax\n"
    "    movq %rax, g_saved_rbp(%rip)\n"
    "    movq 8(%rbp), %rax\n"
    "    movq %rax, g_saved_ret(%rip)\n"
    "    movabsq $0x1122334455667788, %rax\n"
    "    movq %rax, -8(%rbp)\n"
    "    movq %rax, -0x10(%rbp)\n"
    "    movq %rax, -0x18(%rbp)\n"
    "    movq %rax, -0x28(%rbp)\n"
    "    movq %rax, -0x30(%rbp)\n"
    "    movq %rax, -0x38(%rbp)\n"
    "    movq %rax, -0x40(%rbp)\n"
    "    movq %rsp, %rcx\n"
    "    leaq 1f(%rip), %rdx\n"
    "    call local_unwind\n"
    "    orq $32, g_bad(%rip)\n"
    "1:  movq %rax, g_retval(%rip)\n"
    "    movabsq $0x1122334455667788, %rax\n"
    "    cmpq %rax, -8(%rbp)\n"
    "    je 2f\n"
    "    orq $1, g_bad(%rip)\n"
    "2:  cmpq %rax, -0x10(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x18(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x28(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x30(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x38(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x40(%rbp)\n"
    "    je 4f\n"
    "3:  orq $2, g_bad(%rip)\n"
    "4:  movabsq $0x0123456789abcdef, %rax\n"
    "    cmpq %rax, %rbx\n"
    "    jne 41f\n"
    "    movq g_saved_rbx(%rip), %rax\n"   /* the caller's rbx in its save slot */
    "    cmpq %rax, -0x20(%rbp)\n"
    "    je 5f\n"
    "41: orq $4, g_bad(%rip)\n"
    "    movq g_saved_rbx(%rip), %rax\n"
    "    movq %rax, -0x20(%rbp)\n"
    "5:  movq g_saved_rbp(%rip), %rax\n"
    "    cmpq %rax, (%rbp)\n"
    "    je 6f\n"
    "    orq $8, g_bad(%rip)\n"
    "    movq %rax, (%rbp)\n"
    "6:  movq g_saved_ret(%rip), %rax\n"
    "    cmpq %rax, 8(%rbp)\n"
    "    je 7f\n"
    "    orq $16, g_bad(%rip)\n"
    "    movq %rax, 8(%rbp)\n"
    "7:  movq -8(%rbp), %rax\n"
    "    movq -0x20(%rbp), %rbx\n"
    "    leaq 0(%rbp), %rsp\n"
    "    popq %rbp\n"
    "    ret\n"
    ".seh_endproc\n"

    /* mid_fn: 0x18 bytes of frame, so local_unwind's CONTEXT (rsp+0x30 .. +0x500) ends 0x30 bytes into
     * target2_fn's frame: [rbp-0x40] .. [rbp-0x10] of target2_fn */
    ".globl mid_fn\n"
    ".def mid_fn; .scl 2; .type 32; .endef\n"
    ".seh_proc mid_fn\n"
    "mid_fn:\n"
    "    leaq -0x18(%rsp), %rsp\n"
    "    .seh_stackalloc 0x18\n"
    "    .seh_handler mid_handler, @unwind\n"
    "    .seh_endprologue\n"
    "    call local_unwind\n"
    "    nop\n"
    "    leaq 0x18(%rsp), %rsp\n"
    "    ret\n"
    ".seh_endproc\n"

    /* g2_bad bits: 1 marker lost, 2 other locals, 8 saved rbp, 16 return address, 32 not unwound */
    ".globl target2_fn\n"
    ".def target2_fn; .scl 2; .type 32; .endef\n"
    ".seh_proc target2_fn\n"
    "target2_fn:\n"
    "    pushq %rbp\n"
    "    .seh_pushreg %rbp\n"
    "    movq %rsp, %rbp\n"
    "    leaq -0x40(%rsp), %rsp\n"
    "    .seh_stackalloc 0x40\n"
    "    .seh_endprologue\n"
    "    movq (%rbp), %rax\n"
    "    movq %rax, g2_saved_rbp(%rip)\n"
    "    movq 8(%rbp), %rax\n"
    "    movq %rax, g2_saved_ret(%rip)\n"
    "    movabsq $0x1122334455667788, %rax\n"
    "    movq %rax, -8(%rbp)\n"
    "    movq %rax, -0x10(%rbp)\n"
    "    movq %rax, -0x18(%rbp)\n"   /* the handler's marker goes here (CONTEXT offset 0x4c8) */
    "    leaq -0x18(%rbp), %rcx\n"
    "    movq %rcx, g2_mark_addr(%rip)\n"
    "    movq %rsp, %rcx\n"
    "    leaq 1f(%rip), %rdx\n"
    "    call mid_fn\n"
    "    orq $32, g2_bad(%rip)\n"
    "1:  movq %rax, g2_retval(%rip)\n"
    "    movabsq $0x6d61726b6d61726b, %rax\n"
    "    cmpq %rax, -0x18(%rbp)\n"
    "    je 2f\n"
    "    orq $1, g2_bad(%rip)\n"
    "2:  movabsq $0x1122334455667788, %rax\n"
    "    cmpq %rax, -8(%rbp)\n"
    "    jne 3f\n"
    "    cmpq %rax, -0x10(%rbp)\n"
    "    je 4f\n"
    "3:  orq $2, g2_bad(%rip)\n"
    "4:  movq g2_saved_rbp(%rip), %rax\n"
    "    cmpq %rax, (%rbp)\n"
    "    je 6f\n"
    "    orq $8, g2_bad(%rip)\n"
    "    movq %rax, (%rbp)\n"
    "6:  movq g2_saved_ret(%rip), %rax\n"
    "    cmpq %rax, 8(%rbp)\n"
    "    je 7f\n"
    "    orq $16, g2_bad(%rip)\n"
    "    movq %rax, 8(%rbp)\n"
    "7:  movq -8(%rbp), %rax\n"
    "    leaq 0(%rbp), %rsp\n"
    "    popq %rbp\n"
    "    ret\n"
    ".seh_endproc\n");

int main(void)
{
    unsigned long long ret, ret2;
    int ok1, ok2;

    setvbuf(stdout, NULL, _IONBF, 0);
    ret = target_fn();
    printf("fpcunwind: local %llx retval %llx bad %llx handler calls %d target %d frame %llx\n",
           ret, g_retval, g_bad, handler_calls, handler_target, (unsigned long long)handler_frame);
    ret2 = target2_fn();
    printf("fpcunwind: handler write: local %llx retval %llx bad %llx mid handler calls %d target %d\n",
           ret2, g2_retval, g2_bad, mid_calls, mid_target);
    ok1 = ret == 0x1122334455667788ull && g_retval == 0x5a5a && !g_bad && handler_calls == 1 && handler_target == 1;
    ok2 = ret2 == 0x1122334455667788ull && g2_retval == 0x5a5a && !g2_bad && mid_calls == 1 && !mid_target;
    /* x86_64 Wine (the Rosetta baselines) copies the whole context back too: the runner takes case 1 there */
    printf("fpcunwind: case 1 %s, case 2 %s\n", ok1 ? "OK" : "FAIL", ok2 ? "OK" : "FAIL");
    if (ok1 && ok2)
    {
        printf("fpcunwind: OK\n");
        return 0;
    }
    printf("fpcunwind: FAIL\n");
    return 1;
}
