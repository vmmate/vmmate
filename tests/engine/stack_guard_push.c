/* stack_guard_push [offset]: a function prologue whose pushes run into a stack guard page.
 *
 * Builds the stack a Cygwin/MSYS2 fork child runs on (dcrt0.cc alloc_stack + dll_crt0_1): a
 * PAGE_NOACCESS reservation, the top committed read/write, a 2-page PAGE_GUARD region right
 * below it, and the TEB's StackBase/StackLimit/DeallocationStack pointing at it. Then it switches
 * rsp to StackLimit + offset and runs RtlCreateHeap's prologue (8 pushes + sub), so one push in
 * the middle of the sequence hits the guard page.
 *
 * Windows (and Wine on x86 hosts): the guard fault grows the stack, exit 0.
 * Under Rosetta 2 the pushes are translated as one fused group; a synchronous fault inside the
 * group makes Rosetta print "rosetta error: unexpectedly need to EmulateForward on a synchronous
 * exception" and the thread hangs forever (no signal reaches Wine). This is the MSYS2 fork-child
 * freeze. offset 0x10 / 0x28 hang, 0x8 / 0x40 pass (the fault is at a group boundary).
 */
#include <windows.h>
#include <stdio.h>
#include <stdlib.h>

char *probe_new_rsp;
void *probe_saved_rsp;

extern void probe_run_prologue(void);
__asm__(
    ".globl probe_run_prologue\n"
    "probe_run_prologue:\n"
    "  push %rbx\n push %rbp\n push %rsi\n push %rdi\n push %r12\n push %r13\n push %r14\n push %r15\n"
    "  mov %rsp, probe_saved_rsp(%rip)\n"
    "  mov probe_new_rsp(%rip), %rsp\n"
    /* RtlCreateHeap's prologue (Wine ntdll), the instruction group seen in the frozen child */
    "  push %r15\n push %r14\n push %r13\n push %r12\n push %rbp\n push %rdi\n push %rsi\n push %rbx\n"
    "  sub $0x98, %rsp\n movq $1, 0(%rsp)\n add $0x98, %rsp\n"
    "  pop %rbx\n pop %rsi\n pop %rdi\n pop %rbp\n pop %r12\n pop %r13\n pop %r14\n pop %r15\n"
    "  mov probe_saved_rsp(%rip), %rsp\n"
    "  pop %r15\n pop %r14\n pop %r13\n pop %r12\n pop %rdi\n pop %rsi\n pop %rbp\n pop %rbx\n"
    "  ret\n");

int main(int argc, char **argv)
{
    int off = argc > 1 ? strtol(argv[1], NULL, 0) : 0x28;
    SIZE_T size = 0x200000, commit = 0x7000;
    char *base = VirtualAlloc(NULL, size, MEM_RESERVE, PAGE_NOACCESS);
    char *top = base + size, *limit = top - commit;
    NT_TIB *tib = (NT_TIB *)NtCurrentTeb();
    void **dealloc = (void **)((char *)NtCurrentTeb() + 0x1478);   /* TEB.DeallocationStack */
    void *old_base = tib->StackBase, *old_limit = tib->StackLimit, *old_dealloc = *dealloc, *new_limit;
    MEMORY_BASIC_INFORMATION mbi;

    if (!base || !VirtualAlloc(limit, commit, MEM_COMMIT, PAGE_READWRITE) ||
        !VirtualAlloc(limit - 0x2000, 0x2000, MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD))
    {
        printf("setup failed %lu\n", GetLastError());
        return 2;
    }
    printf("stack %p-%p limit %p rsp %p\n", base, top, limit, limit + off);
    fflush(stdout);

    probe_new_rsp = limit + off;
    tib->StackBase = top; tib->StackLimit = limit; *dealloc = base;
    probe_run_prologue();
    new_limit = tib->StackLimit;
    tib->StackBase = old_base; tib->StackLimit = old_limit; *dealloc = old_dealloc;

    VirtualQuery(limit - 0x1000, &mbi, sizeof(mbi));
    printf("ok StackLimit %p -> %p, page below: prot %lx\n", limit, new_limit, mbi.Protect);
    return (new_limit < (void *)limit && mbi.Protect == PAGE_READWRITE) ? 0 : 1;
}
