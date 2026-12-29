/* SPDX-License-Identifier: LGPL-2.1-or-later
 * Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors
 *
 * This library is free software; you can redistribute it and/or modify it under the terms of the
 * GNU Lesser General Public License as published by the Free Software Foundation; either version
 * 2.1 of the License, or (at your option) any later version. It is distributed in the hope that
 * it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser General Public License
 * (COPYING.LIB in the engine source drop) for more details.
 */
/*
 * xtajit64.dll for VMMate: x86-64 emulation in ARM64EC processes on native arm64 Wine.
 *
 * Written for VMMate (docs/designs/x86-emulator.md section 6). The interface is
 * the one ntdll's ARM64EC support loads (exports listed in xtajit64.spec; shapes from Wine 11's
 * dlls/ntdll/signal_arm64ec.c and Microsoft's ARM64EC ABI documentation).
 * The emulator itself is Rust (crates/vmmate-xtajit -> xtajit64.so over crates/vmmate-x86).
 *
 * Control transfers:
 *   x64 -> EC call   The emulator exits at an EC address reached by CALL/JMP. The function's
 *                    entry thunk (its offset sits in the 4 bytes before the function, low bit set)
 *                    is entered with the x64 registers in the ARM64EC mapping, sp = RSP and
 *                    x9 = target, the x64 return address popped into lr (so sp is 16-byte
 *                    aligned, which macOS enforces at EL0) and x4 = sp (where the thunk reads
 *                    stack arguments; r10 is volatile). The thunk keeps lr and ends in
 *                    RetToEntryThunk.
 *   x64 -> EC return The guest RET popped an EC address (an exit thunk's continuation, which has
 *                    no entry thunk): jump there with the registers mapped. The slot the RET
 *                    popped ([RSP-8] == target) does not tell it from a call: below RSP a call
 *                    can leave the target's address too.
 *   EC -> x64        Exit thunks call ExitToX64 (= __os_arm64x_dispatch_call_no_redirect) with
 *                    x9 = x64 target and lr = the EC continuation, which is pushed as the x64
 *                    return address. DispatchJump (__os_arm64x_dispatch_fptr) is a tail jump.
 *   exceptions       BeginSimulation is entered by KiUserEmulationDispatcher with
 *                    ChpeV2CpuAreaInfo->ContextAmd64 (new thread, NtContinue into x64 code).
 *                    Guest faults are raised with NtRaiseException in the x64 context.
 *
 * All emulator code runs on a per-thread emulator stack (CHPE_V2_CPU_AREA_INFO EmulatorStack*),
 * entered fresh at every transition: no emulator frame is live while native code runs, so x64
 * code and ARM64EC code share the guest stack exactly as on Windows.
 *
 * ARM64EC register mapping (x64 -> arm64): rax x8, rcx x0, rdx x1, rbx x27, rsp sp, rbp x29,
 * rsi x25, rdi x26, r8-r11 x2-x5, r12-r15 x19-x22, xmm0-15 v0-v15.
 */

#include <stdarg.h>

#include "ntstatus.h"
#define WIN32_NO_STATUS
#include "windef.h"
#include "winbase.h"
#include "winnt.h"
#include "winternl.h"
#include "wine/unixlib.h"
#include "xtajit_abi.h"

#define EMU_STACK_SIZE (1024 * 1024)

/* direct entry points into xtajit64.so (see xt_process_params) */
static ULONG_PTR p_run, p_get_context, p_set_context, p_flush, p_unprotect, p_serve, p_trace_pf;
/* X87-CTX (docs/designs/x86-x87-context.md): the x87 environment into a handler's x64 context
 * and back on NtContinue; 0 with VMMATE_X86_X87_CTX=0 */
static ULONG_PTR p_x87_fill, p_x87_load, p_x87_capture;
/* PF_* bits from the emulator's CPUID profile (vmmate_x86::cpuid), and the XSTATE features the
 * OS view reports (3, or 7 with VMMATE_X86_XSTATE=1: engine patch arm64ec xstate-ymm reads them
 * through VmmateXStateFeatures and each thread's YMM upper halves through EmulatorData[2]) */
static ULONGLONG pf_mask, xstate_features = 3;
static BOOL direct_mode;
/* an x64 `ret` (0xc3) in memory the EC bitmap does not mark: the return address given to entry
 * thunks entered with a misaligned x64 stack (native_call, and the JIT's ec_call stub) */
ULONG_PTR x64_ret_stub;

struct xt_thread;

/* Call a unix-library (Apple ABI) function with up to two pointer arguments, bypassing the
 * ARM64EC indirect-call checker (which would treat a non-EC target as x86-64 code). */
static ULONG_PTR __attribute__((naked)) call_unix( ULONG_PTR fn, void *a, void *b )
{
    __asm__( "mov x16, x0\n\t"
             "mov x0, x1\n\t"
             "mov x1, x2\n\t"
             "br x16" );
}

/* switch to the emulator stack and continue in run_loop (never returns) */
void DECLSPEC_NORETURN enter_run_loop( struct xt_thread *t );
/* load the x64 registers from t into the ARM64EC mapping and branch (never return) */
static void DECLSPEC_NORETURN native_call( struct xt_thread *t, ULONG_PTR target, ULONG_PTR thunk );
static void DECLSPEC_NORETURN native_jump( struct xt_thread *t, ULONG_PTR target );

/* The TEB from TSD slot 6 (the slot x86_64 Wine reads as %gs:0x30): x18 is not reliable on macOS,
 * and engines built with -DWINE_ARM64_TEB_TSD for ARM64EC no longer maintain it. */
static inline TEB *current_teb(void)
{
    TEB *teb;
    __asm__( "mrs %0, tpidrro_el0\n\tand %0, %0, #~7\n\tldr %0, [%0, #0x30]" : "=r" (teb) );
    return teb;
}

static inline struct xt_thread *current_thread(void)
{
    return current_teb()->ChpeV2CpuAreaInfo->EmulatorData[0];
}

