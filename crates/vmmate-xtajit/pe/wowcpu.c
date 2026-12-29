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
 * xtajit.dll: i386 emulation for WoW64 processes on native arm64 Wine (lane B).
 *
 * Written for VMMate. The interface is Wine's WoW64 CPU-DLL interface (the BTCpu* exports
 * wow64.dll resolves from the DLL named by HKLM\Software\Microsoft\Wow64\x86; shapes from Wine 11's
 * dlls/wow64/syscall.c and winternl.h, read for the interface). The
 * emulator is Rust (crates/vmmate-xtajit -> xtajit.so over crates/vmmate-x86, src/wow.rs).
 * A plain aarch64 PE DLL: wow64.dll and everything it calls are native.
 *
 * State. The authoritative 32-bit context outside BTCpuSimulate is the CPU area's I386_CONTEXT
 * (TlsSlots[WOW64_TLS_CPURESERVED]), exactly as with Wine's own wow64cpu: wow64 and ntdll read and
 * write it (RtlWow64Get/SetThreadContext; a change of the control registers sets
 * WOW64_CPURESERVED_FLAG_RESET_STATE). While guest code runs, the emulator's CpuState is.
 * BTCpuSimulate loads the CPU area into the emulator, runs, and stores it back at every exit:
 *   - system call: guest code called the BOP address (32-bit ntdll's __wine_syscall_dispatcher /
 *     Wow64Transition) with EAX = number, [ESP] = return address into the stub, ESP+8 = arguments;
 *   - unix call: the guest called __wine_get_unix_opcode()'s address with [ESP+4] = handle (64-bit),
 *     [ESP+12] = code, [ESP+16] = args, and expects the 16 argument bytes popped;
 *   - fault: the state is stored and the exception raised in 64-bit code; wow64's handler around
 *     BTCpuSimulate (cpu_simulate) passes it to the guest's KiUserExceptionDispatcher using the CPU
 *     area context, then calls BTCpuSimulate again.
 * Nested BTCpuSimulate (user callbacks from system calls) reloads from the CPU area like any entry.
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

/* TEB TlsSlots index holding this thread's struct xt_thread (Windows' WOW64_TLS_PERFDATA slot,
 * unused by Wine's wow64) */
#define WOW64_TLS_VMMATE_THREAD 12
/* set while a fault of the emulated CPU is raised; ntdll's NtRaiseException reads and clears it
 * (engine patch 0126, same slot) */
#define WOW64_TLS_VMMATE_HWEXCEPTION 18

static ULONG_PTR p_run, p_get_context, p_set_context, p_flush, p_unprotect, p_image_mapped, p_trace_pf;
/* PF_* bits from the emulator's CPUID profile (vmmate_x86::cpuid::pf_mask, i386), and the XSTATE
 * features i386 contexts carry (3, or 7 with VMMATE_X86_XSTATE=all and an AVX profile: x86-avx M3) */
static ULONGLONG pf_mask, xstate_features = 3;
static ULONG bop_addr, unix_addr;

struct xt_thread;

NTSYSAPI void WINAPI RtlCaptureContext( CONTEXT *context );
void WINAPI Wow64ProcessPendingCrossProcessItems(void);


/* Call a unix-library (Apple ABI) function with up to two pointer arguments. */
static ULONG_PTR __attribute__((naked)) call_unix( ULONG_PTR fn, void *a, void *b )
{
    __asm__( "mov x16, x0\n\t"
             "mov x0, x1\n\t"
             "mov x1, x2\n\t"
             "br x16" );
}

/* The TEB from TSD slot 6 (x18 is not reliable on macOS) */
static inline TEB *current_teb(void)
{
    TEB *teb;
    __asm__( "mrs %0, tpidrro_el0\n\tand %0, %0, #~7\n\tldr %0, [%0, #0x30]" : "=r" (teb) );
    return teb;
}

static inline struct xt_thread *current_thread(void)
{
    return current_teb()->TlsSlots[WOW64_TLS_VMMATE_THREAD];
}

#define FIELD(t, off, type) (*(type *)((char *)(t) + (off)))
#define GPR(t, n) FIELD(t, XT_OFF_GPR + 8 * (n), ULONG64)

