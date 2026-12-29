/* emu_fault_hook_host.dylib: exercises ntdll's emulator fault hook (patches-arm64ec/0005,
 * docs/designs/arm64-wine.md section 8) the way lane B's emulator uses it, from the host side.
 * Injected with DYLD_INSERT_LIBRARIES into Wine's processes; once ntdll.so is loaded it installs
 * a hook through dlsym(RTLD_DEFAULT, "__wine_set_emulator_fault_handler") that
 *   - FIRST stage: counts the signal and declines (return 0);
 *   - UNRESOLVED stage: takes a data abort at the magic address 0xdead0000 (what
 *     emu_fault_hook.exe reads): checks Wine's EXCEPTION_RECORD, sets the load's destination
 *     register to 0x600d and the pc past the load, returns 1.
 * It writes "hook: first N unresolved M" to stderr when the process exits.
 *
 * Build (aarch64-apple-darwin):
 *   clang -arch arm64 -dynamiclib -o emu_fault_hook_host.dylib emu_fault_hook_host.c
 */
#include <dlfcn.h>
#include <mach-o/dyld.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ucontext.h>

#define MAGIC 0xdead0000UL
#define WINE_EMU_FAULT_FIRST      0
#define WINE_EMU_FAULT_UNRESOLVED 1

struct exception_record   /* the leading fields of Windows' EXCEPTION_RECORD (64-bit) */
{
    unsigned int code, flags;
    void *record, *address;
    unsigned int nparams, pad;
    unsigned long info[15];
};

typedef int (*hook_fn)( int, void *, void *, struct exception_record *, unsigned int );
static hook_fn (*set_hook)( hook_fn );
static volatile unsigned long first, unresolved, bad;

static int hook( int sig, void *siginfo, void *ucontext, struct exception_record *rec, unsigned int stage )
{
    ucontext_t *uc = ucontext;
    unsigned int insn, rt;

    if (stage == WINE_EMU_FAULT_FIRST)
    {
        if (rec) bad++;
        first++;
        return 0;
    }
    if (stage != WINE_EMU_FAULT_UNRESOLVED || !rec) { bad++; return 0; }
    if (uc->uc_mcontext->__es.__far != MAGIC) return 0;
    /* Wine's record: STATUS_ACCESS_VIOLATION, read, at the magic address */
    if (rec->code != 0xc0000005 || rec->nparams != 2 || rec->info[0] != 0 || rec->info[1] != MAGIC) bad++;
    insn = *(unsigned int *)uc->uc_mcontext->__ss.__pc;
    if ((insn & 0xbfc00000) != 0xb9400000) { bad++; return 0; }   /* ldr wN/xN, [xM, #imm] */
    rt = insn & 31;
    if (rt < 29) uc->uc_mcontext->__ss.__x[rt] = 0x600d;
    uc->uc_mcontext->__ss.__pc += 4;
    unresolved++;
    return 1;
}

static void report(void)
{
    if (set_hook && (first || unresolved || bad))
        fprintf( stderr, "hook: first %lu unresolved %lu bad %lu\n", first, unresolved, bad );
}

static void added( const struct mach_header *mh, intptr_t slide )
{
    Dl_info info;
    if (set_hook || !dladdr( mh, &info ) || !info.dli_fname) return;
    if (!strstr( info.dli_fname, "/ntdll.so" )) return;
    if (!(set_hook = (hook_fn (*)( hook_fn ))dlsym( RTLD_DEFAULT, "__wine_set_emulator_fault_handler" ))) return;
    set_hook( hook );
}

__attribute__((constructor)) static void init(void)
{
    atexit( report );
    _dyld_register_func_for_add_image( added );
}