#define FIELD(t, off, type) (*(type *)((char *)(t) + (off)))

static ULONG_PTR run( struct xt_thread *t )
{
    if (direct_mode) return call_unix( p_run, t, NULL );
    return WINE_UNIX_CALL( xt_unix_run, t );
}

static BOOL is_ec_code( ULONG_PTR a )
{
    const ULONG64 *map = current_teb()->Peb->EcCodeBitMap;
    ULONG_PTR page = a >> 12;
    if (!map || a >> 47) return FALSE;
    return (map[page / 64] >> (page & 63)) & 1;
}

/* entry thunk of an ARM64EC function (0 if none). Before a return address stands the call: a BL
 * with an odd immediate has the low bit set too, but does not lead to ARM64EC code. */
static ULONG_PTR entry_thunk( ULONG_PTR target )
{
    ULONG_PTR thunk;
    LONG off;
    if (target & 3) return 0;
    off = *(const LONG *)(target - 4);
    if (!(off & 1)) return 0;
    thunk = target + off - 1;
    return (thunk & 3) || !is_ec_code( thunk ) ? 0 : thunk;
}

NTSYSAPI void WINAPI ProcessPendingCrossProcessEmulatorWork(void);

static void DECLSPEC_NORETURN raise_guest_exception( struct xt_thread *t )
{
    EXCEPTION_RECORD rec;
    CONTEXT ctx;

    call_unix( p_get_context, t, &ctx );
    memset( &rec, 0, sizeof(rec) );
    rec.ExceptionCode = (NTSTATUS)FIELD( t, XT_OFF_EXIT_ARG, ULONG64 );
    rec.ExceptionAddress = (void *)ctx.Rip;
    switch (rec.ExceptionCode)
    {
    case STATUS_BREAKPOINT:
        /* the address is the INT3, as Wine's x86_64 signal handler reports it. Under a debugger
         * the context continues after it (DBG_CONTINUE resumes there; resuming at the INT3 looped
         * forever); the guest's own handlers see RIP at the INT3, as Wine moves it back
         * when no debugger takes the event */
        rec.ExceptionAddress = (void *)(ctx.Rip - 1);
        rec.NumberParameters = 1;
        /* BREAKPOINT_BREAK (0) for INT3; the service (RAX) for `int 0x2d` */
        rec.ExceptionInformation[0] = FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 );
        if (!current_teb()->Peb->BeingDebugged) ctx.Rip--;
        break;
    case STATUS_ACCESS_VIOLATION:
    case STATUS_GUARD_PAGE_VIOLATION:
    {
        ULONG64 info = FIELD( t, XT_OFF_FAULT_INFO, ULONG64 );
        rec.NumberParameters = 2;
        rec.ExceptionInformation[0] = (info & XT_FAULT_EXEC) ? EXCEPTION_EXECUTE_FAULT :
                                      (info & XT_FAULT_WRITE) ? EXCEPTION_WRITE_FAULT : EXCEPTION_READ_FAULT;
        rec.ExceptionInformation[1] = FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 );
        break;
    }
    case STATUS_STACK_BUFFER_OVERRUN:   /* int 0x29: __fastfail(ecx) */
        rec.ExceptionFlags = EXCEPTION_NONCONTINUABLE;
        rec.NumberParameters = 1;
        rec.ExceptionInformation[0] = ctx.Rcx;
        break;
    default:
        /* #XM and #MF: the record as the emulator decided it (lib.rs fp_record) */
        if (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) & XT_FAULT_FP)
        {
            rec.ExceptionAddress = (void *)FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 );
            rec.NumberParameters = (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 8) & 3;
            rec.ExceptionInformation[1] = (ULONG)(FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 32);
        }
        break;
    }
    /* __fastfail goes straight to the last chance, as Wine's signal handler raises it */
    NtRaiseException( &rec, &ctx, rec.ExceptionCode != STATUS_STACK_BUFFER_OVERRUN );
    for (;;) NtTerminateProcess( GetCurrentProcess(), rec.ExceptionCode );
}

/* The guest state stops being the emulator's (XT_OFF_OWNED, set by enter_run_loop and
 * DispatchJump: a suspension meanwhile was deferred, suspend.rs): native code or an exception
 * comes next. A suspension deferred until now is delivered first; TRUE when it was (a context
 * set meanwhile may have moved the guest: emulate again, with the state still owned). After
 * the flag is clear, a suspension takes the host context as Wine sees it (native code). */
static BOOL leave_owned( struct xt_thread *t )
{
    int tries;

    /* (bounded: a request that cannot be delivered here waits: a self-signal blocked here
     * reaches Wine's handler once unblocked, with the flag clear; otherwise the request is
     * served at the next emulator entry) */
    for (tries = 0; ; tries++)
    {
        if (FIELD( t, XT_OFF_PENDING, volatile UCHAR ) == 1 && p_serve && tries < 4)
        {
            /* the exit stands unless a context was set meanwhile (a trap's exception, a native
             * call: not lost to a suspension that changed nothing) */
            if (call_unix( p_serve, t, NULL )) return TRUE;
            continue;
        }
        FIELD( t, XT_OFF_OWNED, volatile UCHAR ) = 0;
        if (FIELD( t, XT_OFF_PENDING, volatile UCHAR ) != 1 || !p_serve || tries >= 4) return FALSE;
        FIELD( t, XT_OFF_OWNED, volatile UCHAR ) = 1;
    }
}

/* Runs on a fresh emulator stack: emulate until native code or an exception. */
void __attribute__((used)) DECLSPEC_NORETURN WINAPI run_loop( struct xt_thread *t )
{
    for (;;)
    {
        ULONG_PTR r = run( t );
        if (r == XT_YIELD)
        {
            /* a debugger's CrossProcessFlushCache and the like (Windows' xtajit drains the list
             * the same way): the flush reaches BTCpu64FlushInstructionCache */
            ProcessPendingCrossProcessEmulatorWork();
            continue;
        }
        if (leave_owned( t )) continue;
        if (r == XT_NATIVE)
        {
            ULONG_PTR target = FIELD( t, XT_OFF_RIP, ULONG64 );
            ULONG_PTR thunk = entry_thunk( target );

            /* a function (CALL, JMP, PUSH+RET), also when [RSP-8] happens to hold its address:
             * entered without its thunk it ran on a stack misaligned by 8 */
            if (thunk) native_call( t, target, thunk );
            native_jump( t, target );   /* RET into EC */
        }
        raise_guest_exception( t );
    }
}