static I386_CONTEXT *cpu_context( WOW64_CPURESERVED **cpu )
{
    *cpu = current_teb()->TlsSlots[WOW64_TLS_CPURESERVED];
    return (I386_CONTEXT *)(*cpu + 1);
}

static void store_context( struct xt_thread *t, I386_CONTEXT *ctx )
{
    call_unix( p_get_context, t, ctx );
}

static void load_context( struct xt_thread *t, I386_CONTEXT *ctx )
{
    ctx->ContextFlags = CONTEXT_I386_ALL;
    call_unix( p_set_context, t, ctx );
}

static void raise_guest_exception( struct xt_thread *t, I386_CONTEXT *ctx )
{
    EXCEPTION_RECORD rec = { 0 };
    CONTEXT ctx64;
    volatile BOOL raised;

    store_context( t, ctx );
    rec.ExceptionCode = (NTSTATUS)FIELD( t, XT_OFF_EXIT_ARG, ULONG64 );
    rec.ExceptionAddress = ULongToPtr( ctx->Eip );
    if (rec.ExceptionCode == STATUS_ACCESS_VIOLATION || rec.ExceptionCode == STATUS_GUARD_PAGE_VIOLATION)
    {
        ULONG64 info = FIELD( t, XT_OFF_FAULT_INFO, ULONG64 );
        rec.NumberParameters = 2;
        rec.ExceptionInformation[0] = (info & XT_FAULT_EXEC) ? EXCEPTION_EXECUTE_FAULT
                                    : (info & XT_FAULT_WRITE) ? EXCEPTION_WRITE_FAULT : EXCEPTION_READ_FAULT;
        rec.ExceptionInformation[1] = FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 );
    }
    else if (rec.ExceptionCode == STATUS_STACK_BUFFER_OVERRUN)
    {
        /* int 0x29, __fastfail(ecx): as the x64 side and Windows report it (ntdll:exception
         * test_fastfail_exception: exactly one parameter, the code) */
        rec.ExceptionFlags = EXCEPTION_NONCONTINUABLE;
        rec.NumberParameters = 1;
        rec.ExceptionInformation[0] = ctx->Ecx;
    }
    else if (rec.ExceptionCode == STATUS_BREAKPOINT)
    {
        /* the context's EIP is after the INT3 (the emulator steps over it, as a hardware trap
         * leaves it: a debugger's DBG_CONTINUE resumes there); the address is the INT3, as
         * Wine's x86 signal handler reports it. wow64 moves EIP back for the guest's own
         * handlers (WOW64_CPUFLAGS_SOFTWARE, set at process init) */
        rec.ExceptionAddress = ULongToPtr( ctx->Eip - 1 );
        rec.NumberParameters = 1;
        /* BREAKPOINT_BREAK (0) for INT3; the service (EAX) for `int 0x2d` */
        rec.ExceptionInformation[0] = FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 );
    }
    else if (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) & XT_FAULT_FP)
    {
        /* #XM and #MF: the record as the emulator decided it (lib.rs fp_record) */
        rec.ExceptionAddress = ULongToPtr( (ULONG)FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 ) );
        rec.NumberParameters = (FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 8) & 3;
        rec.ExceptionInformation[1] = (ULONG)(FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) >> 32);
    }
    /* NtRaiseException keeps ExceptionAddress (RtlRaiseException would set it to its caller).
     * A debugger that continues the first-chance event (DBG_CONTINUE) makes NtRaiseException
     * resume ctx64, i.e. return from RtlCaptureContext a second time: then go back to the guest
     * (BTCpuSimulate reloads the CPU area, which the debugger may have changed) instead of
     * raising again, which looped forever under DEBUG_PROCESS (the loader's initial
     * breakpoint; kernel32:process test_DebuggingFlag) */
    raised = FALSE;
    RtlCaptureContext( &ctx64 );
    if (raised) return;
    raised = TRUE;
    /* vmmate: a fault of the emulated CPU is a hardware exception for a debugger
     * (CONTEXT_EXCEPTION_ACTIVE), as on an x86 host; current_teb(), not NtCurrentTeb():
     * x18 is not kept on macOS */
    current_teb()->TlsSlots[WOW64_TLS_VMMATE_HWEXCEPTION] = (void *)1;
    /* __fastfail goes straight to the last chance, as Wine's signal handler raises it */
    NtRaiseException( &rec, &ctx64, rec.ExceptionCode != STATUS_STACK_BUFFER_OVERRUN );
}

