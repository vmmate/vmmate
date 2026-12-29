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
/* Layout shared by xtajit64.dll (PE, ARM64EC) and xtajit64.so (crates/vmmate-xtajit, Rust).
 * The Rust test `abi_offsets` checks these numbers against the Rust structs. */
#ifndef VMMATE_XTAJIT_ABI_H
#define VMMATE_XTAJIT_ABI_H

/* struct xt_thread: vmmate_x86::CpuState at offset 0, then the fields below */
#define XT_OFF_GPR 0          /* RAX..R15, 8 bytes each */
#define XT_OFF_RIP 128
#define XT_OFF_XMM 208        /* XMM0..15, 16 bytes each */
#define XT_OFF_YMMH 688       /* YMM0..15 upper halves, 16 bytes each (the XSTATE YMM component's layout) */
#define XT_OFF_HOST_SP 464
#define XT_OFF_FAULT_ADDR 472
#define XT_OFF_FAULT_INFO 480
#define XT_OFF_SAVED_SP 496   /* non-zero: generated code is inside an inline native call */
#define XT_OFF_RESUME 504     /* JIT resume stub for RetToEntryThunk */
#define XT_OFF_X87_CW_SW 196  /* x87 control word | status word << 16 (CPU area EmulatorData[1]) */
#define XT_OFF_MXCSR 192      /* MXCSR (its IE/ZE/OE/UE/PE live in FPSR while native code runs) */
#define XT_OFF_PENDING 200    /* byte 0: a suspension deferred (1) */
#define XT_OFF_OWNED 202      /* byte: the emulator's own code holds the guest state (suspend.rs) */
#define XT_OFF_PENDING_FPCR 204 /* u32: the FPCR native code was given (state::PENDING_FPCR) */
#define XT_FPCR_GIVEN_STALE 0xffffffffu /* stored there: MXCSR was set directly, FPCR is not to be folded into it */
#define XT_OFF_EXIT 976         /* after CpuState (with the YMM upper halves since emu-avx, the x87 exception pointers since D4) */
#define XT_OFF_EXIT_ARG 984
#define XT_OFF_EMU_STACK 992
#define XT_OFF_TEB 1000

/* x64 CONTEXT offset of the cookie of an x87 environment the emulator filled in (FltSave bytes
 * 464..471, software-available; vmmate_x86::btcpu::X87_ENV_COOKIE, x86-x87-context.md) */
#define XT_CTX_X87_COOKIE 720

/* offsets inside asm strings: "#" XT_STR(XT_OFF_...) */
#define XT_STR2(x) #x
#define XT_STR(x) XT_STR2(x)

#define XT_NATIVE 1   /* guest reached ARM64EC code at rip */
#define XT_FAULT  2   /* raise exit_arg (NTSTATUS) at rip */
#define XT_YIELD  3   /* drain the cross-process work list, then run again */

#define XT_FAULT_WRITE 1
#define XT_FAULT_EXEC  2
#define XT_FAULT_FP    4   /* a float fault: fault_addr is ExceptionAddress, bits 8..9 NumberParameters, bits 32..63 MxCsr */

/* flush range[1] bit 63: a commit or reset (NotifyMemoryAlloc), dropped only where the range may
 * hold translations (vmmate_x86::jit::smc::commit_may_matter); the size is the low 63 bits */
#define XT_FLUSH_IF_CODE 0x8000000000000000ull
/* flush range[1] of FlushInstructionCache(process, NULL, 0), with range[0] = 0: the whole process
 * (vmmate_x86::jit::FLUSH_ALL). A notification's (NULL, 0) names no byte, so the API's request
 * carries its own size word */
#define XT_FLUSH_ALL 9223372036854775807ull

/* __wine_unix_call_funcs indices */
enum xt_unix_call
{
    xt_unix_process_init,
    xt_unix_thread_init,
    xt_unix_thread_term,
    xt_unix_run,
    xt_unix_flush,
    xt_unix_process_term,
    /* i386 (WoW64, xtajit.dll, pe/wowcpu.c) */
    xt_unix_wow_process_init,
    xt_unix_wow_thread_init,
    xt_unix_wow_process_term,
    /* x64 thread exit whose YMM holder never released (ThreadTerm): unregister, keep the memory */
    xt_unix_thread_term_leak,
};