/* C side of DispatchJump: x64 registers are saved, rip = target. */
void __attribute__((used)) DECLSPEC_NORETURN WINAPI dispatch_jump( struct xt_thread *t )
{
    ULONG_PTR target = FIELD( t, XT_OFF_RIP, ULONG64 );
    if (is_ec_code( target ) && !leave_owned( t )) native_jump( t, target );
    run_loop( t );
}

/* Save the x64 registers (ARM64EC mapping) into t = x16; clobbers nothing else. */
#define SAVE_REGS \
    "str x8, [x16, #0]\n\t"            /* rax */ \
    "stp x0, x1, [x16, #8]\n\t"        /* rcx, rdx */ \
    "str x27, [x16, #24]\n\t"          /* rbx */ \
    "str x29, [x16, #40]\n\t"          /* rbp */ \
    "stp x25, x26, [x16, #48]\n\t"     /* rsi, rdi */ \
    "stp x2, x3, [x16, #64]\n\t"       /* r8, r9 */ \
    "stp x4, x5, [x16, #80]\n\t"       /* r10, r11 */ \
    "stp x19, x20, [x16, #96]\n\t"     /* r12, r13 */ \
    "stp x21, x22, [x16, #112]\n\t"    /* r14, r15 */ \
    "add x17, x16, #208\n\t" \
    "stp q0, q1, [x17, #0]\n\t" \
    "stp q2, q3, [x17, #32]\n\t" \
    "stp q4, q5, [x17, #64]\n\t" \
    "stp q6, q7, [x17, #96]\n\t" \
    "stp q8, q9, [x17, #128]\n\t" \
    "stp q10, q11, [x17, #160]\n\t" \
    "stp q12, q13, [x17, #192]\n\t" \
    "stp q14, q15, [x17, #224]\n\t"

/* Load the x64 registers from t = x16 (sp last); x17 is free for the branch target. */
#define LOAD_REGS \
    "add x9, x16, #208\n\t" \
    "ldp q0, q1, [x9, #0]\n\t" \
    "ldp q2, q3, [x9, #32]\n\t" \
    "ldp q4, q5, [x9, #64]\n\t" \
    "ldp q6, q7, [x9, #96]\n\t" \
    "ldp q8, q9, [x9, #128]\n\t" \
    "ldp q10, q11, [x9, #160]\n\t" \
    "ldp q12, q13, [x9, #192]\n\t" \
    "ldp q14, q15, [x9, #224]\n\t" \
    "ldr x8, [x16, #0]\n\t" \
    "ldp x0, x1, [x16, #8]\n\t" \
    "ldr x27, [x16, #24]\n\t" \
    "ldr x29, [x16, #40]\n\t" \
    "ldp x25, x26, [x16, #48]\n\t" \
    "ldp x2, x3, [x16, #64]\n\t" \
    "ldp x4, x5, [x16, #80]\n\t" \
    "ldp x19, x20, [x16, #96]\n\t" \
    "ldp x21, x22, [x16, #112]\n\t" \
    "ldr x9, [x16, #32]\n\t" \
    "mov sp, x9\n\t"

#define CURRENT_THREAD_X16 \
    "mrs x16, tpidrro_el0\n\t"         /* TEB from TSD slot 6 (x18 is not reliable on macOS) */ \
    "and x16, x16, #~7\n\t" \
    "ldr x16, [x16, #0x30]\n\t" \
    "ldr x16, [x16, #0x1788]\n\t"      /* TEB->ChpeV2CpuAreaInfo */ \
    "ldr x16, [x16, #0x30]\n\t"        /* ->EmulatorData[0] */

void __attribute__((naked, used)) enter_run_loop( struct xt_thread *t )
{
    __asm__( "mov w9, #1\n\t"                                        /* the state is ours */
             "strb w9, [x0, #" XT_STR(XT_OFF_OWNED) "]\n\t"           /* (before sp moves) */
             "ldr x9, [x0, #" XT_STR(XT_OFF_EMU_STACK) "]\n\t"      /* emu_stack */
             "mov sp, x9\n\t"
             "mov x29, #0\n\t"
             "mov x30, #0\n\t"
             "b \"#run_loop\"" );
}

static void __attribute__((naked)) native_call( struct xt_thread *t, ULONG_PTR target, ULONG_PTR thunk )
{
    __asm__( "mov x16, x0\n\t"
             "mov x28, x0\n\t"          /* RetToEntryThunk finds the thread in x28 */
             "mov x17, x2\n\t"
             "mov x10, x1\n\t"
             LOAD_REGS
             /* the x64 return address goes to lr and is popped: entry thunks run with an
              * aligned sp (macOS checks sp alignment at EL0) and keep lr for
              * __os_arm64x_dispatch_ret */
             "tbz x9, #3, 1f\n\t"         /* RSP 16-byte aligned at the callee's entry? */
             "ldr x30, [x9], #8\n\t"
             "mov sp, x9\n\t"
             "mov x4, x9\n\t"             /* x4 = the x64 stack arguments (home space) */
             "mov x9, x10\n\t"            /* target for the entry thunk */
             "br x17\n"
             /* x64 code called with a misaligned stack (x86 does not care; entry thunks need an
              * aligned sp and macOS checks it): keep the return address on the stack and return
              * to an x64 `ret` outside EC code, which pops it (and unwinds as a leaf) */
             "1:\n\t"
             "adrp x16, x64_ret_stub\n\t"
             "ldr x30, [x16, #:lo12:x64_ret_stub]\n\t"
             "mov sp, x9\n\t"
             "add x4, x9, #8\n\t"
             "mov x9, x10\n\t"
             "br x17" );
}