/**********************************************************************
 *           BTCpuSimulate  (xtajit.@)
 */
void WINAPI BTCpuSimulate(void)
{
    struct xt_thread *t = current_thread();
    WOW64_CPURESERVED *cpu;
    I386_CONTEXT *ctx = cpu_context( &cpu );

    cpu->Flags &= ~WOW64_CPURESERVED_FLAG_RESET_STATE;
    load_context( t, ctx );
    for (;;)
    {
        ULONG_PTR r = call_unix( p_run, t, NULL );
        ULONG eip = (ULONG)FIELD( t, XT_OFF_RIP, ULONG64 );
        ULONG esp = (ULONG)GPR( t, 4 );

        if (r == XT_YIELD)
        {
            /* a debugger's CrossProcessFlushCache and the like: the flush reaches
             * BTCpuFlushInstructionCache2 */
            Wow64ProcessPendingCrossProcessItems();
            continue;
        }

        if (r == XT_NATIVE && eip == bop_addr)
        {
            ULONG ret = *(ULONG *)ULongToPtr( esp );

            GPR( t, 4 ) = esp + 4;
            FIELD( t, XT_OFF_RIP, ULONG64 ) = ret;
            store_context( t, ctx );
            ctx->Eax = Wow64SystemServiceEx( (UINT)GPR( t, 0 ), (UINT *)ULongToPtr( esp + 8 ) );
        }
        else if (r == XT_NATIVE && eip == unix_addr)
        {
            ULONG ret = *(ULONG *)ULongToPtr( esp );
            unixlib_handle_t handle = *(ULONG64 *)ULongToPtr( esp + 4 );
            unsigned int code = *(ULONG *)ULongToPtr( esp + 12 );
            void *args = ULongToPtr( *(ULONG *)ULongToPtr( esp + 16 ) );

            GPR( t, 4 ) = esp + 20;
            FIELD( t, XT_OFF_RIP, ULONG64 ) = ret;
            store_context( t, ctx );
            ctx->Eax = __wine_unix_call_dispatcher( handle, code, args );
        }
        else
        {
            if (r == XT_NATIVE)
            {
                /* nothing else is an exit for an i386 guest */
                FIELD( t, XT_OFF_EXIT_ARG, ULONG64 ) = STATUS_ACCESS_VIOLATION;
                FIELD( t, XT_OFF_FAULT_INFO, ULONG64 ) = XT_FAULT_EXEC;
                FIELD( t, XT_OFF_FAULT_ADDR, ULONG64 ) = eip;
            }
            raise_guest_exception( t, ctx );
            /* not reached: the exception unwinds to wow64's cpu_simulate */
        }
        /* the system call may have changed the context (NtContinue, NtSetContextThread, APCs,
         * exception dispatch): the CPU area holds the state either way */
        cpu->Flags &= ~WOW64_CPURESERVED_FLAG_RESET_STATE;
        load_context( t, ctx );
    }
}

extern IMAGE_DOS_HEADER __ImageBase;