struct xt_wow_process_params
{
    unsigned long long bop;         /* in: BOP (system call) address, below 4 GB */
    unsigned long long unix_op;     /* in: unix-call opcode address */
    unsigned long long run;         /* out: u64 xt_run(struct xt_thread *) */
    unsigned long long get_context; /* out: void (struct xt_thread *, I386_CONTEXT *) */
    unsigned long long set_context; /* out: void (struct xt_thread *, const I386_CONTEXT *) */
    unsigned long long flush;       /* out: void (struct xt_thread *, const u64 range[2]) */
    unsigned long long unprotect;   /* out: as xt_process_params.unprotect */
    unsigned long long image_mapped; /* out: void (u64 base): an i386 image was mapped */
    unsigned long long pf_mask;     /* out: PF_* bits for BTCpuIsProcessorFeaturePresent (bit n = PF n) */
    unsigned long long trace_pf;    /* out: void (u64 feature, u64 present) or 0 (VMMATE_X86_CPUID_TRACE) */
    unsigned long long xstate;      /* out: XSTATE features of i386 contexts (3, or 7: YMM0-7, VMMATE_X86_XSTATE=all) */
};

/* BTCpuIsProcessorFeaturePresent's private feature (x86-avx M3): i386 contexts carry YMM0-7 */
#define VMMATE_PF_XSTATE32_AVX 0x766d0002

struct xt_wow_thread_params
{
    unsigned long long teb;
    unsigned long long teb32;
    unsigned long long thread;      /* out */
};

struct xt_process_params
{
    unsigned long long ec_bitmap;
    unsigned long long kusd;
    unsigned long long direct;      /* out */
    unsigned long long run;         /* out: u64 xt_run(struct xt_thread *) */
    unsigned long long get_context; /* out: void (struct xt_thread *, CONTEXT *) */
    unsigned long long set_context; /* out: void (struct xt_thread *, const CONTEXT *) */
    unsigned long long flush;       /* out: void (struct xt_thread *, const u64 range[2]) */
    unsigned long long resolve_x64; /* in: ULONG_PTR xt_resolve_x64(ULONG_PTR x64 address) */
    unsigned long long x64_ret;     /* in: an x64 `ret` outside EC code (misaligned entries) */
    unsigned long long unprotect;   /* out: void (struct xt_thread *, const u64 range[2]) */
    unsigned long long enter;       /* in: enter_run_loop(struct xt_thread *) */
    unsigned long long serve;       /* out: u64 (struct xt_thread *, NULL): deliver a deferred suspension; 1: a context was set */
    unsigned long long pe_lo;       /* in: this PE image's range */
    unsigned long long pe_hi;
    unsigned long long pf_mask;     /* out: PF_* bits for BTCpu64IsProcessorFeaturePresent (bit n = PF n) */
    unsigned long long xstate;      /* out: XSTATE features the OS view reports (3, or 7: AVX, VMMATE_X86_XSTATE=1) */
    unsigned long long trace_pf;    /* out: void (u64 feature, u64 present) or 0 (VMMATE_X86_CPUID_TRACE) */
    unsigned long long x87_fill;    /* out: void (struct xt_thread *, CONTEXT *) or 0 (VMMATE_X86_X87_CTX=0) */
    unsigned long long x87_load;    /* out: void (struct xt_thread *, const CONTEXT *) or 0 */
    unsigned long long x87_capture; /* out: void (struct xt_thread *, CONTEXT *) or 0: the environment without a cookie */
    unsigned long long heap_abi;    /* in: ntdll's vmmate_heap_x64_abi (the x64 heap binding's descriptor) or 0 */
    unsigned long long heap_alloc;  /* in: ntdll's RtlAllocateHeap as x64 imports hold it */
    unsigned long long heap_free;   /* in: ntdll's RtlFreeHeap */
};

struct xt_thread_params
{
    unsigned long long teb;
    unsigned long long emu_stack;
    unsigned long long thread;      /* out */
};

#endif