static void __attribute__((naked)) native_jump( struct xt_thread *t, ULONG_PTR target )
{
    __asm__( "mov x16, x0\n\t"
             "mov x17, x1\n\t"
             LOAD_REGS
             "br x17" );
}

/**********************************************************************
 *           RetToEntryThunk  (xtajit64.@)   __os_arm64x_dispatch_ret
 *
 * End of an entry thunk: lr = the x64 return address (popped by native_call), results in x8 / v0.
 */
__asm__( ".globl RetToEntryThunk\n"
         "RetToEntryThunk:\n\t"
         /* The thread comes from the TEB, not from x28: ARM64EC code leaves x28 alone, but
          * an exception unwound inside the native callee (RtlRestoreContext from an x64
          * CONTEXT, which has no x28) zeroes it before the callee returns here (kernel32:virtual
          * x64: IsBadReadPtr's handler, then a fault at [x28+496], silent exit 5). */
         CURRENT_THREAD_X16
         /* entered inline from generated code (saved_sp != 0): its registers are already in
          * the ARM64EC mapping and its host frame is intact; resume it directly */
         "ldr x17, [x16, #496]\n\t"   /* saved_sp */
         "cbz x17, 1f\n\t"
         "mov x28, x16\n\t"
         "ldr x17, [x16, #504]\n\t"   /* resume stub */
         "br x17\n"
         "1:\n\t"
         SAVE_REGS
         "str x30, [x16, #128]\n\t"    /* rip = the x64 return address (kept in lr) */
         "mov x9, sp\n\t"
         "str x9, [x16, #32]\n\t"      /* rsp: already popped */
         "mov x0, x16\n\t"
         "b \"#enter_run_loop\"" );

/**********************************************************************
 *           ExitToX64  (xtajit64.@)   __os_arm64x_dispatch_call_no_redirect
 *
 * Call x64 code at x9 from an exit thunk; lr is the EC continuation (pushed as the x64
 * return address).
 */
__asm__( ".globl ExitToX64\n"
         "ExitToX64:\n\t"
         CURRENT_THREAD_X16
         "str xzr, [x16, #496]\n\t"   /* saved_sp: outer inline call no longer resumable */
         SAVE_REGS
         "str x9, [x16, #128]\n\t"     /* rip */
         "sub x9, sp, #8\n\t"
         "str x30, [x9]\n\t"           /* push the return address */
         "str x9, [x16, #32]\n\t"      /* rsp */
         "mov x0, x16\n\t"
         "b \"#enter_run_loop\"" );

/**********************************************************************
 *           DispatchJump  (xtajit64.@)   __os_arm64x_dispatch_fptr
 *
 * Tail jump to x9 (x64 or EC) with the stack as an x64 jump leaves it.
 */
__asm__( ".globl DispatchJump\n"
         "DispatchJump:\n\t"
         CURRENT_THREAD_X16
         "str xzr, [x16, #496]\n\t"
         SAVE_REGS
         "str x9, [x16, #128]\n\t"
         "mov x9, sp\n\t"
         "str x9, [x16, #32]\n\t"
         "mov x0, x16\n\t"
         "mov w9, #1\n\t"           /* the state is ours (leave_owned), before sp moves */
         "strb w9, [x0, #" XT_STR(XT_OFF_OWNED) "]\n\t"
         "ldr x9, [x0, #" XT_STR(XT_OFF_EMU_STACK) "]\n\t"
         "mov sp, x9\n\t"
         "mov x29, #0\n\t"
         "mov x30, #0\n\t"
         "b \"#dispatch_jump\"" );

/**********************************************************************
 *           BeginSimulation  (xtajit64.@)
 *
 * Start emulating at ChpeV2CpuAreaInfo->ContextAmd64 (KiUserEmulationDispatcher).
 */
void WINAPI BeginSimulation(void)
{
    struct xt_thread *t = current_thread();
    FIELD( t, XT_OFF_SAVED_SP, ULONG64 ) = 0;
    FIELD( t, XT_OFF_HOST_SP, ULONG64 ) = 0;
    call_unix( p_set_context, t, current_teb()->ChpeV2CpuAreaInfo->ContextAmd64 );
    enter_run_loop( t );
}

/* The ARM64EC function an x64 address stands for, through ntdll's checker (the hybrid
 * metadata slot the loader fills in this module): ntdll's x64 syscall stubs resolve to
 * arm64ec_syscalls[N]; 0 for ordinary x64 code (the checker hands back the dummy exit thunk).
 * Called from the unix side with the C ABI (x0 in/out). */
extern void *__os_arm64x_dispatch_call;
static ULONG_PTR __attribute__((naked, used)) xt_resolve_x64( ULONG_PTR target )
{
    __asm__( "stp x29, x30, [sp, #-16]!\n\t"
             "mov x29, sp\n\t"
             "mov x11, x0\n\t"
             "mov x10, #1\n\t"
             "adrp x16, __os_arm64x_dispatch_call\n\t"
             "ldr x16, [x16, #:lo12:__os_arm64x_dispatch_call]\n\t"
             "blr x16\n\t"
             "cmp x11, #1\n\t"
             "csel x0, xzr, x11, eq\n\t"
             "ldp x29, x30, [sp], #16\n\t"
             "ret" );
}

static void flush_word( void *addr, ULONG64 size_word )
{
    ULONG64 range[2] = { (ULONG_PTR)addr, size_word };
    if (!p_flush) return;
    call_unix( p_flush, current_teb()->ChpeV2CpuAreaInfo ? current_thread() : NULL, range );
}

/* A plain flush. Sizes with bit 63 set (FlushInstructionCacheHeavy's "to the end of the address
 * space", NtFlushInstructionCache's) are clamped below XT_FLUSH_IF_CODE, which marks commits
 * only (emu-12; the clamped range still reaches past every user address). */