/* A writable copy-on-write view of the first page of this DLL's own file, below 2 GB, or NULL. */
static void *map_own_file_page( SIZE_T size )
{
    char buffer[sizeof(UNICODE_STRING) + MAX_PATH * 2 * sizeof(WCHAR)];
    UNICODE_STRING *name = (UNICODE_STRING *)buffer;
    OBJECT_ATTRIBUTES attr;
    IO_STATUS_BLOCK io;
    HANDLE file, section;
    LARGE_INTEGER offset = {{ 0 }};
    void *page = NULL;
    SIZE_T view = size;

    if (NtQueryVirtualMemory( GetCurrentProcess(), &__ImageBase, MemoryMappedFilenameInformation,
                              buffer, sizeof(buffer), NULL ))
        return NULL;
    InitializeObjectAttributes( &attr, name, 0, NULL, NULL );
    if (NtOpenFile( &file, GENERIC_READ | GENERIC_EXECUTE | SYNCHRONIZE, &attr, &io,
                    FILE_SHARE_READ | FILE_SHARE_DELETE, FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE ))
        return NULL;
    if (!NtCreateSection( &section, SECTION_MAP_READ | SECTION_MAP_EXECUTE | SECTION_QUERY, NULL, NULL,
                          PAGE_EXECUTE_WRITECOPY, SEC_COMMIT, file ))
    {
        if (NtMapViewOfSection( section, GetCurrentProcess(), &page, 0x7fffffff, 0, &offset, &view,
                                ViewUnmap, 0, PAGE_EXECUTE_WRITECOPY ) ||
            view < size)
        {
            if (page) NtUnmapViewOfSection( GetCurrentProcess(), page );
            page = NULL;
        }
        NtClose( section );
    }
    NtClose( file );
    if (page)
    {
        ULONG old;
        void *base = page;
        NtProtectVirtualMemory( GetCurrentProcess(), &base, &view, PAGE_WRITECOPY, &old );  /* writes make a private copy */
    }
    return page;
}

/**********************************************************************
 *           BTCpuProcessInit  (xtajit.@)
 */
NTSTATUS WINAPI BTCpuProcessInit(void)
{
    struct xt_wow_process_params params = { 0 };
    SIZE_T size = 0x1000;
    void *page = NULL;
    ULONG old;
    NTSTATUS status;
    WOW64INFO *wow64info = current_teb()->TlsSlots[WOW64_TLS_WOW64INFO];

    /* a software CPU: wow64 then moves EIP back over INT3 for the guest's exception handlers
     * (our context continues after it) and keeps a cross-process work list for us, as
     * Windows does for a software CPU (ntdll:wow64 checks CpuFlags) */
    if (wow64info) wow64info->CpuFlags |= WOW64_CPUFLAGS_SOFTWARE;

    if ((status = __wine_init_unix_call())) return status;
    /* the BOP and unix-call opcodes: two addresses below 2 GB the emulator stops at (UD2 there).
     * As on Windows, where the 32-bit ntdll's Wow64Transition points into the CPU DLL's file, the
     * page is a (copy-on-write) view of this DLL's own file, so NtQueryVirtualMemory's
     * MemoryMappedFilenameInformation names it; an anonymous page if that cannot be made. */
    if (!(page = map_own_file_page( size )) &&
        (status = NtAllocateVirtualMemory( GetCurrentProcess(), &page, 0x7fffffff, &size,
                                           MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE )))
        return status;
    memset( page, 0xcc, size );
    ((BYTE *)page)[0] = 0x0f;
    ((BYTE *)page)[1] = 0x0b;
    ((BYTE *)page)[16] = 0x0f;
    ((BYTE *)page)[17] = 0x0b;
    NtProtectVirtualMemory( GetCurrentProcess(), &page, &size, PAGE_EXECUTE_READ, &old );
    bop_addr = PtrToUlong( page );
    unix_addr = bop_addr + 16;
    params.bop = bop_addr;
    params.unix_op = unix_addr;
    if ((status = WINE_UNIX_CALL( xt_unix_wow_process_init, &params ))) return status;
    p_run = params.run;
    p_get_context = params.get_context;
    p_set_context = params.set_context;
    p_flush = params.flush;
    p_unprotect = params.unprotect;
    p_image_mapped = params.image_mapped;
    pf_mask = params.pf_mask;
    p_trace_pf = params.trace_pf;
    if (params.xstate) xstate_features = params.xstate;
    return STATUS_SUCCESS;
}

/**********************************************************************
 *           BTCpuThreadInit  (xtajit.@)
 */
NTSTATUS WINAPI BTCpuThreadInit(void)
{
    TEB *teb = current_teb();
    struct xt_wow_thread_params params = { 0 };
    NTSTATUS status;

    params.teb = (ULONG_PTR)teb;
    params.teb32 = (ULONG_PTR)teb + teb->WowTebOffset;
    if ((status = WINE_UNIX_CALL( xt_unix_wow_thread_init, &params ))) return status;
    teb->TlsSlots[WOW64_TLS_VMMATE_THREAD] = (void *)(ULONG_PTR)params.thread;
    return STATUS_SUCCESS;
}