static void flush( void *addr, SIZE_T size )
{
    flush_word( addr, (ULONG64)size & XT_FLUSH_IF_CODE ? ~XT_FLUSH_IF_CODE : (ULONG64)size );
}

void WINAPI BTCpu64FlushInstructionCache( void *addr, SIZE_T size )
{
    /* a NULL base is the whole process whatever the size; notifications share flush() and may send (NULL, 0) */
    if (!addr) flush_word( NULL, XT_FLUSH_ALL );
    else flush( addr, size );
}

BOOLEAN WINAPI BTCpu64IsProcessorFeaturePresent( UINT feature )
{
    /* the emulator's CPUID profile (vmmate_x86::cpuid::pf_mask, through ProcessInit); the list
     * below only if the unix side did not report one */
    static const ULONGLONG fallback =
        (1ull << PF_MMX_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_XMMI_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_RDTSC_INSTRUCTION_AVAILABLE) |
        (1ull << PF_XMMI64_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_NX_ENABLED) |
        (1ull << PF_COMPARE_EXCHANGE_DOUBLE) |
        (1ull << PF_SSE3_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSSE3_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSE4_1_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSE4_2_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_XSAVE_ENABLED) |
        (1ull << PF_AVX_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_AVX2_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_COMPARE_EXCHANGE128);
    ULONGLONG features = pf_mask ? pf_mask : fallback;
    BOOLEAN ret = feature < 64 && (features & (1ull << feature));
    if (p_trace_pf) call_unix( p_trace_pf, (void *)(ULONG_PTR)feature, (void *)(ULONG_PTR)ret );
    return ret;
}

/**********************************************************************
 *           VmmateXStateFeatures  (xtajit64.@)
 *
 * vmmate: the XSTATE features (XCR0 bits) of the emulated x64 CPU that ntdll's ARM64EC side
 * reports in contexts and RtlGetEnabledExtendedFeatures (engine patch arm64ec xstate-ymm): 3, or
 * 7 when x64 contexts carry YMM (VMMATE_X86_XSTATE=1 and an AVX CPUID profile).
 */
ULONGLONG WINAPI VmmateXStateFeatures(void)
{
    return xstate_features;
}

void WINAPI BTCpu64NotifyMemoryDirty( void *addr, SIZE_T size )
{
    flush( addr, size );
}

void WINAPI BTCpu64NotifyReadFile( HANDLE handle, void *addr, SIZE_T size, BOOL is_post, NTSTATUS status )
{
    if (!is_post)
    {
        /* write-protected code pages (self-modifying-code tracking) would fail the read */
        ULONG64 range[2] = { (ULONG_PTR)addr, size };
        if (p_unprotect) call_unix( p_unprotect, NULL, range );
    }
    else if (!status) flush( addr, size );
}

void WINAPI FlushInstructionCacheHeavy( void *addr, SIZE_T size )
{
    flush( addr, size ? size : ~(SIZE_T)0 - (ULONG_PTR)addr );
}

NTSTATUS WINAPI NotifyMapViewOfSection( void *unk1, void *addr, void *unk2, SIZE_T size,
                                        ULONG alloc_type, ULONG protect )
{
    return STATUS_SUCCESS;
}

void WINAPI NotifyMemoryAlloc( void *addr, SIZE_T size, ULONG type, ULONG prot, BOOL is_post, NTSTATUS status )
{
    /* A commit makes Wine apply the protection to every page of the range again, pages committed
     * before included: a page the emulator write-protected for self-modifying-code tracking becomes
     * writable without a fault, and code written there next ran stale translations. A reset lets the
     * kernel drop the contents. V8 resets the code pages of a finished isolate (a Node worker) into
     * its pool and commits them again for new code (emu-11). */
    if (is_post && !status && (type & (MEM_COMMIT | MEM_RESET | MEM_RESET_UNDO)))
        flush_word( addr, ((ULONG64)size & ~XT_FLUSH_IF_CODE) | XT_FLUSH_IF_CODE );
}

void WINAPI NotifyMemoryFree( void *addr, SIZE_T size, ULONG type, BOOL is_post, NTSTATUS status )
{
    if (is_post && !status) flush( addr, size );
}

void WINAPI NotifyMemoryProtect( void *addr, SIZE_T size, ULONG prot, BOOL is_post, NTSTATUS status )
{
    /* code that may change (writable), or may no longer run (not executable, guard page:
     * the emulator checks execute permission when it translates, jit/exec.rs) */
    if (is_post && !status && (prot & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE |
                                       PAGE_EXECUTE_WRITECOPY | PAGE_GUARD) ||
                               !(prot & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE |
                                         PAGE_EXECUTE_WRITECOPY))))
        flush( addr, size );
}

void WINAPI NotifyUnmapViewOfSection( void *addr, BOOL is_post, NTSTATUS status )
{
    MEMORY_BASIC_INFORMATION info;
    char *base, *end;
    if (is_post) return;
    /* the whole view: every region of the allocation (an image has one per section) */
    if (NtQueryVirtualMemory( GetCurrentProcess(), addr, MemoryBasicInformation, &info, sizeof(info), NULL ))
        return;
    base = end = info.AllocationBase;
    while (!NtQueryVirtualMemory( GetCurrentProcess(), end, MemoryBasicInformation, &info, sizeof(info), NULL ) &&
           info.AllocationBase == base && info.State != MEM_FREE && info.RegionSize)
        end = (char *)info.BaseAddress + info.RegionSize;
    flush( base, end - base );
}

/* MXCSR for ARM64EC code (emu-3, x86-emulator.md 10.28). A native CRT's _control87, _statusfp
 * and the like read and write the x64 MXCSR through __os_arm64x_get/set_x64_information(0) (Wine's
 * msvcrt on ARM64EC), which ntdll maps onto FPCR/FPSR. The emulator keeps FPCR at its default
 * (generated code relies on round-to-nearest) and MXCSR in the thread's CpuState, whose
 * IE/ZE/OE/UE/PE live in FPSR while native code runs (DE in CpuState alone): so these read and
 * write that MXCSR, and x64 code's STMXCSR and ARM64EC code's _control87 see the same value
 * (kernel32:thread test_thread_fpu_cw on x86_64). Native ARM64EC float code keeps computing to
 * nearest, as the emulator's SSE arithmetic does whatever MXCSR.RC says. The pointers are
 * ntdll's (reached through its CHPE metadata: they are not exported), copied into every
 * ARM64EC module as it loads; the modules loaded before ProcessInit get them here. Other info
 * classes go to ntdll's. The setter also marks the emulator's record of the FPCR that native
 * code was given as stale (XT_FPCR_GIVEN_STALE): MXCSR is then the truth and FPCR, which it
 * does not write, is not folded into it when the call returns (VMMATE_X86_NATIVE_FPCR=1; the
 * record is read only then). */
typedef NTSTATUS (WINAPI *get_x64_info_fn)( ULONG, void *, void * );
typedef NTSTATUS (WINAPI *set_x64_info_fn)( ULONG, ULONG_PTR, void * );
static get_x64_info_fn orig_get_x64_information;
static set_x64_info_fn orig_set_x64_information;

static UINT *thread_mxcsr(void)
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;

    if (!area || !area->EmulatorData[0]) return NULL;
    return &FIELD( area->EmulatorData[0], XT_OFF_MXCSR, UINT );
}

static NTSTATUS WINAPI get_x64_information( ULONG type, void *output, void *extra )
{
    UINT *mxcsr = thread_mxcsr();

    if (type == 0 && mxcsr)
    {
        ULONG_PTR fpsr;

        __asm__ __volatile__( "mrs %0, fpsr" : "=r" (fpsr) );
        /* IOC, DZC, OFC, UFC, IXC = IE, ZE, OE, UE, PE (jit::fpsr_to_mxcsr's mapping) */
        *(UINT *)output = (*mxcsr & ~0x3du) | (fpsr & 1) | ((fpsr & 0x1e) << 1);
        return STATUS_SUCCESS;
    }
    if (!orig_get_x64_information) return STATUS_INVALID_PARAMETER;
    return orig_get_x64_information( type, output, extra );
}

static NTSTATUS WINAPI set_x64_information( ULONG type, ULONG_PTR input, void *extra )
{
    UINT *mxcsr = thread_mxcsr();

    if (type == 0 && mxcsr)
    {
        ULONG_PTR fpsr;

        *mxcsr = input & 0xffff;
        FIELD( mxcsr, XT_OFF_PENDING_FPCR - XT_OFF_MXCSR, UINT ) = XT_FPCR_GIVEN_STALE;
        __asm__ __volatile__( "mrs %0, fpsr" : "=r" (fpsr) );
        fpsr = (fpsr & ~(ULONG_PTR)0x1f) | (input & 1) | ((input >> 1) & 0x1e);
        __asm__ __volatile__( "msr fpsr, %0" :: "r" (fpsr) );
        return STATUS_SUCCESS;
    }
    if (!orig_set_x64_information) return STATUS_INVALID_PARAMETER;
    return orig_set_x64_information( type, input, extra );
}

/* a module's image size, or 0 */
static ULONG image_size( void *module )
{
    const IMAGE_NT_HEADERS *nt = RtlImageNtHeader( module );

    return nt ? nt->OptionalHeader.SizeOfImage : 0;
}

/* a module's ARM64EC metadata, or NULL (x64 and plain ARM64 modules; anything that does not lie
 * inside the image, as a malformed or hostile exe's load config could have it) */
static const IMAGE_ARM64EC_METADATA *module_metadata( void *module, ULONG image )
{
    const IMAGE_LOAD_CONFIG_DIRECTORY64 *cfg;
    ULONG_PTR md;
    ULONG size;

    if (!(cfg = RtlImageDirectoryEntryToData( module, TRUE, IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG, &size )))
        return NULL;
    md = (ULONG_PTR)cfg - (ULONG_PTR)module; /* the directory's offset in the image */
    if ((ULONG_PTR)cfg < (ULONG_PTR)module || md > image) return NULL;
    if (size > image - md) size = image - md;
    if (size < sizeof(cfg->Size)) return NULL;
    if (cfg->Size < size) size = cfg->Size; /* as Wine's get_module_metadata */
    if (size < FIELD_OFFSET( IMAGE_LOAD_CONFIG_DIRECTORY64, CHPEMetadataPointer ) + sizeof(ULONGLONG) ||
        !cfg->CHPEMetadataPointer)
        return NULL;
    md = (ULONG_PTR)cfg->CHPEMetadataPointer;
    if (md < (ULONG_PTR)module || md - (ULONG_PTR)module > image ||
        image - (md - (ULONG_PTR)module) < sizeof(IMAGE_ARM64EC_METADATA) || md % 4)
        return NULL;
    return (const IMAGE_ARM64EC_METADATA *)md;
}

/* module + rva := value, where it still holds `expect` (a pointer in a read-only data section
 * inside the image of `image` bytes); a slot on an executable page is left alone (the host may
 * refuse write+execute, or drop execute while the page is writable) */
static void set_slot( void *module, ULONG image, ULONG rva, void *value, void *expect )
{
    void **slot = (void **)((char *)module + rva);
    void *base = slot;
    SIZE_T size = sizeof(*slot);
    MEMORY_BASIC_INFORMATION info;
    ULONG old;

    if (!rva || rva > image || image - rva < sizeof(*slot) || rva % sizeof(*slot)) return;
    if (*slot != expect) return;
    if (NtQueryVirtualMemory( GetCurrentProcess(), slot, MemoryBasicInformation, &info, sizeof(info), NULL ))
        return;
    if ((info.Protect & 0xff) & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY))
        return;
    if (NtProtectVirtualMemory( GetCurrentProcess(), &base, &size, PAGE_READWRITE, &old )) return;
    *slot = value;
    NtProtectVirtualMemory( GetCurrentProcess(), &base, &size, old, &old );
}