void WINAPI BTCpuThreadTerm( HANDLE thread, LONG exit_code )
{
    TEB *teb = current_teb();
    if (thread && thread != GetCurrentThread()) return;
    if (!teb->TlsSlots[WOW64_TLS_VMMATE_THREAD]) return;
    WINE_UNIX_CALL( xt_unix_thread_term, teb->TlsSlots[WOW64_TLS_VMMATE_THREAD] );
    teb->TlsSlots[WOW64_TLS_VMMATE_THREAD] = NULL;
}

void WINAPI BTCpuProcessTerm( HANDLE handle, BOOL is_post, NTSTATUS status )
{
    if (!is_post) WINE_UNIX_CALL( xt_unix_wow_process_term, NULL );
}

void * WINAPI BTCpuGetBopCode(void)
{
    return ULongToPtr( bop_addr );
}

void * WINAPI __wine_get_unix_opcode(void)
{
    return ULongToPtr( unix_addr );
}

/* x86-avx M3: YMM0-7 upper halves in i386 contexts (CONTEXT_I386_XSTATE), for this thread only.
 * The emulator's CpuState.ymmh is the authoritative copy (the CPU area's I386_CONTEXT has no YMM;
 * load_context/store_context leave ymmh alone). Contexts of other threads carry no YMM yet.
 * The context and its CONTEXT_EX are the application's memory, read and written here without a
 * guard of our own: these run inside wow64's system call thunks (NtContinue, NtRaiseException,
 * NtGet/SetContextThread), whose dispatcher turns a fault into the call's status. */

/* the CONTEXT_EX an i386 context carries (24 bytes: no 64-bit alignment field) */
struct context_ex32
{
    CONTEXT_CHUNK All;
    CONTEXT_CHUNK Legacy;
    CONTEXT_CHUNK XState;
};

#define VMMATE_XSTATE_MASK_AVX (1ull << 2)
/* the XSTATE area: header (Mask, CompactionMask, reserved), then the AVX component (standard and
 * compacted form alike: it is the first component after the legacy area) */
#define XSTATE32_YMM 64
#define XSTATE32_MIN (XSTATE32_YMM + 8 * sizeof(M128A))

/* The XSTATE area of an i386 context whose flags (`flags`) ask for CONTEXT_I386_XSTATE, or NULL.
 * The CONTEXT_EX after the context is the application's (a context copied by value has garbage
 * there), so it must have InitializeContext's layout, as engine patch arm64ec 0046 checks for x64:
 * legacy and all parts start at the context (the legacy part with or without ExtendedRegisters),
 * the area follows within 64 bytes of the CONTEXT_EX
 * and is 64-byte aligned. Its size is checked by context32_status; the AVX component needs a full
 * area (XSTATE32_MIN). */
static BYTE *context32_xstate( I386_CONTEXT *ctx, ULONG flags )
{
    struct context_ex32 *ex = (struct context_ex32 *)(ctx + 1);
    BYTE *xs;

    if (!(xstate_features & VMMATE_XSTATE_MASK_AVX)) return NULL;
    if ((flags & CONTEXT_I386_XSTATE) != CONTEXT_I386_XSTATE) return NULL;
    /* (Legacy.Length: without CONTEXT_I386_EXTENDED_REGISTERS, InitializeContext leaves them out) */
    if (ex->All.Offset != -(LONG)sizeof(*ctx) || ex->Legacy.Offset != -(LONG)sizeof(*ctx) ||
        (ex->Legacy.Length != sizeof(*ctx) && ex->Legacy.Length != offsetof(I386_CONTEXT, ExtendedRegisters)) ||
        ex->XState.Offset < (LONG)sizeof(*ex) || ex->XState.Offset > (LONG)sizeof(*ex) + 63)
        return NULL;
    xs = (BYTE *)ex + ex->XState.Offset;
    return ((ULONG_PTR)xs & 63) ? NULL : xs;
}

/* the status x86_64's NtGet/SetContextThread give for the area's size (as engine patch arm64ec 0046
 * for x64): outside [header, full XSTATE] STATUS_INVALID_PARAMETER; a Set whose Mask has AVX
 * without room for it STATUS_BUFFER_OVERFLOW (a Get checks that once it knows the Mask) */