static void hook_x64_information(void)
{
    UNICODE_STRING name = RTL_CONSTANT_STRING( L"ntdll.dll" );
    LIST_ENTRY *head = &current_teb()->Peb->LdrData->InLoadOrderModuleList, *e;
    const IMAGE_ARM64EC_METADATA *md;
    HMODULE ntdll;
    ULONG image;

    if (LdrGetDllHandle( NULL, 0, &name, &ntdll )) return;
    image = image_size( ntdll );
    if (!(md = module_metadata( ntdll, image ))) return;
    if (!md->GetX64InformationFunctionPointer || !md->SetX64InformationFunctionPointer ||
        md->GetX64InformationFunctionPointer > image - sizeof(void *) ||
        md->SetX64InformationFunctionPointer > image - sizeof(void *))
        return;
    orig_get_x64_information = *(get_x64_info_fn *)((char *)ntdll + md->GetX64InformationFunctionPointer);
    orig_set_x64_information = *(set_x64_info_fn *)((char *)ntdll + md->SetX64InformationFunctionPointer);
    for (e = head->Flink; e != head; e = e->Flink)
    {
        LDR_DATA_TABLE_ENTRY *mod = CONTAINING_RECORD( e, LDR_DATA_TABLE_ENTRY, InLoadOrderLinks );

        if (!(image = image_size( mod->DllBase )) || !(md = module_metadata( mod->DllBase, image ))) continue;
        set_slot( mod->DllBase, image, md->GetX64InformationFunctionPointer, (void *)get_x64_information,
                  (void *)orig_get_x64_information );
        set_slot( mod->DllBase, image, md->SetX64InformationFunctionPointer, (void *)set_x64_information,
                  (void *)orig_set_x64_information );
    }
}

NTSTATUS WINAPI ProcessInit(void)
{
    struct xt_process_params params = { 0 };
    NTSTATUS status;

    if ((status = __wine_init_unix_call())) return status;
    params.ec_bitmap = (ULONG_PTR)current_teb()->Peb->EcCodeBitMap;
    params.resolve_x64 = (ULONG_PTR)xt_resolve_x64;
    params.enter = (ULONG_PTR)enter_run_loop;
    {
        extern IMAGE_DOS_HEADER __ImageBase;
        const IMAGE_NT_HEADERS *nt = (const IMAGE_NT_HEADERS *)((char *)&__ImageBase + __ImageBase.e_lfanew);
        params.pe_lo = (ULONG_PTR)&__ImageBase;
        params.pe_hi = params.pe_lo + nt->OptionalHeader.SizeOfImage;
    }
    {
        SIZE_T size = 0x1000;
        void *page = NULL;
        ULONG old;
        if ((status = NtAllocateVirtualMemory( GetCurrentProcess(), &page, 0, &size, MEM_COMMIT | MEM_RESERVE,
                                               PAGE_READWRITE )))
            return status;
        *(unsigned char *)page = 0xc3;
        NtProtectVirtualMemory( GetCurrentProcess(), &page, &size, PAGE_EXECUTE_READ, &old );
        x64_ret_stub = (ULONG_PTR)page;
        params.x64_ret = x64_ret_stub;
    }
#ifdef WINE_USER_SHARED_DATA_ADDR
    params.kusd = WINE_USER_SHARED_DATA_ADDR;
#endif
    {
        /* the x64 heap binding: vmmate-heap's descriptor and the exports x64 import
         * slots hold, as this process's loader resolves them */
        UNICODE_STRING name = RTL_CONSTANT_STRING( L"ntdll.dll" );
        ANSI_STRING abi_name = RTL_CONSTANT_STRING( "vmmate_heap_x64_abi" );
        ANSI_STRING alloc_name = RTL_CONSTANT_STRING( "RtlAllocateHeap" );
        ANSI_STRING free_name = RTL_CONSTANT_STRING( "RtlFreeHeap" );
        HMODULE ntdll;
        void *p;

        if (!LdrGetDllHandle( NULL, 0, &name, &ntdll ) && !LdrGetProcedureAddress( ntdll, &abi_name, 0, &p ))
        {
            params.heap_abi = (ULONG_PTR)p;
            if (!LdrGetProcedureAddress( ntdll, &alloc_name, 0, &p )) params.heap_alloc = (ULONG_PTR)p;
            if (!LdrGetProcedureAddress( ntdll, &free_name, 0, &p )) params.heap_free = (ULONG_PTR)p;
        }
    }
    if ((status = WINE_UNIX_CALL( xt_unix_process_init, &params ))) return status;
    direct_mode = params.direct;
    p_run = params.run;
    p_get_context = params.get_context;
    p_set_context = params.set_context;
    p_flush = params.flush;
    p_unprotect = params.unprotect;
    p_serve = params.serve;
    p_trace_pf = params.trace_pf;
    p_x87_fill = params.x87_fill;
    p_x87_load = params.x87_load;
    p_x87_capture = params.x87_capture;
    pf_mask = params.pf_mask;
    if (params.xstate) xstate_features = params.xstate;
    hook_x64_information();
    return STATUS_SUCCESS;
}

void WINAPI ProcessTerm( HANDLE handle, BOOL is_post, NTSTATUS status )
{
    if (!is_post) WINE_UNIX_CALL( xt_unix_process_term, NULL );
}

void WINAPI ResetToConsistentState( EXCEPTION_RECORD *rec, CONTEXT *context, ARM64_NT_CONTEXT *arm_ctx )
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;

    /* Guest faults are raised by the emulator itself in the x64 context (raise_guest_exception);
     * nothing else to fix up. Wine's context_arm_to_x64 left the x87 environment zeroed: the
     * handler gets the thread's, with a cookie VmmateX87ContextLoad takes back. */
    if (p_x87_fill && area && area->EmulatorData[0]) call_unix( p_x87_fill, area->EmulatorData[0], context );
}

/**********************************************************************
 *           VmmateX87ContextLoad  (xtajit64.@)
 *
 * Called by Wine's ARM64EC NtContinue and NtContinueEx (engine patch arm64ec x87-context) before
 * the context is converted to ARM64, which drops its x87 environment: a context carrying a cookie
 * of ResetToConsistentState's gives the thread the environment the handler left.
 */
void WINAPI VmmateX87ContextLoad( const CONTEXT *context )
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;

    if (!p_x87_load || !area || !area->EmulatorData[0]) return;
    if ((context->ContextFlags & CONTEXT_FLOATING_POINT) != CONTEXT_FLOATING_POINT) return;
    if (!*(const ULONG64 *)((const char *)context + XT_CTX_X87_COOKIE)) return;
    call_unix( p_x87_load, area->EmulatorData[0], (void *)context );
}

/**********************************************************************
 *           VmmateX87ContextCapture  (xtajit64.@)
 *
 * Called by Wine's ARM64EC RtlCaptureContext (engine patch arm64ec x87-context) after it cleared
 * the cookie: the thread's x87 environment instead of its hard-coded control word 0x27f, with no
 * cookie (RtlRaiseException dispatches the captured context directly; nothing loads from it).
 */
void WINAPI VmmateX87ContextCapture( CONTEXT *context )
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;

    if (p_x87_capture && area && area->EmulatorData[0]) call_unix( p_x87_capture, area->EmulatorData[0], context );
}

NTSTATUS WINAPI ThreadInit(void)
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;
    struct xt_thread_params params = { 0 };
    SIZE_T size = EMU_STACK_SIZE;
    void *stack = NULL;
    NTSTATUS status;

    if ((status = NtAllocateVirtualMemory( GetCurrentProcess(), &stack, 0, &size, MEM_COMMIT | MEM_RESERVE,
                                           PAGE_READWRITE )))
        return status;
    area->EmulatorStackLimit = (ULONG_PTR)stack;
    area->EmulatorStackBase = (ULONG_PTR)stack + size;
    params.teb = (ULONG_PTR)current_teb();
    params.emu_stack = area->EmulatorStackBase - 64;
    if ((status = WINE_UNIX_CALL( xt_unix_thread_init, &params ))) return status;
    area->EmulatorData[0] = (void *)(ULONG_PTR)params.thread;
    /* the thread's x87 control and status words, for NtGetContextThread of a running thread
     * (engine patch 0122 ntdll-arm64ec-running-thread-x87-control-word: no ARM64 register
     * holds them) */
    area->EmulatorData[1] = (char *)(ULONG_PTR)params.thread + XT_OFF_X87_CW_SW;
    /* the thread's YMM upper halves (YMMCONTEXT layout, exact at every instruction boundary:
     * the JIT's YMM pool writes through) for x64 contexts with CONTEXT_XSTATE (engine patch
     * arm64ec xstate-ymm); NULL keeps contexts without YMM */
    area->EmulatorData[2] = (xstate_features & 4) ? (char *)(ULONG_PTR)params.thread + XT_OFF_YMMH : NULL;
    return STATUS_SUCCESS;
}

/* ThreadTerm's wait for YMM holders (a copy takes well under a microsecond): XT_HOLDER_YIELDS
 * NtYieldExecution calls, then 1 ms sleeps up to XT_HOLDER_SLEEPS (about a second in all), so a
 * holder that was merely preempted gets the CPU and finishes; only one that never drops the count
 * makes the state leak */
#define XT_HOLDER_YIELDS 64
#define XT_HOLDER_SLEEPS 1000

void WINAPI ThreadTerm( HANDLE handle, LONG exit_code )
{
    CHPE_V2_CPU_AREA_INFO *area = current_teb()->ChpeV2CpuAreaInfo;
    unsigned int spins;
    LARGE_INTEGER ms = { .QuadPart = -10000 };  /* 1 ms, relative */
    if (handle != GetCurrentThread() || !area->EmulatorData[0]) return;
    /* (no reader may follow it into the freed state) */
    area->EmulatorData[1] = NULL;
    /* Another thread copying this thread's YMM halves (NtGet/SetContextThread, engine patch
     * arm64ec xstate-ymm) holds them through the count in EmulatorData[3]. Clear the pointer,
     * then wait out the holders; both sides are sequentially consistent, so a holder that
     * came later sees NULL. The wait is bounded: a holder TerminateThread'ed inside its copy
     * never drops the count, so after about a second of yields and sleeps (XT_HOLDER_YIELDS,
     * XT_HOLDER_SLEEPS) the state is leaked instead of freed (counted and traced unix side). */
    __atomic_store_n( &area->EmulatorData[2], NULL, __ATOMIC_SEQ_CST );
    for (spins = 0; __atomic_load_n( (LONG_PTR *)&area->EmulatorData[3], __ATOMIC_SEQ_CST ); spins++)
    {
        if (spins == XT_HOLDER_YIELDS + XT_HOLDER_SLEEPS)
        {
            WINE_UNIX_CALL( xt_unix_thread_term_leak, area->EmulatorData[0] );
            area->EmulatorData[0] = NULL;
            return;
        }
        if (spins < XT_HOLDER_YIELDS) NtYieldExecution();
        else NtDelayExecution( FALSE, &ms );
    }
    WINE_UNIX_CALL( xt_unix_thread_term, area->EmulatorData[0] );
    area->EmulatorData[0] = NULL;
}

void WINAPI UpdateProcessorInformation( SYSTEM_CPU_INFORMATION *info )
{
    /* the values Windows' x86 emulation on ARM64 reports (kernel32:process test_SystemInfo:
     * level 15, revision 0x40a); ntdll gives the native view the same ones (engine patches
     * arm64ec/0013, arm64/0020), as Windows does */
    info->ProcessorArchitecture = PROCESSOR_ARCHITECTURE_AMD64;
    info->ProcessorLevel = 15;
    info->ProcessorRevision = 0x040a;
}

BOOL WINAPI DllMain( HINSTANCE inst, DWORD reason, void *reserved )
{
    if (reason == DLL_PROCESS_ATTACH) LdrDisableThreadCalloutsForDll( inst );
    return TRUE;
}