static NTSTATUS context32_status( I386_CONTEXT *ctx, ULONG flags, BOOL set )
{
    struct context_ex32 *ex = (struct context_ex32 *)(ctx + 1);
    BYTE *xs;

    if (!(xs = context32_xstate( ctx, flags ))) return STATUS_SUCCESS;
    if (ex->XState.Length < XSTATE32_YMM || ex->XState.Length > sizeof(XSTATE)) return STATUS_INVALID_PARAMETER;
    if (set && (*(ULONG64 *)xs & VMMATE_XSTATE_MASK_AVX) && ex->XState.Length < XSTATE32_MIN)
        return STATUS_BUFFER_OVERFLOW;
    return STATUS_SUCCESS;
}

static M128A *thread_ymmh( struct xt_thread *t )
{
    return (M128A *)((char *)t + XT_OFF_YMMH);
}

/* this thread's YMM0-7 upper halves into a context that asked for them, as x86_64's
 * NtGetContextThread fills an XSTATE area (engine patch arm64ec 0046 does the same for x64): Mask
 * becomes the requested AVX bit if the state is in use (XINUSE: an upper half is not zero; the
 * profiles report XSAVEOPT), CompactionMask 0 (no XSAVEC), and the component is written only when
 * in Mask */
static NTSTATUS ymm_to_context32( I386_CONTEXT *ctx, ULONG wanted )
{
    struct xt_thread *t = current_thread();
    const M128A *ymmh;
    ULONG64 any = 0;
    NTSTATUS status;
    BYTE *xs;

    if (!t || !(xs = context32_xstate( ctx, wanted ))) return STATUS_SUCCESS;
    ctx->ContextFlags |= CONTEXT_I386_XSTATE;
    if ((status = context32_status( ctx, wanted, FALSE ))) return status;
    ymmh = thread_ymmh( t );
    for (unsigned int i = 0; i < 8; i++) any |= ymmh[i].Low | (ULONG64)ymmh[i].High;
    if (!(*(ULONG64 *)xs & VMMATE_XSTATE_MASK_AVX)) any = 0;
    memset( xs + 8, 0, XSTATE32_YMM - 8 );  /* CompactionMask, reserved */
    *(ULONG64 *)xs = any ? VMMATE_XSTATE_MASK_AVX : 0;
    if (!any) return STATUS_SUCCESS;
    if (((struct context_ex32 *)(ctx + 1))->XState.Length < XSTATE32_MIN) return STATUS_BUFFER_OVERFLOW;
    memcpy( xs + XSTATE32_YMM, ymmh, 8 * sizeof(M128A) );
    return STATUS_SUCCESS;
}

/* a context with CONTEXT_I386_XSTATE resumes on this thread: its YMM0-7 upper halves become the
 * thread's (Mask without AVX: the initial state, zeros, as XRSTOR loads it); YMM8-15 are not
 * architectural in 32-bit code and stay */
static void ymm_from_context32( const I386_CONTEXT *ctx )
{
    struct xt_thread *t = current_thread();
    M128A ymm[8];
    BYTE *xs;

    if (!t || !(xs = context32_xstate( (I386_CONTEXT *)ctx, ctx->ContextFlags ))) return;
    if (context32_status( (I386_CONTEXT *)ctx, ctx->ContextFlags, TRUE )) return;  /* (NtContinue: loads nothing) */
    /* read whole before anything changes */
    if (*(ULONG64 *)xs & VMMATE_XSTATE_MASK_AVX) memcpy( ymm, xs + XSTATE32_YMM, sizeof(ymm) );
    else memset( ymm, 0, sizeof(ymm) );
    memcpy( thread_ymmh( t ), ymm, sizeof(ymm) );
}

static BOOL is_current_thread( HANDLE thread )
{
    THREAD_BASIC_INFORMATION tbi;

    if (thread == GetCurrentThread()) return TRUE;
    return !NtQueryInformationThread( thread, ThreadBasicInformation, &tbi, sizeof(tbi), NULL ) &&
           tbi.ClientId.UniqueThread == current_teb()->ClientId.UniqueThread;
}

/* The XSTATE part only adds to the base path, never replaces it: every other context part (integer, FP, debug
 * registers DR0-3/6/7 of x86-faults' debug_to_context/debug_from_context) still goes through
 * RtlWow64Get/SetThreadContext and the emulator's get_context/set_context. A future context_ex entry must
 * keep carrying them. */
NTSTATUS WINAPI BTCpuGetContext( HANDLE thread, HANDLE process, void *unknown, I386_CONTEXT *ctx )
{
    ULONG wanted = ctx->ContextFlags;
    NTSTATUS status = RtlWow64GetThreadContext( thread, ctx );

    if (!status && (xstate_features & VMMATE_XSTATE_MASK_AVX) && is_current_thread( thread ))
        status = ymm_to_context32( ctx, wanted );
    return status;
}

NTSTATUS WINAPI BTCpuSetContext( HANDLE thread, HANDLE process, void *unknown, I386_CONTEXT *ctx )
{
    NTSTATUS status;

    if ((xstate_features & VMMATE_XSTATE_MASK_AVX) && (status = context32_status( ctx, ctx->ContextFlags, TRUE )))
        return status;
    status = RtlWow64SetThreadContext( thread, ctx );
    /* after the call succeeded: a failed Set changes nothing */
    if (!status && (xstate_features & VMMATE_XSTATE_MASK_AVX) && is_current_thread( thread ))
        ymm_from_context32( ctx );
    return status;
}

/**********************************************************************
 *           VmmateXStateFeatures  (xtajit.@)
 *
 * vmmate: the XSTATE features (XCR0 bits) i386 contexts of this process carry: 3, or 7 when they
 * carry YMM0-7 (VMMATE_X86_XSTATE=all and an AVX CPUID profile; x86-avx M3, engine patch
 * arm64ec xstate32 reads it for wow64's exception frames).
 */
ULONGLONG WINAPI VmmateXStateFeatures(void)
{
    return xstate_features;
}

NTSTATUS WINAPI BTCpuResetToConsistentState( EXCEPTION_POINTERS *ptrs )
{
    /* Guest faults store the guest state in the CPU area before they are raised; exceptions in
     * native code during a system call need no fixup. */
    return STATUS_SUCCESS;
}

BOOLEAN WINAPI BTCpuIsProcessorFeaturePresent( UINT feature )
{
    /* the emulator's CPUID profile (through BTCpuProcessInit); the list below only if the unix
     * side did not report one */
    static const ULONGLONG fallback =
        (1ull << PF_MMX_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_XMMI_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_RDTSC_INSTRUCTION_AVAILABLE) |
        (1ull << PF_XMMI64_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_NX_ENABLED) |
        (1ull << PF_SSE3_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSSE3_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSE4_1_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_SSE4_2_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_XSAVE_ENABLED) |
        (1ull << PF_AVX_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_AVX2_INSTRUCTIONS_AVAILABLE) |
        (1ull << PF_COMPARE_EXCHANGE_DOUBLE);
    ULONGLONG features = pf_mask ? pf_mask : fallback;
    BOOLEAN ret = feature < 64 && (features & (1ull << feature));
    /* vmmate private query (x86-avx M3): whether i386 contexts carry YMM0-7, for the 32-bit
     * ntdll's XSTATE configuration (it reaches here through NtWow64IsProcessorFeaturePresent) */
    if (feature == VMMATE_PF_XSTATE32_AVX) return !!(xstate_features & VMMATE_XSTATE_MASK_AVX);
    if (p_trace_pf) call_unix( p_trace_pf, (void *)(ULONG_PTR)feature, (void *)(ULONG_PTR)ret );
    return ret;
}

void WINAPI BTCpuUpdateProcessorInformation( SYSTEM_CPU_INFORMATION *info )
{
    /* the values Windows' x86 emulation on ARM64 reports (kernel32:process test_SystemInfo:
     * level 15, revision 0x40a); ntdll gives the native view the same ones (engine patches
     * arm64ec/0013, arm64/0020), as Windows does */
    info->ProcessorArchitecture = PROCESSOR_ARCHITECTURE_INTEL;
    info->ProcessorLevel = 15;
    info->ProcessorRevision = 0x040a;
}

/* A plain flush: sizes are clamped below XT_FLUSH_IF_CODE, bit 63 of the size word, which marks
 * commits only (BTCpuNotifyMemoryAlloc; emu-12). Guest sizes are 32-bit; the clamp keeps a
 * native caller's huge size from reading as a commit. */
static void flush( const void *addr, SIZE_T size )
{
    ULONG64 range[2] = { (ULONG_PTR)addr, (ULONG64)size & XT_FLUSH_IF_CODE ? ~XT_FLUSH_IF_CODE : (ULONG64)size };
    if (p_flush) call_unix( p_flush, current_thread(), range );
}

void WINAPI BTCpuFlushInstructionCache2( const void *addr, SIZE_T size )
{
    /* a NULL base is the whole process whatever the size; notifications share flush() and may send (NULL, 0) */
    flush( addr, addr ? size : XT_FLUSH_ALL );
}

void WINAPI BTCpuFlushInstructionCacheHeavy( const void *addr, SIZE_T size )
{
    flush( addr, size ? size : 0xffffffff - (ULONG_PTR)addr );
}

NTSTATUS WINAPI BTCpuNotifyMapViewOfSection( void *unk1, void *addr, void *unk2, SIZE_T size,
                                             ULONG alloc_type, ULONG protect )
{
    /* native system-DLL exports bind to the image's exports (docs/designs/native-dlls.md) */
    if (p_image_mapped) call_unix( p_image_mapped, addr, NULL );
    return STATUS_SUCCESS;
}

void WINAPI BTCpuNotifyMemoryAlloc( void *addr, SIZE_T size, ULONG type, ULONG prot, BOOL is_post,
                                    NTSTATUS status )
{
    /* a commit lifts the self-modifying-code write protection, a reset may drop the contents
     * (as NotifyMemoryAlloc in xtajit64.c; emu-11) */
    if (is_post && !status && (type & (MEM_COMMIT | MEM_RESET | MEM_RESET_UNDO)))
    {
        ULONG64 range[2] = { (ULONG_PTR)addr, ((ULONG64)size & ~XT_FLUSH_IF_CODE) | XT_FLUSH_IF_CODE };
        if (p_flush) call_unix( p_flush, current_thread(), range );
    }
}

void WINAPI BTCpuNotifyMemoryDirty( void *addr, SIZE_T size )
{
    flush( addr, size );
}

void WINAPI BTCpuNotifyMemoryFree( void *addr, SIZE_T size, ULONG type, BOOL is_post, NTSTATUS status )
{
    if (is_post && !status) flush( addr, size );
}

void WINAPI BTCpuNotifyMemoryProtect( void *addr, SIZE_T size, ULONG prot, BOOL is_post, NTSTATUS status )
{
    /* code that may change (writable), or may no longer run (not executable, guard page:
     * the emulator checks execute permission when it translates, jit/exec.rs) */
    if (is_post && !status && (prot & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE |
                                       PAGE_EXECUTE_WRITECOPY | PAGE_GUARD) ||
                               !(prot & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE |
                                         PAGE_EXECUTE_WRITECOPY))))
        flush( addr, size );
}

void WINAPI BTCpuNotifyReadFile( HANDLE handle, void *addr, SIZE_T size, BOOL is_post, NTSTATUS status )
{
    if (!is_post)
    {
        /* write-protected code pages (self-modifying-code tracking) would fail the read */
        ULONG64 range[2] = { (ULONG_PTR)addr, size };
        if (p_unprotect) call_unix( p_unprotect, NULL, range );
    }
    else if (!status) flush( addr, size );
}

void WINAPI BTCpuNotifyUnmapViewOfSection( void *addr, BOOL is_post, NTSTATUS status )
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

NTSTATUS WINAPI BTCpuTurboThunkControl( ULONG enable )
{
    return enable ? STATUS_NOT_SUPPORTED : STATUS_SUCCESS;
}

BOOL WINAPI DllMain( HINSTANCE inst, DWORD reason, void *reserved )
{
    if (reason == DLL_PROCESS_ATTACH) LdrDisableThreadCalloutsForDll( inst );
    return TRUE;
}
