// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K6d: thread context views in Rust (docs/designs/k6-threads-signals.md §9).
//!
//! `NtGetContextThread`/`NtSetContextThread` on another thread (and a thread's own context while it
//! is suspended) travel through the wineserver as `struct context_data`, one per machine: the
//! native one (ARM64 here) and, for WoW64 and x64 views, the guest's. ntdll.so's
//! `context_to_server`/`context_from_server` (dlls/ntdll/unix/thread.c) convert between that
//! and the Windows `CONTEXT` layouts: i386, AMD64 (the x64 view of an ARM64EC thread), ARM and
//! ARM64, including the cross-machine cases (an i386 context kept as AMD64 and back, the FPU
//! save formats, the exception-reporting flags, AVX through `CONTEXT_EX`/`XSTATE`).
//!
//! [`to_server`] and [`from_server`] are those conversions; engine patch arm64ec/0018 routes
//! ntdll.so's through them per `VMMATE_NT_CONTEXT`: unset/0 Wine's C, 1 Rust, `verify` both (Wine's result is
//! used; a byte difference is a `context` fault rule mismatch, [`vmm_context_check`]).
//!
//! [`ec`] is the ARM64EC register mapping (an AMD64 `CONTEXT` read as `ARM64EC_NT_CONTEXT` and
//! the native ARM64 one), the same as Wine's `context_x64_to_arm`/`context_arm_to_x64`
//! (dlls/ntdll/unwind.h) that ntdll.dll's ARM64EC side runs; here as the Rust half for the
//! emulator and the own runtime (the PE side keeps Wine's until ntdll.dll has a Rust part).
//!
//! Async-signal-safe: no locks, no allocation (the suspend handler converts contexts).

use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

/// 0 Wine's conversions, 1 Rust's, 2 verify ([`super::parse_mode`] of `VMMATE_NT_CONTEXT`).
static MODE: AtomicU8 = AtomicU8::new(0);

/// Called once from `vmm_nt_install` (table 0).
pub fn set_mode(m: u8) {
    MODE.store(m, Ordering::Relaxed);
}

/// `IMAGE_FILE_MACHINE_*`.
pub mod machine {
    pub const I386: u16 = 0x014c;
    pub const AMD64: u16 = 0x8664;
    pub const ARMNT: u16 = 0x01c4;
    pub const ARM64: u16 = 0xaa64;
}

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_INVALID_PARAMETER: u32 = 0xc000_000d;

/// `CONTEXT_*` flag bits below the architecture bit (x86: i386 and AMD64).
pub mod x86f {
    pub const CONTROL: u32 = 0x01;
    pub const INTEGER: u32 = 0x02;
    pub const SEGMENTS: u32 = 0x04;
    pub const FLOATING_POINT: u32 = 0x08;
    pub const DEBUG_REGISTERS: u32 = 0x10;
    /// i386 only.
    pub const EXTENDED_REGISTERS: u32 = 0x20;
    pub const XSTATE: u32 = 0x40;
}
/// `CONTEXT_*` flag bits below the architecture bit (ARM and ARM64).
pub mod armf {
    pub const CONTROL: u32 = 0x01;
    pub const INTEGER: u32 = 0x02;
    pub const FLOATING_POINT: u32 = 0x04;
    pub const DEBUG_REGISTERS: u32 = 0x08;
    /// ARM64 only.
    pub const X18: u32 = 0x10;
}
pub const CONTEXT_I386: u32 = 0x0001_0000;
pub const CONTEXT_AMD64: u32 = 0x0010_0000;
pub const CONTEXT_ARM: u32 = 0x0020_0000;
pub const CONTEXT_ARM64: u32 = 0x0040_0000;
pub const CONTEXT_EXCEPTION_ACTIVE: u32 = 0x0800_0000;
pub const CONTEXT_SERVICE_ACTIVE: u32 = 0x1000_0000;
pub const CONTEXT_UNWOUND_TO_CALL: u32 = 0x2000_0000;
pub const CONTEXT_EXCEPTION_REQUEST: u32 = 0x4000_0000;
pub const CONTEXT_EXCEPTION_REPORTING: u32 = 0x8000_0000;

/// `I386_FLOATING_SAVE_AREA`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FloatSave {
    pub control_word: u32,
    pub status_word: u32,
    pub tag_word: u32,
    pub error_offset: u32,
    pub error_selector: u32,
    pub data_offset: u32,
    pub data_selector: u32,
    pub register_area: [u8; 80],
    pub cr0_npx_state: u32,
}

impl Default for FloatSave {
    fn default() -> FloatSave {
        FloatSave {
            control_word: 0,
            status_word: 0,
            tag_word: 0,
            error_offset: 0,
            error_selector: 0,
            data_offset: 0,
            data_selector: 0,
            register_area: [0; 80],
            cr0_npx_state: 0,
        }
    }
}

/// `I386_CONTEXT` (the WoW64 view).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct I386Context {
    pub context_flags: u32,
    pub dr0: u32,
    pub dr1: u32,
    pub dr2: u32,
    pub dr3: u32,
    pub dr6: u32,
    pub dr7: u32,
    pub float_save: FloatSave,
    pub seg_gs: u32,
    pub seg_fs: u32,
    pub seg_es: u32,
    pub seg_ds: u32,
    pub edi: u32,
    pub esi: u32,
    pub ebx: u32,
    pub edx: u32,
    pub ecx: u32,
    pub eax: u32,
    pub ebp: u32,
    pub eip: u32,
    pub seg_cs: u32,
    pub eflags: u32,
    pub esp: u32,
    pub seg_ss: u32,
    pub extended_registers: [u8; 512],
}

/// `M128A`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct M128a {
    pub low: u64,
    pub high: u64,
}

/// `XSAVE_FORMAT` / `XMM_SAVE_AREA32` (the AMD64 context's `FltSave`; i386's `ExtendedRegisters`).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct XsaveFormat {
    pub control_word: u16,
    pub status_word: u16,
    pub tag_word: u8,
    pub reserved1: u8,
    pub error_opcode: u16,
    pub error_offset: u32,
    pub error_selector: u16,
    pub reserved2: u16,
    pub data_offset: u32,
    pub data_selector: u16,
    pub reserved3: u16,
    pub mx_csr: u32,
    pub mx_csr_mask: u32,
    pub float_registers: [M128a; 8],
    pub xmm_registers: [M128a; 16],
    pub reserved4: [u8; 96],
}

/// `AMD64_CONTEXT` (also read as `ARM64EC_NT_CONTEXT`, [`ec`]).
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Amd64Context {
    pub p_home: [u64; 6],
    pub context_flags: u32,
    pub mx_csr: u32,
    pub seg_cs: u16,
    pub seg_ds: u16,
    pub seg_es: u16,
    pub seg_fs: u16,
    pub seg_gs: u16,
    pub seg_ss: u16,
    pub eflags: u32,
    pub dr0: u64,
    pub dr1: u64,
    pub dr2: u64,
    pub dr3: u64,
    pub dr6: u64,
    pub dr7: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub flt_save: XsaveFormat,
    pub vector_register: [M128a; 26],
    pub vector_control: u64,
    pub debug_control: u64,
    pub last_branch_to_rip: u64,
    pub last_branch_from_rip: u64,
    pub last_exception_to_rip: u64,
    pub last_exception_from_rip: u64,
}

/// `ARM64_NT_NEON128`.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Neon128 {
    pub low: u64,
    pub high: u64,
}

/// `ARM64_NT_CONTEXT`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Arm64Context {
    pub context_flags: u32,
    pub cpsr: u32,
    pub x: [u64; 29],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    pub pc: u64,
    pub v: [Neon128; 32],
    pub fpcr: u32,
    pub fpsr: u32,
    pub bcr: [u32; 8],
    pub bvr: [u64; 8],
    pub wcr: [u32; 2],
    pub wvr: [u64; 2],
}

/// `ARM_CONTEXT` (32-bit ARM WoW64; kept for the full conversion table).
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct ArmContext {
    pub context_flags: u32,
    pub r: [u32; 13],
    pub sp: u32,
    pub lr: u32,
    pub pc: u32,
    pub cpsr: u32,
    pub fpscr: u32,
    pub padding: u32,
    pub d: [u64; 32],
    pub bvr: [u32; 8],
    pub bcr: [u32; 8],
    pub wvr: [u32; 1],
    pub wcr: [u32; 1],
    pub padding2: [u32; 2],
}

const _: () = {
    assert!(size_of::<FloatSave>() == 112);
    assert!(size_of::<I386Context>() == 0x2cc);
    assert!(offset_of!(I386Context, seg_gs) == 0x8c);
    assert!(offset_of!(I386Context, extended_registers) == 0xcc);
    assert!(size_of::<XsaveFormat>() == 512);
    assert!(offset_of!(XsaveFormat, float_registers) == 0x20);
    assert!(size_of::<Amd64Context>() == 0x4d0);
    assert!(offset_of!(Amd64Context, eflags) == 0x44);
    assert!(offset_of!(Amd64Context, rax) == 0x78);
    assert!(offset_of!(Amd64Context, flt_save) == 0x100);
    assert!(offset_of!(Amd64Context, vector_register) == 0x300);
    assert!(size_of::<Arm64Context>() == 0x390);
    assert!(offset_of!(Arm64Context, fp) == 0xf0);
    assert!(offset_of!(Arm64Context, v) == 0x110);
    assert!(offset_of!(Arm64Context, bcr) == 0x318);
    assert!(offset_of!(Arm64Context, wvr) == 0x380);
    assert!(size_of::<ArmContext>() == 0x1a0);
    assert!(offset_of!(ArmContext, d) == 0x50);
    assert!(offset_of!(ArmContext, bvr) == 0x150);
};

/// `sizeof(CONTEXT_EX)` in a 64-bit ntdll.so (three chunks + the `_WIN64` alignment word).
pub const CONTEXT_EX_SIZE: usize = 32;
/// `CONTEXT_EX.XState.Offset` (relative to the `CONTEXT_EX`).
const CEX_XSTATE_OFFSET: usize = 16;
/// `XSTATE`: Mask, CompactionMask, Reserved[6], then the 256-byte `YmmContext`.
const XS_MASK: usize = 0;
const XS_COMPACTION: usize = 8;
const XS_YMM: usize = 64;
pub const XSTATE_SIZE: usize = 64 + 256;

/// `struct context_data` (include/wine/server_protocol.h) as bytes: its members are unions per
/// machine, so the conversions write them at the offsets below (checked by C_ASSERTs in the
/// lane patch).
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct ContextData(pub [u8; ContextData::SIZE]);

impl ContextData {
    pub const SIZE: usize = 0x6b8;
    pub const MACHINE: usize = 0;
    pub const FLAGS: usize = 4;
    pub const CTL: usize = 0x8;
    pub const INT: usize = 0x28;
    pub const SEG: usize = 0x120;
    pub const FP: usize = 0x130;
    pub const DBG: usize = 0x338;
    pub const EXT: usize = 0x3b0;
    pub const EXEC: usize = 0x5b0;
    pub const YMM: usize = 0x5b8;

    pub const fn zeroed() -> ContextData {
        ContextData([0; Self::SIZE])
    }
    pub fn r32(&self, off: usize) -> u32 {
        u32::from_ne_bytes(self.0[off..off + 4].try_into().unwrap_or([0; 4]))
    }
    pub fn r64(&self, off: usize) -> u64 {
        u64::from_ne_bytes(self.0[off..off + 8].try_into().unwrap_or([0; 8]))
    }
    pub fn w32(&mut self, off: usize, v: u32) {
        self.0[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    }
    pub fn w64(&mut self, off: usize, v: u64) {
        self.0[off..off + 8].copy_from_slice(&v.to_ne_bytes());
    }
    pub fn bytes(&self, off: usize, n: usize) -> &[u8] {
        &self.0[off..off + n]
    }
    pub fn put(&mut self, off: usize, b: &[u8]) {
        self.0[off..off + b.len()].copy_from_slice(b);
    }
    pub fn machine(&self) -> u32 {
        self.r32(Self::MACHINE)
    }
    pub fn flags(&self) -> u32 {
        self.r32(Self::FLAGS)
    }
    fn or_flags(&mut self, f: u32) {
        let v = self.flags() | f;
        self.w32(Self::FLAGS, v);
    }
}

/// `SERVER_CTX_*`.
pub mod sctx {
    pub const CONTROL: u32 = 0x01;
    pub const INTEGER: u32 = 0x02;
    pub const SEGMENTS: u32 = 0x04;
    pub const FLOATING_POINT: u32 = 0x08;
    pub const DEBUG_REGISTERS: u32 = 0x10;
    pub const EXTENDED_REGISTERS: u32 = 0x20;
    pub const YMM_REGISTERS: u32 = 0x40;
    pub const EXEC_SPACE: u32 = 0x80;
}
/// `enum context_exec_space`.
const EXEC_SPACE_USERMODE: u32 = 0;
const EXEC_SPACE_SYSCALL: u32 = 1;
const EXEC_SPACE_EXCEPTION: u32 = 2;

// server sub-offsets, per union member
mod so {
    use super::ContextData as D;
    // ctl
    pub const I_EIP: usize = D::CTL;
    pub const I_EBP: usize = D::CTL + 4;
    pub const I_ESP: usize = D::CTL + 8;
    pub const I_EFLAGS: usize = D::CTL + 12;
    pub const I_CS: usize = D::CTL + 16;
    pub const I_SS: usize = D::CTL + 20;
    pub const X_RIP: usize = D::CTL;
    pub const X_RSP: usize = D::CTL + 8;
    pub const X_CS: usize = D::CTL + 16;
    pub const X_SS: usize = D::CTL + 20;
    pub const X_FLAGS: usize = D::CTL + 24;
    pub const A_SP: usize = D::CTL;
    pub const A_LR: usize = D::CTL + 4;
    pub const A_PC: usize = D::CTL + 8;
    pub const A_CPSR: usize = D::CTL + 12;
    pub const A64_SP: usize = D::CTL;
    pub const A64_PC: usize = D::CTL + 8;
    pub const A64_PSTATE: usize = D::CTL + 16;
    // integer
    pub const I_EAX: usize = D::INT;
    pub const I_EBX: usize = D::INT + 4;
    pub const I_ECX: usize = D::INT + 8;
    pub const I_EDX: usize = D::INT + 12;
    pub const I_ESI: usize = D::INT + 16;
    pub const I_EDI: usize = D::INT + 20;
    /// rax rbx rcx rdx rbp rsi rdi r8..r15
    pub const fn x_int(i: usize) -> usize {
        D::INT + 8 * i
    }
    pub const fn a_r(i: usize) -> usize {
        D::INT + 4 * i
    }
    pub const fn a64_x(i: usize) -> usize {
        D::INT + 8 * i
    }
    // seg (same for i386 and x86_64)
    pub const DS: usize = D::SEG;
    pub const ES: usize = D::SEG + 4;
    pub const FS: usize = D::SEG + 8;
    pub const GS: usize = D::SEG + 12;
    // fp
    pub const I_CTRL: usize = D::FP;
    pub const I_STATUS: usize = D::FP + 4;
    pub const I_TAG: usize = D::FP + 8;
    pub const I_ERR_OFF: usize = D::FP + 12;
    pub const I_ERR_SEL: usize = D::FP + 16;
    pub const I_DATA_OFF: usize = D::FP + 20;
    pub const I_DATA_SEL: usize = D::FP + 24;
    pub const I_CR0NPX: usize = D::FP + 28;
    pub const I_REGS: usize = D::FP + 32;
    pub const X_FPREGS: usize = D::FP;
    pub const A_FPSCR: usize = D::FP + 256;
    pub const A64_FPCR: usize = D::FP + 512;
    pub const A64_FPSR: usize = D::FP + 516;
    // debug
    pub const fn i_dr(i: usize) -> usize {
        D::DBG + 4 * i
    }
    pub const fn x_dr(i: usize) -> usize {
        D::DBG + 8 * i
    }
    pub const A_BVR: usize = D::DBG;
    pub const A_BCR: usize = D::DBG + 32;
    pub const A_WVR: usize = D::DBG + 64;
    pub const A_WCR: usize = D::DBG + 68;
    pub const A64_BVR: usize = D::DBG;
    pub const A64_WVR: usize = D::DBG + 64;
    pub const A64_BCR: usize = D::DBG + 80;
    pub const A64_WCR: usize = D::DBG + 112;
}

fn as_bytes<T>(v: &T) -> &[u8] {
    // SAFETY: the context types are plain integers and byte arrays without padding.
    unsafe { core::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }
}

/// `fpux_to_fpu`: the standard i386 FPU area from an `XSAVE_FORMAT`.
pub fn fpux_to_fpu(fpux: &XsaveFormat) -> FloatSave {
    let mut fpu = FloatSave {
        control_word: fpux.control_word as u32,
        status_word: fpux.status_word as u32,
        error_offset: fpux.error_offset,
        error_selector: fpux.error_selector as u32 | ((fpux.error_opcode as u32) << 16),
        data_offset: fpux.data_offset,
        data_selector: fpux.data_selector as u32,
        cr0_npx_state: fpux.status_word as u32 | 0xffff_0000,
        tag_word: 0xffff_0000,
        register_area: [0; 80],
    };
    let stack_top = (fpux.status_word as u32 >> 11) & 7;
    for i in 0..8 {
        let r = &fpux.float_registers[i];
        let mut ten = [0u8; 16];
        ten[..8].copy_from_slice(&r.low.to_ne_bytes());
        ten[8..].copy_from_slice(&r.high.to_ne_bytes());
        fpu.register_area[10 * i..10 * i + 10].copy_from_slice(&ten[..10]);
        let tag: u32 = if fpux.tag_word & (1 << i) == 0 {
            3 // empty
        } else {
            let reg = &fpux.float_registers[(i.wrapping_sub(stack_top as usize)) & 7];
            if reg.high & 0x7fff == 0x7fff {
                2 // special
            } else if reg.high & 0x7fff == 0 {
                if reg.low != 0 { 2 } else { 1 }
            } else if reg.low >> 63 != 0 {
                0 // valid
            } else {
                2
            }
        };
        fpu.tag_word |= tag << (2 * i);
    }
    fpu
}

/// `fpu_to_fpux`: fills the x87 part of an `XSAVE_FORMAT` (the rest stays) from the standard area.
pub fn fpu_to_fpux(fpux: &mut XsaveFormat, fpu: &FloatSave) {
    fpux.control_word = fpu.control_word as u16;
    fpux.status_word = fpu.status_word as u16;
    fpux.error_offset = fpu.error_offset;
    fpux.error_selector = fpu.error_selector as u16;
    fpux.error_opcode = (fpu.error_selector >> 16) as u16;
    fpux.data_offset = fpu.data_offset;
    fpux.data_selector = fpu.data_selector as u16;
    fpux.tag_word = 0;
    for i in 0..8 {
        if (fpu.tag_word >> (i * 2)) & 3 != 3 {
            fpux.tag_word |= 1 << i;
        }
        let r = &mut fpux.float_registers[i];
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&r.low.to_ne_bytes());
        b[8..].copy_from_slice(&r.high.to_ne_bytes());
        b[..10].copy_from_slice(&fpu.register_area[10 * i..10 * i + 10]);
        r.low = u64::from_ne_bytes(b[..8].try_into().unwrap_or([0; 8]));
        r.high = u64::from_ne_bytes(b[8..].try_into().unwrap_or([0; 8]));
    }
}

fn exception_request_flags_to_server(to: &mut ContextData, context_flags: u32) {
    if context_flags & CONTEXT_EXCEPTION_REPORTING == 0 {
        return;
    }
    to.or_flags(sctx::EXEC_SPACE);
    let space = if context_flags & CONTEXT_SERVICE_ACTIVE != 0 {
        EXEC_SPACE_SYSCALL
    } else if context_flags & CONTEXT_EXCEPTION_ACTIVE != 0 {
        EXEC_SPACE_EXCEPTION
    } else {
        EXEC_SPACE_USERMODE
    };
    to.w32(ContextData::EXEC, space);
}

fn exception_request_flags_from_server(context_flags: &mut u32, from: &ContextData) {
    if *context_flags & CONTEXT_EXCEPTION_REQUEST == 0 || from.flags() & sctx::EXEC_SPACE == 0 {
        return;
    }
    *context_flags = (*context_flags & !(CONTEXT_SERVICE_ACTIVE | CONTEXT_EXCEPTION_ACTIVE))
        | CONTEXT_EXCEPTION_REPORTING;
    match from.r32(ContextData::EXEC) {
        EXEC_SPACE_SYSCALL => *context_flags |= CONTEXT_SERVICE_ACTIVE,
        EXEC_SPACE_EXCEPTION => *context_flags |= CONTEXT_EXCEPTION_ACTIVE,
        _ => {}
    }
}

/// The `XSTATE` of a context whose `CONTEXT_EX` follows it at `cex`.
///
/// # Safety
/// `cex` points to a readable `CONTEXT_EX` whose XState chunk is readable (writable for `_mut`).
unsafe fn xstate_ptr(cex: *const u8) -> *mut u8 {
    // SAFETY: caller contract.
    unsafe {
        let off = core::ptr::read_unaligned(cex.add(CEX_XSTATE_OFFSET).cast::<i32>());
        cex.offset(off as isize).cast_mut()
    }
}

/// # Safety
/// As [`xstate_ptr`].
unsafe fn xstate_to_server(to: &mut ContextData, cex: *const u8) {
    // SAFETY: caller contract.
    unsafe {
        let xs = xstate_ptr(cex);
        let compaction = core::ptr::read_unaligned(xs.add(XS_COMPACTION).cast::<u64>());
        if compaction != 0 && compaction & 4 == 0 {
            return;
        }
        to.or_flags(sctx::YMM_REGISTERS);
        let mask = core::ptr::read_unaligned(xs.add(XS_MASK).cast::<u64>());
        if mask & 4 != 0 {
            let ymm = core::slice::from_raw_parts(xs.add(XS_YMM), 256);
            to.put(ContextData::YMM, ymm);
        }
    }
}

/// # Safety
/// As [`xstate_ptr`], writable.
unsafe fn xstate_from_server(cex: *mut u8, from: &ContextData) {
    // SAFETY: caller contract.
    unsafe {
        let xs = xstate_ptr(cex);
        let pm = xs.add(XS_MASK).cast::<u64>();
        let pc = xs.add(XS_COMPACTION).cast::<u64>();
        core::ptr::write_unaligned(pm, core::ptr::read_unaligned(pm) & !4);
        let mut compaction = core::ptr::read_unaligned(pc);
        if compaction != 0 {
            compaction &= !3;
            core::ptr::write_unaligned(pc, compaction);
            if compaction & 4 == 0 {
                return;
            }
        }
        let ymm = from.bytes(ContextData::YMM, 256);
        if ymm.iter().any(|&b| b != 0) {
            core::ptr::copy_nonoverlapping(ymm.as_ptr(), xs.add(XS_YMM), 256);
            core::ptr::write_unaligned(pm, core::ptr::read_unaligned(pm) | 4);
        }
    }
}

/// Runs `f` on the context at `p`: by reference when it is aligned, else on a copy.
///
/// # Safety
/// `p` points to a readable `T` that nobody writes meanwhile.
#[inline(always)]
unsafe fn with_ref<T: Copy, R>(p: *const u8, f: impl FnOnce(&T) -> R) -> R {
    if (p as usize).is_multiple_of(core::mem::align_of::<T>()) {
        // SAFETY: caller contract; aligned.
        f(unsafe { &*p.cast::<T>() })
    } else {
        // SAFETY: caller contract.
        f(&unsafe { core::ptr::read_unaligned(p.cast::<T>()) })
    }
}

/// `context_to_server`: `src` (a context of `from_machine`) as the server's `to_machine` record.
///
/// # Safety
/// `src` points to a readable context of `from_machine`; with its XSTATE flag set, a
/// `CONTEXT_EX` follows it and its XState chunk is readable.
pub unsafe fn to_server(
    to: &mut ContextData,
    to_machine: u16,
    src: *const u8,
    from_machine: u16,
) -> u32 {
    use machine::*;
    *to = ContextData::zeroed();
    to.w32(ContextData::MACHINE, to_machine as u32);
    match (from_machine, to_machine) {
        (I386, I386) | (I386, AMD64) => {
            // SAFETY: caller contract (an i386 context).
            let flags = unsafe {
                with_ref(src, |from: &I386Context| {
                    let flags = from.context_flags & !CONTEXT_I386;
                    if to_machine == I386 {
                        i386_to_server_i386(to, from, flags);
                    } else {
                        i386_to_server_amd64(to, from, flags);
                    }
                    flags
                })
            };
            if flags & x86f::XSTATE != 0 {
                // SAFETY: caller contract (CONTEXT_EX after the context).
                unsafe { xstate_to_server(to, src.add(size_of::<I386Context>())) };
            }
            exception_request_flags_to_server(to, flags);
            STATUS_SUCCESS
        }
        (AMD64, AMD64) | (AMD64, I386) => {
            // SAFETY: caller contract (an AMD64 context).
            let flags = unsafe {
                with_ref(src, |from: &Amd64Context| {
                    let flags = from.context_flags & !CONTEXT_AMD64;
                    if to_machine == AMD64 {
                        amd64_to_server_amd64(to, from, flags);
                    } else {
                        amd64_to_server_i386(to, from, flags);
                    }
                    flags
                })
            };
            if flags & x86f::XSTATE != 0 {
                // SAFETY: caller contract.
                unsafe { xstate_to_server(to, src.add(size_of::<Amd64Context>())) };
            }
            exception_request_flags_to_server(to, flags);
            STATUS_SUCCESS
        }
        (ARMNT, ARMNT) => {
            // SAFETY: caller contract (an ARM context).
            let flags = unsafe {
                with_ref(src, |from: &ArmContext| {
                    let flags = from.context_flags & !CONTEXT_ARM;
                    arm_to_server(to, from, flags);
                    flags
                })
            };
            exception_request_flags_to_server(to, flags);
            STATUS_SUCCESS
        }
        (ARM64, ARM64) => {
            // SAFETY: caller contract (an ARM64 context).
            let flags = unsafe {
                with_ref(src, |from: &Arm64Context| {
                    let flags = from.context_flags & !CONTEXT_ARM64;
                    arm64_to_server(to, from, flags);
                    flags
                })
            };
            exception_request_flags_to_server(to, flags);
            STATUS_SUCCESS
        }
        (ARM64, I386) | (I386, ARM64) => STATUS_SUCCESS,
        _ => STATUS_INVALID_PARAMETER,
    }
}

fn i386_to_server_i386(to: &mut ContextData, f: &I386Context, flags: u32) {
    if flags & x86f::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w32(so::I_EBP, f.ebp);
        to.w32(so::I_ESP, f.esp);
        to.w32(so::I_EIP, f.eip);
        to.w32(so::I_CS, f.seg_cs);
        to.w32(so::I_SS, f.seg_ss);
        to.w32(so::I_EFLAGS, f.eflags);
    }
    if flags & x86f::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        to.w32(so::I_EAX, f.eax);
        to.w32(so::I_EBX, f.ebx);
        to.w32(so::I_ECX, f.ecx);
        to.w32(so::I_EDX, f.edx);
        to.w32(so::I_ESI, f.esi);
        to.w32(so::I_EDI, f.edi);
    }
    if flags & x86f::SEGMENTS != 0 {
        to.or_flags(sctx::SEGMENTS);
        seg_to(to, f.seg_ds, f.seg_es, f.seg_fs, f.seg_gs);
    }
    if flags & x86f::FLOATING_POINT != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        fpu_to_server(to, &f.float_save);
    }
    if flags & x86f::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for (i, v) in [f.dr0, f.dr1, f.dr2, f.dr3, f.dr6, f.dr7]
            .into_iter()
            .enumerate()
        {
            to.w32(so::i_dr(i), v);
        }
    }
    if flags & x86f::EXTENDED_REGISTERS != 0 {
        to.or_flags(sctx::EXTENDED_REGISTERS);
        to.put(ContextData::EXT, &f.extended_registers);
    }
}

fn i386_to_server_amd64(to: &mut ContextData, f: &I386Context, flags: u32) {
    if flags & x86f::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w64(so::X_RSP, f.esp as u64);
        to.w64(so::X_RIP, f.eip as u64);
        to.w32(so::X_CS, f.seg_cs);
        to.w32(so::X_SS, f.seg_ss);
        to.w32(so::X_FLAGS, f.eflags);
        to.w64(so::x_int(4), f.ebp as u64);
    }
    if flags & x86f::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        to.w64(so::x_int(0), f.eax as u64);
        to.w64(so::x_int(1), f.ebx as u64);
        to.w64(so::x_int(2), f.ecx as u64);
        to.w64(so::x_int(3), f.edx as u64);
        to.w64(so::x_int(5), f.esi as u64);
        to.w64(so::x_int(6), f.edi as u64);
    }
    if flags & x86f::SEGMENTS != 0 {
        to.or_flags(sctx::SEGMENTS);
        seg_to(to, f.seg_ds, f.seg_es, f.seg_fs, f.seg_gs);
    }
    if flags & x86f::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for (i, v) in [f.dr0, f.dr1, f.dr2, f.dr3, f.dr6, f.dr7]
            .into_iter()
            .enumerate()
        {
            to.w64(so::x_dr(i), v as u64);
        }
    }
    if flags & x86f::EXTENDED_REGISTERS != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        to.put(so::X_FPREGS, &f.extended_registers);
    } else if flags & x86f::FLOATING_POINT != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        let mut fx = read_xsave(to.bytes(so::X_FPREGS, 512));
        fpu_to_fpux(&mut fx, &f.float_save);
        to.put(so::X_FPREGS, as_bytes(&fx));
    }
}

fn amd64_to_server_amd64(to: &mut ContextData, f: &Amd64Context, flags: u32) {
    if flags & x86f::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w64(so::X_RIP, f.rip);
        to.w64(so::X_RSP, f.rsp);
        to.w32(so::X_CS, f.seg_cs as u32);
        to.w32(so::X_SS, f.seg_ss as u32);
        to.w32(so::X_FLAGS, f.eflags);
    }
    if flags & x86f::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        let r = [
            f.rax, f.rbx, f.rcx, f.rdx, f.rbp, f.rsi, f.rdi, f.r8, f.r9, f.r10, f.r11, f.r12,
            f.r13, f.r14, f.r15,
        ];
        for (i, v) in r.into_iter().enumerate() {
            to.w64(so::x_int(i), v);
        }
    }
    if flags & x86f::SEGMENTS != 0 {
        to.or_flags(sctx::SEGMENTS);
        seg_to(
            to,
            f.seg_ds as u32,
            f.seg_es as u32,
            f.seg_fs as u32,
            f.seg_gs as u32,
        );
    }
    if flags & x86f::FLOATING_POINT != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        to.put(so::X_FPREGS, as_bytes(&f.flt_save));
    }
    if flags & x86f::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for (i, v) in [f.dr0, f.dr1, f.dr2, f.dr3, f.dr6, f.dr7]
            .into_iter()
            .enumerate()
        {
            to.w64(so::x_dr(i), v);
        }
    }
}

fn amd64_to_server_i386(to: &mut ContextData, f: &Amd64Context, flags: u32) {
    if flags & x86f::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w32(so::I_EIP, f.rip as u32);
        to.w32(so::I_ESP, f.rsp as u32);
        to.w32(so::I_CS, f.seg_cs as u32);
        to.w32(so::I_SS, f.seg_ss as u32);
        to.w32(so::I_EFLAGS, f.eflags);
    }
    if flags & x86f::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        to.w32(so::I_EAX, f.rax as u32);
        to.w32(so::I_ECX, f.rcx as u32);
        to.w32(so::I_EDX, f.rdx as u32);
        to.w32(so::I_EBX, f.rbx as u32);
        to.w32(so::I_ESI, f.rsi as u32);
        to.w32(so::I_EDI, f.rdi as u32);
        // Wine keeps ebp in the control part (it is CONTEXT_I386_CONTROL there)
        to.w32(so::I_EBP, f.rbp as u32);
    }
    if flags & x86f::SEGMENTS != 0 {
        to.or_flags(sctx::SEGMENTS);
        seg_to(
            to,
            f.seg_ds as u32,
            f.seg_es as u32,
            f.seg_fs as u32,
            f.seg_gs as u32,
        );
    }
    if flags & x86f::FLOATING_POINT != 0 {
        to.or_flags(sctx::EXTENDED_REGISTERS | sctx::FLOATING_POINT);
        to.put(ContextData::EXT, as_bytes(&f.flt_save));
        let fpu = fpux_to_fpu(&f.flt_save);
        fpu_to_server(to, &fpu);
    }
    if flags & x86f::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for (i, v) in [f.dr0, f.dr1, f.dr2, f.dr3, f.dr6, f.dr7]
            .into_iter()
            .enumerate()
        {
            to.w32(so::i_dr(i), v as u32);
        }
    }
}

fn arm_to_server(to: &mut ContextData, f: &ArmContext, flags: u32) {
    if flags & armf::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w32(so::A_SP, f.sp);
        to.w32(so::A_LR, f.lr);
        to.w32(so::A_PC, f.pc);
        to.w32(so::A_CPSR, f.cpsr);
    }
    if flags & armf::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        for (i, &v) in f.r.iter().enumerate() {
            to.w32(so::a_r(i), v);
        }
    }
    if flags & armf::FLOATING_POINT != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        for (i, &v) in f.d.iter().enumerate() {
            to.w64(ContextData::FP + 8 * i, v);
        }
        to.w32(so::A_FPSCR, f.fpscr);
    }
    if flags & armf::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for i in 0..8 {
            to.w32(so::A_BVR + 4 * i, f.bvr[i]);
            to.w32(so::A_BCR + 4 * i, f.bcr[i]);
        }
        to.w32(so::A_WVR, f.wvr[0]);
        to.w32(so::A_WCR, f.wcr[0]);
    }
}

fn arm64_to_server(to: &mut ContextData, f: &Arm64Context, flags: u32) {
    if flags & armf::CONTROL != 0 {
        to.or_flags(sctx::CONTROL);
        to.w64(so::a64_x(29), f.fp);
        to.w64(so::a64_x(30), f.lr);
        to.w64(so::A64_SP, f.sp);
        to.w64(so::A64_PC, f.pc);
        to.w64(so::A64_PSTATE, f.cpsr as u64);
    }
    if flags & armf::INTEGER != 0 {
        to.or_flags(sctx::INTEGER);
        for (i, &v) in f.x.iter().enumerate() {
            to.w64(so::a64_x(i), v);
        }
    }
    if flags & armf::FLOATING_POINT != 0 {
        to.or_flags(sctx::FLOATING_POINT);
        for (i, q) in f.v.iter().enumerate() {
            to.w64(ContextData::FP + 16 * i, q.low);
            to.w64(ContextData::FP + 16 * i + 8, q.high);
        }
        to.w32(so::A64_FPCR, f.fpcr);
        to.w32(so::A64_FPSR, f.fpsr);
    }
    if flags & armf::DEBUG_REGISTERS != 0 {
        to.or_flags(sctx::DEBUG_REGISTERS);
        for i in 0..8 {
            to.w32(so::A64_BCR + 4 * i, f.bcr[i]);
            to.w64(so::A64_BVR + 8 * i, f.bvr[i]);
        }
        for i in 0..2 {
            to.w32(so::A64_WCR + 4 * i, f.wcr[i]);
            to.w64(so::A64_WVR + 8 * i, f.wvr[i]);
        }
    }
}

fn seg_to(to: &mut ContextData, ds: u32, es: u32, fs: u32, gs: u32) {
    to.w32(so::DS, ds);
    to.w32(so::ES, es);
    to.w32(so::FS, fs);
    to.w32(so::GS, gs);
}

fn fpu_to_server(to: &mut ContextData, f: &FloatSave) {
    to.w32(so::I_CTRL, f.control_word);
    to.w32(so::I_STATUS, f.status_word);
    to.w32(so::I_TAG, f.tag_word);
    to.w32(so::I_ERR_OFF, f.error_offset);
    to.w32(so::I_ERR_SEL, f.error_selector);
    to.w32(so::I_DATA_OFF, f.data_offset);
    to.w32(so::I_DATA_SEL, f.data_selector);
    to.w32(so::I_CR0NPX, f.cr0_npx_state);
    to.put(so::I_REGS, &f.register_area);
}

fn fpu_from_server(from: &ContextData) -> FloatSave {
    let mut f = FloatSave {
        control_word: from.r32(so::I_CTRL),
        status_word: from.r32(so::I_STATUS),
        tag_word: from.r32(so::I_TAG),
        error_offset: from.r32(so::I_ERR_OFF),
        error_selector: from.r32(so::I_ERR_SEL),
        data_offset: from.r32(so::I_DATA_OFF),
        data_selector: from.r32(so::I_DATA_SEL),
        cr0_npx_state: from.r32(so::I_CR0NPX),
        register_area: [0; 80],
    };
    f.register_area.copy_from_slice(from.bytes(so::I_REGS, 80));
    f
}

fn read_xsave(b: &[u8]) -> XsaveFormat {
    // SAFETY: 512 bytes (callers pass a 512-byte slice); XsaveFormat is plain data.
    unsafe { core::ptr::read_unaligned(b[..512].as_ptr().cast::<XsaveFormat>()) }
}

/// Runs `f` on the context at `p`: in place when it is aligned (ntdll's contexts are), else on a
/// copy written back.
///
/// # Safety
/// `p` points to a readable and writable `T` that nothing else accesses meanwhile.
#[inline(always)]
unsafe fn in_place<T: Copy, R>(p: *mut u8, f: impl FnOnce(&mut T) -> R) -> R {
    if (p as usize).is_multiple_of(core::mem::align_of::<T>()) {
        // SAFETY: caller contract; aligned.
        f(unsafe { &mut *p.cast::<T>() })
    } else {
        // SAFETY: caller contract.
        let mut v = unsafe { core::ptr::read_unaligned(p.cast::<T>()) };
        let r = f(&mut v);
        // SAFETY: caller contract.
        unsafe { core::ptr::write_unaligned(p.cast::<T>(), v) };
        r
    }
}

/// `context_from_server`: fills the parts of `dst` (a context of `machine`, its `ContextFlags`
/// saying which parts are wanted) that the server record `from` has.
///
/// # Safety
/// `dst` points to a writable context of `machine`; with its XSTATE flag set, a `CONTEXT_EX`
/// follows it and its XState chunk is writable.
pub unsafe fn from_server(dst: *mut u8, from: &ContextData, machine: u16) -> u32 {
    use machine::*;
    match (from.machine() as u16, machine) {
        (I386, I386) | (AMD64, I386) => {
            // SAFETY: caller contract (an i386 context).
            let to_flags = unsafe {
                in_place(dst, |to: &mut I386Context| {
                    let to_flags = to.context_flags & !CONTEXT_I386;
                    if from.machine() as u16 == I386 {
                        i386_from_server_i386(to, from, to_flags);
                    } else {
                        i386_from_server_amd64(to, from, to_flags);
                    }
                    exception_request_flags_from_server(&mut to.context_flags, from);
                    to_flags
                })
            };
            if from.flags() & sctx::YMM_REGISTERS != 0 && to_flags & x86f::XSTATE != 0 {
                // SAFETY: caller contract (CONTEXT_EX after the context).
                unsafe { xstate_from_server(dst.add(size_of::<I386Context>()), from) };
            }
            STATUS_SUCCESS
        }
        (AMD64, AMD64) | (I386, AMD64) => {
            // SAFETY: caller contract (an AMD64 context).
            let to_flags = unsafe {
                in_place(dst, |to: &mut Amd64Context| {
                    let to_flags = to.context_flags & !CONTEXT_AMD64;
                    if from.machine() as u16 == AMD64 {
                        amd64_from_server_amd64(to, from, to_flags);
                    } else {
                        amd64_from_server_i386(to, from, to_flags);
                    }
                    exception_request_flags_from_server(&mut to.context_flags, from);
                    to_flags
                })
            };
            if from.flags() & sctx::YMM_REGISTERS != 0 && to_flags & x86f::XSTATE != 0 {
                // SAFETY: caller contract.
                unsafe { xstate_from_server(dst.add(size_of::<Amd64Context>()), from) };
            }
            STATUS_SUCCESS
        }
        (ARMNT, ARMNT) => {
            // SAFETY: caller contract (an ARM context).
            unsafe { in_place(dst, |to: &mut ArmContext| arm_from_server(to, from)) };
            STATUS_SUCCESS
        }
        (ARM64, ARM64) => {
            // SAFETY: caller contract (an ARM64 context).
            unsafe { in_place(dst, |to: &mut Arm64Context| arm64_from_server(to, from)) };
            STATUS_SUCCESS
        }
        (ARM64, I386) => {
            // engine patch 0126: a WoW64 thread's exception reporting state is in its native record
            // SAFETY: caller contract (an i386 context; only ContextFlags is touched).
            unsafe {
                let p = dst.cast::<u32>();
                let mut f = core::ptr::read_unaligned(p);
                exception_request_flags_from_server(&mut f, from);
                core::ptr::write_unaligned(p, f);
            }
            STATUS_SUCCESS
        }
        (I386, ARM64) => STATUS_SUCCESS,
        _ => STATUS_INVALID_PARAMETER,
    }
}

fn i386_from_server_i386(to: &mut I386Context, from: &ContextData, to_flags: u32) {
    let ff = from.flags();
    if ff & sctx::CONTROL != 0 && to_flags & x86f::CONTROL != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::CONTROL;
        to.ebp = from.r32(so::I_EBP);
        to.esp = from.r32(so::I_ESP);
        to.eip = from.r32(so::I_EIP);
        to.seg_cs = from.r32(so::I_CS);
        to.seg_ss = from.r32(so::I_SS);
        to.eflags = from.r32(so::I_EFLAGS);
    }
    if ff & sctx::INTEGER != 0 && to_flags & x86f::INTEGER != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::INTEGER;
        to.eax = from.r32(so::I_EAX);
        to.ebx = from.r32(so::I_EBX);
        to.ecx = from.r32(so::I_ECX);
        to.edx = from.r32(so::I_EDX);
        to.esi = from.r32(so::I_ESI);
        to.edi = from.r32(so::I_EDI);
    }
    if ff & sctx::SEGMENTS != 0 && to_flags & x86f::SEGMENTS != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::SEGMENTS;
        seg_from_i386(to, from);
    }
    if ff & sctx::FLOATING_POINT != 0 && to_flags & x86f::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::FLOATING_POINT;
        to.float_save = fpu_from_server(from);
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & x86f::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::DEBUG_REGISTERS;
        to.dr0 = from.r32(so::i_dr(0));
        to.dr1 = from.r32(so::i_dr(1));
        to.dr2 = from.r32(so::i_dr(2));
        to.dr3 = from.r32(so::i_dr(3));
        to.dr6 = from.r32(so::i_dr(4));
        to.dr7 = from.r32(so::i_dr(5));
    }
    if ff & sctx::EXTENDED_REGISTERS != 0 && to_flags & x86f::EXTENDED_REGISTERS != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::EXTENDED_REGISTERS;
        to.extended_registers
            .copy_from_slice(from.bytes(ContextData::EXT, 512));
    }
}

fn i386_from_server_amd64(to: &mut I386Context, from: &ContextData, to_flags: u32) {
    let ff = from.flags();
    if ff & sctx::CONTROL != 0 && to_flags & x86f::CONTROL != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::CONTROL;
        to.esp = from.r64(so::X_RSP) as u32;
        to.eip = from.r64(so::X_RIP) as u32;
        to.seg_cs = from.r32(so::X_CS);
        to.seg_ss = from.r32(so::X_SS);
        to.eflags = from.r32(so::X_FLAGS);
    }
    if ff & sctx::INTEGER != 0 && to_flags & x86f::INTEGER != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::INTEGER;
        to.eax = from.r64(so::x_int(0)) as u32;
        to.ebx = from.r64(so::x_int(1)) as u32;
        to.ecx = from.r64(so::x_int(2)) as u32;
        to.edx = from.r64(so::x_int(3)) as u32;
        to.esi = from.r64(so::x_int(5)) as u32;
        to.edi = from.r64(so::x_int(6)) as u32;
    }
    if ff & sctx::INTEGER != 0 && to_flags & x86f::CONTROL != 0 {
        to.ebp = from.r64(so::x_int(4)) as u32;
    }
    if ff & sctx::SEGMENTS != 0 && to_flags & x86f::SEGMENTS != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::SEGMENTS;
        seg_from_i386(to, from);
    }
    if ff & sctx::FLOATING_POINT != 0 {
        if to_flags & x86f::EXTENDED_REGISTERS != 0 {
            to.context_flags |= CONTEXT_I386 | x86f::EXTENDED_REGISTERS;
            to.extended_registers
                .copy_from_slice(from.bytes(so::X_FPREGS, 512));
        }
        if to_flags & x86f::FLOATING_POINT != 0 {
            to.context_flags |= CONTEXT_I386 | x86f::FLOATING_POINT;
            to.float_save = fpux_to_fpu(&read_xsave(from.bytes(so::X_FPREGS, 512)));
        }
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & x86f::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_I386 | x86f::DEBUG_REGISTERS;
        to.dr0 = from.r64(so::x_dr(0)) as u32;
        to.dr1 = from.r64(so::x_dr(1)) as u32;
        to.dr2 = from.r64(so::x_dr(2)) as u32;
        to.dr3 = from.r64(so::x_dr(3)) as u32;
        to.dr6 = from.r64(so::x_dr(4)) as u32;
        to.dr7 = from.r64(so::x_dr(5)) as u32;
    }
}

fn seg_from_i386(to: &mut I386Context, from: &ContextData) {
    to.seg_ds = from.r32(so::DS);
    to.seg_es = from.r32(so::ES);
    to.seg_fs = from.r32(so::FS);
    to.seg_gs = from.r32(so::GS);
}

fn seg_from_amd64(to: &mut Amd64Context, from: &ContextData) {
    to.seg_ds = from.r32(so::DS) as u16;
    to.seg_es = from.r32(so::ES) as u16;
    to.seg_fs = from.r32(so::FS) as u16;
    to.seg_gs = from.r32(so::GS) as u16;
}

fn amd64_from_server_amd64(to: &mut Amd64Context, from: &ContextData, to_flags: u32) {
    let ff = from.flags();
    if ff & sctx::CONTROL != 0 && to_flags & x86f::CONTROL != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::CONTROL;
        to.rip = from.r64(so::X_RIP);
        to.rsp = from.r64(so::X_RSP);
        to.seg_cs = from.r32(so::X_CS) as u16;
        to.seg_ss = from.r32(so::X_SS) as u16;
        to.eflags = from.r32(so::X_FLAGS);
    }
    if ff & sctx::INTEGER != 0 && to_flags & x86f::INTEGER != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::INTEGER;
        let r = |i| from.r64(so::x_int(i));
        to.rax = r(0);
        to.rbx = r(1);
        to.rcx = r(2);
        to.rdx = r(3);
        to.rbp = r(4);
        to.rsi = r(5);
        to.rdi = r(6);
        to.r8 = r(7);
        to.r9 = r(8);
        to.r10 = r(9);
        to.r11 = r(10);
        to.r12 = r(11);
        to.r13 = r(12);
        to.r14 = r(13);
        to.r15 = r(14);
    }
    if ff & sctx::SEGMENTS != 0 && to_flags & x86f::SEGMENTS != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::SEGMENTS;
        seg_from_amd64(to, from);
    }
    if ff & sctx::FLOATING_POINT != 0 && to_flags & x86f::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::FLOATING_POINT;
        to.flt_save = read_xsave(from.bytes(so::X_FPREGS, 512));
        to.mx_csr = to.flt_save.mx_csr;
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & x86f::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::DEBUG_REGISTERS;
        to.dr0 = from.r64(so::x_dr(0));
        to.dr1 = from.r64(so::x_dr(1));
        to.dr2 = from.r64(so::x_dr(2));
        to.dr3 = from.r64(so::x_dr(3));
        to.dr6 = from.r64(so::x_dr(4));
        to.dr7 = from.r64(so::x_dr(5));
    }
}

fn amd64_from_server_i386(to: &mut Amd64Context, from: &ContextData, to_flags: u32) {
    let ff = from.flags();
    if ff & sctx::CONTROL != 0 && to_flags & x86f::CONTROL != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::CONTROL;
        to.rip = from.r32(so::I_EIP) as u64;
        to.rsp = from.r32(so::I_ESP) as u64;
        to.seg_cs = from.r32(so::I_CS) as u16;
        to.seg_ss = from.r32(so::I_SS) as u16;
        to.eflags = from.r32(so::I_EFLAGS);
    }
    if ff & sctx::INTEGER != 0 && to_flags & x86f::INTEGER != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::INTEGER;
        to.rax = from.r32(so::I_EAX) as u64;
        to.rcx = from.r32(so::I_ECX) as u64;
        to.rdx = from.r32(so::I_EDX) as u64;
        to.rbx = from.r32(so::I_EBX) as u64;
        to.rsi = from.r32(so::I_ESI) as u64;
        to.rdi = from.r32(so::I_EDI) as u64;
    }
    if ff & sctx::CONTROL != 0 && to_flags & x86f::INTEGER != 0 {
        to.rbp = from.r32(so::I_EBP) as u64;
    }
    if ff & sctx::SEGMENTS != 0 && to_flags & x86f::SEGMENTS != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::SEGMENTS;
        seg_from_amd64(to, from);
    }
    if ff & sctx::EXTENDED_REGISTERS != 0 && to_flags & x86f::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::FLOATING_POINT;
        to.flt_save = read_xsave(from.bytes(ContextData::EXT, 512));
    } else if ff & sctx::FLOATING_POINT != 0 && to_flags & x86f::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::FLOATING_POINT;
        let fpu = fpu_from_server(from);
        fpu_to_fpux(&mut to.flt_save, &fpu);
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & x86f::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_AMD64 | x86f::DEBUG_REGISTERS;
        to.dr0 = from.r32(so::i_dr(0)) as u64;
        to.dr1 = from.r32(so::i_dr(1)) as u64;
        to.dr2 = from.r32(so::i_dr(2)) as u64;
        to.dr3 = from.r32(so::i_dr(3)) as u64;
        to.dr6 = from.r32(so::i_dr(4)) as u64;
        to.dr7 = from.r32(so::i_dr(5)) as u64;
    }
}

fn arm_from_server(to: &mut ArmContext, from: &ContextData) {
    let ff = from.flags();
    let to_flags = to.context_flags & !CONTEXT_ARM;
    if ff & sctx::CONTROL != 0 && to_flags & armf::CONTROL != 0 {
        to.context_flags |= CONTEXT_ARM | armf::CONTROL;
        to.sp = from.r32(so::A_SP);
        to.lr = from.r32(so::A_LR);
        to.pc = from.r32(so::A_PC);
        to.cpsr = from.r32(so::A_CPSR);
    }
    if ff & sctx::INTEGER != 0 && to_flags & armf::INTEGER != 0 {
        to.context_flags |= CONTEXT_ARM | armf::INTEGER;
        for i in 0..13 {
            to.r[i] = from.r32(so::a_r(i));
        }
    }
    if ff & sctx::FLOATING_POINT != 0 && to_flags & armf::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_ARM | armf::FLOATING_POINT;
        for i in 0..32 {
            to.d[i] = from.r64(ContextData::FP + 8 * i);
        }
        to.fpscr = from.r32(so::A_FPSCR);
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & armf::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_ARM | armf::DEBUG_REGISTERS;
        for i in 0..8 {
            to.bvr[i] = from.r32(so::A_BVR + 4 * i);
            to.bcr[i] = from.r32(so::A_BCR + 4 * i);
        }
        to.wvr[0] = from.r32(so::A_WVR);
        to.wcr[0] = from.r32(so::A_WCR);
    }
    exception_request_flags_from_server(&mut to.context_flags, from);
}

fn arm64_from_server(to: &mut Arm64Context, from: &ContextData) {
    let ff = from.flags();
    let to_flags = to.context_flags & !CONTEXT_ARM64;
    if ff & sctx::CONTROL != 0 && to_flags & armf::CONTROL != 0 {
        to.context_flags |= CONTEXT_ARM64 | armf::CONTROL;
        to.fp = from.r64(so::a64_x(29));
        to.lr = from.r64(so::a64_x(30));
        to.sp = from.r64(so::A64_SP);
        to.pc = from.r64(so::A64_PC);
        to.cpsr = from.r64(so::A64_PSTATE) as u32;
    }
    if ff & sctx::INTEGER != 0 && to_flags & armf::INTEGER != 0 {
        to.context_flags |= CONTEXT_ARM64 | armf::INTEGER;
        for i in 0..29 {
            to.x[i] = from.r64(so::a64_x(i));
        }
    }
    if ff & sctx::FLOATING_POINT != 0 && to_flags & armf::FLOATING_POINT != 0 {
        to.context_flags |= CONTEXT_ARM64 | armf::FLOATING_POINT;
        for i in 0..32 {
            to.v[i].low = from.r64(ContextData::FP + 16 * i);
            to.v[i].high = from.r64(ContextData::FP + 16 * i + 8);
        }
        to.fpcr = from.r32(so::A64_FPCR);
        to.fpsr = from.r32(so::A64_FPSR);
    }
    if ff & sctx::DEBUG_REGISTERS != 0 && to_flags & armf::DEBUG_REGISTERS != 0 {
        to.context_flags |= CONTEXT_ARM64 | armf::DEBUG_REGISTERS;
        for i in 0..8 {
            to.bcr[i] = from.r32(so::A64_BCR + 4 * i);
            to.bvr[i] = from.r64(so::A64_BVR + 8 * i);
        }
        for i in 0..2 {
            to.wcr[i] = from.r32(so::A64_WCR + 4 * i);
            to.wvr[i] = from.r64(so::A64_WVR + 8 * i);
        }
    }
    exception_request_flags_from_server(&mut to.context_flags, from);
}

/// The size of a context of `machine` (0: not one of the four).
pub fn context_size(machine: u16) -> usize {
    match machine {
        machine::I386 => size_of::<I386Context>(),
        machine::AMD64 => size_of::<Amd64Context>(),
        machine::ARMNT => size_of::<ArmContext>(),
        machine::ARM64 => size_of::<Arm64Context>(),
        _ => 0,
    }
}

/// Where a context of `machine` keeps its `ContextFlags`.
pub fn flags_offset(machine: u16) -> usize {
    if machine == machine::AMD64 {
        offset_of!(Amd64Context, context_flags)
    } else {
        0
    }
}

/// The context mode: 0 Wine, 1 Rust, 2 verify.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_context_mode() -> u32 {
    MODE.load(Ordering::Relaxed) as u32
}

/// `context_to_server` in Rust ([`to_server`]); `to` is a `struct context_data`.
///
/// # Safety
/// As [`to_server`]; `to` is writable and 8-byte aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_context_to_server(
    to: *mut c_void,
    to_machine: u32,
    src: *const c_void,
    from_machine: u32,
) -> u32 {
    // SAFETY: caller contract.
    unsafe {
        to_server(
            &mut *to.cast::<ContextData>(),
            to_machine as u16,
            src.cast(),
            from_machine as u16,
        )
    }
}

/// `context_from_server` in Rust ([`from_server`]); `from` is a `struct context_data`.
///
/// # Safety
/// As [`from_server`]; `from` is readable and 8-byte aligned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_context_from_server(
    dst: *mut c_void,
    from: *const c_void,
    machine: u32,
) -> u32 {
    // SAFETY: caller contract.
    unsafe { from_server(dst.cast(), &*from.cast::<ContextData>(), machine as u16) }
}

/// Verify-mode comparisons of `from_server` that did not happen (K6d review low; K6e counts them):
/// [`SKIP_SPAN`] no single span (an unknown machine, or a `CONTEXT_EX.XState.Offset` that is not one
/// after the `CONTEXT_EX`), [`SKIP_BIG`] a span larger than ntdll.so's copy buffer (2048 bytes).
pub static SKIPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
pub const SKIP_SPAN: usize = 0;
pub const SKIP_BIG: usize = 1;
/// Lines left for skips (the first 8 per process).
static SKIP_LOG: AtomicU32 = AtomicU32::new(8);

fn skipped(kind: usize, machine: u32, value: i64) {
    SKIPS[kind].fetch_add(1, Ordering::Relaxed);
    // a few lines per process: a decrement past 0 only wraps a counter nobody else reads
    if SKIP_LOG.fetch_sub(1, Ordering::Relaxed).wrapping_sub(1) < 8 {
        let what = if kind == SKIP_SPAN {
            "no span, XState.Offset"
        } else {
            "span over 2048 bytes"
        };
        super::note(format_args!(
            "context verify skipped: {what} {value:#x} machine {machine:#x} pid {}",
            // SAFETY: getpid has no preconditions.
            unsafe { libc::getpid() }
        ));
    }
}

/// Verify mode, from ntdll.so: a span of `span` bytes did not fit its copy buffer (no comparison).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_context_skip_big(span: usize, machine: u32) {
    skipped(SKIP_BIG, machine, span as i64);
}

/// The verify skips: no span, span too big (2 values).
///
/// # Safety
/// `out` writable for 2 values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_context_skips(out: *mut u64) {
    for (i, s) in SKIPS.iter().enumerate() {
        // SAFETY: caller contract.
        unsafe { *out.add(i) = s.load(Ordering::Relaxed) };
    }
}

/// Verify mode: the bytes [`from_server`] may write into the context `ctx` of `machine`, counted
/// from `ctx` (the context, and with XSTATE wanted its `CONTEXT_EX` and `XSTATE` when they follow
/// it); 0 when they are not one span after it (no comparison then; counted in [`SKIPS`]).
///
/// # Safety
/// `ctx` points to a readable context of `machine` (with XSTATE wanted, also its `CONTEXT_EX`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_context_span(ctx: *const c_void, machine: u32) -> usize {
    let n = context_size(machine as u16);
    if n == 0 {
        skipped(SKIP_SPAN, machine, -1);
        return 0;
    }
    // SAFETY: caller contract (ContextFlags: offset 0x30 in AMD64_CONTEXT, 0 in the others).
    let flags = unsafe {
        core::ptr::read_unaligned(
            ctx.cast::<u8>()
                .add(flags_offset(machine as u16))
                .cast::<u32>(),
        )
    };
    let x86 = matches!(machine as u16, machine::I386 | machine::AMD64);
    if !x86 || flags & x86f::XSTATE == 0 {
        return n;
    }
    // SAFETY: caller contract (CONTEXT_EX after the context).
    let off = unsafe {
        core::ptr::read_unaligned(ctx.cast::<u8>().add(n + CEX_XSTATE_OFFSET).cast::<i32>())
    };
    if off < CONTEXT_EX_SIZE as i32 || off > 0x10000 {
        skipped(SKIP_SPAN, machine, off as i64);
        return 0;
    }
    n + off as usize + XSTATE_SIZE
}

/// Verify mode: compares Wine's result (`wine`, status `wst`) with Rust's (`rust`, `rst`) over
/// `len` bytes; `dir` 0 to-server, 1 from-server. A difference is a `context` mismatch (logged
/// with the first differing offset). Returns 1 when equal.
///
/// # Safety
/// `wine` and `rust` are readable for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_context_check(
    dir: u32,
    wst: u32,
    rst: u32,
    wine: *const c_void,
    rust: *const c_void,
    len: usize,
) -> u32 {
    // SAFETY: caller contract.
    let (a, b) = unsafe {
        (
            core::slice::from_raw_parts(wine.cast::<u8>(), len),
            core::slice::from_raw_parts(rust.cast::<u8>(), len),
        )
    };
    match first_difference(wst, rst, a, b) {
        None => 1,
        Some((off, w, r)) => {
            let tag = (dir as u64) << 60 | (off as u64 & 0xffff_ffff) << 16;
            super::vmm_fault_mismatch(super::KIND_CONTEXT, tag | w as u64, tag | r as u64);
            0
        }
    }
}

/// `None` when equal; else the first differing offset (0xffff_ffff: the statuses) and the two
/// values there.
pub fn first_difference(wst: u32, rst: u32, a: &[u8], b: &[u8]) -> Option<(usize, u16, u16)> {
    if wst != rst {
        return Some((0xffff_ffff, wst as u16, rst as u16));
    }
    a.iter()
        .zip(b)
        .position(|(x, y)| x != y)
        .map(|i| (i, a[i] as u16, b[i] as u16))
}

/// ARM64EC: an AMD64 `CONTEXT` read as `ARM64EC_NT_CONTEXT` and the native ARM64 context
/// (Wine's dlls/ntdll/unwind.h `context_x64_to_arm`/`context_arm_to_x64`, Microsoft's
/// documented ARM64EC register mapping).
pub mod ec {
    use super::*;

    /// `ctx_flags_x64_to_arm` (with the vmmate board-fix5 CONTEXT_UNWOUND_TO_CALL pass-through).
    pub fn flags_x64_to_arm(flags: u32) -> u32 {
        let f = flags & !CONTEXT_AMD64;
        let mut r = CONTEXT_ARM64;
        if f & x86f::CONTROL != 0 {
            r |= armf::CONTROL;
        }
        if f & x86f::INTEGER != 0 {
            r |= armf::INTEGER;
        }
        if f & x86f::FLOATING_POINT != 0 {
            r |= armf::FLOATING_POINT;
        }
        r | (f & CONTEXT_UNWOUND_TO_CALL)
    }

    /// `ctx_flags_arm_to_x64`.
    pub fn flags_arm_to_x64(flags: u32) -> u32 {
        let f = flags & !CONTEXT_ARM64;
        let mut r = CONTEXT_AMD64;
        if f & armf::CONTROL != 0 {
            r |= x86f::CONTROL;
        }
        if f & armf::INTEGER != 0 {
            r |= x86f::INTEGER;
        }
        if f & armf::FLOATING_POINT != 0 {
            r |= x86f::FLOATING_POINT;
        }
        r | (f & CONTEXT_UNWOUND_TO_CALL)
    }

    pub fn eflags_to_cpsr(eflags: u32) -> u32 {
        let mut r = 0;
        if eflags & 0x0001 != 0 {
            r |= 0x2000_0000; // carry
        }
        if eflags & 0x0040 != 0 {
            r |= 0x4000_0000; // zero
        }
        if eflags & 0x0080 != 0 {
            r |= 0x8000_0000; // negative
        }
        if eflags & 0x0100 != 0 {
            r |= 0x0020_0000; // trap (single step)
        }
        if eflags & 0x0800 != 0 {
            r |= 0x1000_0000; // overflow
        }
        r
    }

    pub fn cpsr_to_eflags(cpsr: u32) -> u32 {
        let mut r = 0x202;
        if cpsr & 0x0020_0000 != 0 {
            r |= 0x0100;
        }
        if cpsr & 0x1000_0000 != 0 {
            r |= 0x0800;
        }
        if cpsr & 0x2000_0000 != 0 {
            r |= 0x0001;
        }
        if cpsr & 0x4000_0000 != 0 {
            r |= 0x0040;
        }
        if cpsr & 0x8000_0000 != 0 {
            r |= 0x0080;
        }
        r
    }

    /// `mxcsr_to_fpcsr`: fpcr | fpsr << 32.
    pub fn mxcsr_to_fpcsr(mxcsr: u32) -> u64 {
        let (mut fpcr, mut fpsr) = (0u32, 0u32);
        for (m, s) in [
            (0x0001, 0x0001),
            (0x0002, 0x0080),
            (0x0004, 0x0002),
            (0x0008, 0x0004),
            (0x0010, 0x0008),
            (0x0020, 0x0010),
        ] {
            if mxcsr & m != 0 {
                fpsr |= s;
            }
        }
        if mxcsr & 0x0040 != 0 {
            fpcr |= 0x80000;
        }
        for (m, c) in [
            (0x0080, 0x0100),
            (0x0100, 0x8000),
            (0x0200, 0x0200),
            (0x0400, 0x0400),
            (0x0800, 0x0800),
            (0x1000, 0x1000),
        ] {
            if mxcsr & m == 0 {
                fpcr |= c;
            }
        }
        if mxcsr & 0x2000 != 0 {
            fpcr |= 0x0080_0000;
        }
        if mxcsr & 0x4000 != 0 {
            fpcr |= 0x0040_0000;
        }
        if mxcsr & 0x8000 != 0 {
            fpcr |= 0x0100_0000;
        }
        fpcr as u64 | (fpsr as u64) << 32
    }

    /// `fpcsr_to_mxcsr`.
    pub fn fpcsr_to_mxcsr(fpcr: u32, fpsr: u32) -> u32 {
        let mut r = 0;
        for (s, m) in [
            (0x0001, 0x0001),
            (0x0002, 0x0004),
            (0x0004, 0x0008),
            (0x0008, 0x0010),
            (0x0010, 0x0020),
            (0x0080, 0x0002),
        ] {
            if fpsr & s != 0 {
                r |= m;
            }
        }
        if fpcr & 0x0080000 != 0 {
            r |= 0x0040;
        }
        for (c, m) in [
            (0x0000100, 0x0080),
            (0x0000200, 0x0200),
            (0x0000400, 0x0400),
            (0x0000800, 0x0800),
            (0x0001000, 0x1000),
            (0x0008000, 0x0100),
        ] {
            if fpcr & c == 0 {
                r |= m;
            }
        }
        if fpcr & 0x0400000 != 0 {
            r |= 0x4000;
        }
        if fpcr & 0x0800000 != 0 {
            r |= 0x2000;
        }
        if fpcr & 0x1000000 != 0 {
            r |= 0x8000;
        }
        r
    }

    /// x16/x17 live in the high words of the x87 registers 0-3 / 4-7, 16 bits each.
    fn x16_x17(ec: &Amd64Context, base: usize) -> u64 {
        (0..4).fold(0u64, |acc, k| {
            acc | (ec.flt_save.float_registers[base + k].high & 0xffff) << (16 * k)
        })
    }

    /// `context_x64_to_arm`: the native ARM64 context of an ARM64EC thread's x64 view.
    pub fn x64_to_arm(ec: &Amd64Context) -> Arm64Context {
        let fr = &ec.flt_save.float_registers;
        let mut a = Arm64Context {
            context_flags: flags_x64_to_arm(ec.context_flags),
            cpsr: eflags_to_cpsr(ec.eflags),
            x: [0; 29],
            fp: ec.rbp,
            lr: fr[0].low,
            sp: ec.rsp,
            pc: ec.rip,
            v: [Neon128::default(); 32],
            fpcr: 0,
            fpsr: 0,
            bcr: [0; 8],
            bvr: [0; 8],
            wcr: [0; 2],
            wvr: [0; 2],
        };
        a.x[0] = ec.rcx;
        a.x[1] = ec.rdx;
        a.x[2] = ec.r8;
        a.x[3] = ec.r9;
        a.x[4] = ec.r10;
        a.x[5] = ec.r11;
        a.x[6] = fr[1].low;
        a.x[7] = fr[2].low;
        a.x[8] = ec.rax;
        a.x[9] = fr[3].low;
        a.x[10] = fr[4].low;
        a.x[11] = fr[5].low;
        a.x[12] = fr[6].low;
        a.x[15] = fr[7].low;
        a.x[16] = x16_x17(ec, 0);
        a.x[17] = x16_x17(ec, 4);
        a.x[19] = ec.r12;
        a.x[20] = ec.r13;
        a.x[21] = ec.r14;
        a.x[22] = ec.r15;
        a.x[25] = ec.rsi;
        a.x[26] = ec.rdi;
        a.x[27] = ec.rbx;
        for i in 0..16 {
            let x = &ec.flt_save.xmm_registers[i];
            a.v[i] = Neon128 {
                low: x.low,
                high: x.high,
            };
        }
        let fpcsr = mxcsr_to_fpcsr(ec.flt_save.mx_csr);
        a.fpcr = fpcsr as u32;
        a.fpsr = (fpcsr >> 32) as u32;
        a
    }

    /// `context_arm_to_x64`: the x64 view (`ARM64EC_NT_CONTEXT`) of a native ARM64 context.
    pub fn arm_to_x64(a: &Arm64Context) -> Amd64Context {
        // SAFETY: Amd64Context is plain integers; all-zero is a valid value (Wine memsets it).
        let mut ec: Amd64Context = unsafe { core::mem::zeroed() };
        ec.context_flags = flags_arm_to_x64(a.context_flags);
        ec.seg_cs = 0x33;
        ec.seg_ds = 0x2b;
        ec.seg_es = 0x2b;
        ec.seg_fs = 0x53;
        ec.seg_gs = 0x2b;
        ec.seg_ss = 0x2b;
        ec.eflags = cpsr_to_eflags(a.cpsr);
        let mx = fpcsr_to_mxcsr(a.fpcr, a.fpsr);
        ec.mx_csr = mx;
        ec.flt_save.mx_csr = mx;
        ec.rax = a.x[8];
        ec.rcx = a.x[0];
        ec.rdx = a.x[1];
        ec.rbx = a.x[27];
        ec.rsp = a.sp;
        ec.rbp = a.fp;
        ec.rsi = a.x[25];
        ec.rdi = a.x[26];
        ec.r8 = a.x[2];
        ec.r9 = a.x[3];
        ec.r10 = a.x[4];
        ec.r11 = a.x[5];
        ec.r12 = a.x[19];
        ec.r13 = a.x[20];
        ec.r14 = a.x[21];
        ec.r15 = a.x[22];
        ec.rip = a.pc;
        let fr = &mut ec.flt_save.float_registers;
        for (i, low) in [
            a.lr, a.x[6], a.x[7], a.x[9], a.x[10], a.x[11], a.x[12], a.x[15],
        ]
        .into_iter()
        .enumerate()
        {
            let src = if i < 4 { a.x[16] } else { a.x[17] };
            fr[i].low = low;
            fr[i].high = (src >> (16 * (i % 4))) & 0xffff;
        }
        for i in 0..16 {
            ec.flt_save.xmm_registers[i] = M128a {
                low: a.v[i].low,
                high: a.v[i].high,
            };
        }
        ec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64*, deterministic.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        fn fill(&mut self, b: &mut [u8]) {
            for c in b.chunks_mut(8) {
                let v = self.next().to_ne_bytes();
                c.copy_from_slice(&v[..c.len()]);
            }
        }
    }

    fn random<T: Copy>(r: &mut Rng) -> T {
        let mut b = vec![0u8; size_of::<T>()];
        r.fill(&mut b);
        // SAFETY: plain-data context types, any bit pattern is valid.
        unsafe { core::ptr::read_unaligned(b.as_ptr().cast::<T>()) }
    }

    #[test]
    fn arm64_round_trip_through_the_server() {
        let mut r = Rng(0x1234_5678_9abc_def1);
        for _ in 0..200 {
            let mut a: Arm64Context = random(&mut r);
            a.context_flags = CONTEXT_ARM64 | 0xf;
            let mut d = ContextData::zeroed();
            // SAFETY: a full ARM64 context.
            let st = unsafe {
                to_server(
                    &mut d,
                    machine::ARM64,
                    as_bytes(&a).as_ptr(),
                    machine::ARM64,
                )
            };
            assert_eq!(st, STATUS_SUCCESS);
            assert_eq!(
                d.flags(),
                sctx::CONTROL | sctx::INTEGER | sctx::FLOATING_POINT | sctx::DEBUG_REGISTERS
            );
            assert_eq!(d.machine(), machine::ARM64 as u32);
            let mut b: Arm64Context = random(&mut r);
            b.context_flags = CONTEXT_ARM64 | 0xf;
            // SAFETY: a full ARM64 context.
            let st =
                unsafe { from_server((&mut b as *mut Arm64Context).cast(), &d, machine::ARM64) };
            assert_eq!(st, STATUS_SUCCESS);
            assert_eq!(as_bytes(&a), as_bytes(&b));
        }
    }

    #[test]
    fn i386_round_trip_and_wow_views() {
        let mut r = Rng(42);
        for _ in 0..200 {
            let mut c: I386Context = random(&mut r);
            c.context_flags = CONTEXT_I386 | 0x3f; // all but XSTATE
            let mut d = ContextData::zeroed();
            // SAFETY: an i386 context without XSTATE.
            unsafe { to_server(&mut d, machine::I386, as_bytes(&c).as_ptr(), machine::I386) };
            let mut back: I386Context = random(&mut r);
            back.context_flags = CONTEXT_I386 | 0x3f;
            // SAFETY: as above.
            unsafe { from_server((&mut back as *mut I386Context).cast(), &d, machine::I386) };
            assert_eq!(as_bytes(&c), as_bytes(&back));

            // the i386 integer registers survive the AMD64 record (WoW64 on x86_64 hosts)
            let mut d64 = ContextData::zeroed();
            // SAFETY: as above.
            unsafe {
                to_server(
                    &mut d64,
                    machine::AMD64,
                    as_bytes(&c).as_ptr(),
                    machine::I386,
                )
            };
            let mut v: I386Context = random(&mut r);
            v.context_flags = CONTEXT_I386 | x86f::CONTROL | x86f::INTEGER;
            // SAFETY: as above.
            unsafe { from_server((&mut v as *mut I386Context).cast(), &d64, machine::I386) };
            assert_eq!(
                (
                    v.eax, v.ebx, v.ecx, v.edx, v.esi, v.edi, v.ebp, v.esp, v.eip, v.eflags
                ),
                (
                    c.eax, c.ebx, c.ecx, c.edx, c.esi, c.edi, c.ebp, c.esp, c.eip, c.eflags
                )
            );
        }
    }

    #[test]
    fn exception_reporting_flags() {
        let mut a: Arm64Context = random(&mut Rng(7));
        a.context_flags =
            CONTEXT_ARM64 | armf::CONTROL | CONTEXT_EXCEPTION_REPORTING | CONTEXT_SERVICE_ACTIVE;
        let mut d = ContextData::zeroed();
        // SAFETY: an ARM64 context.
        unsafe {
            to_server(
                &mut d,
                machine::ARM64,
                as_bytes(&a).as_ptr(),
                machine::ARM64,
            )
        };
        assert_ne!(d.flags() & sctx::EXEC_SPACE, 0);
        assert_eq!(d.r32(ContextData::EXEC), EXEC_SPACE_SYSCALL);
        // a WoW64 caller asks through its i386 context: the native record answers (patch 0126)
        let mut c: I386Context = random(&mut Rng(8));
        c.context_flags = CONTEXT_I386 | CONTEXT_EXCEPTION_REQUEST | CONTEXT_EXCEPTION_ACTIVE;
        let before = c.eax;
        // SAFETY: an i386 context.
        unsafe { from_server((&mut c as *mut I386Context).cast(), &d, machine::I386) };
        assert_eq!(
            c.context_flags,
            CONTEXT_I386
                | CONTEXT_EXCEPTION_REQUEST
                | CONTEXT_EXCEPTION_REPORTING
                | CONTEXT_SERVICE_ACTIVE
        );
        assert_eq!(c.eax, before);
    }

    #[test]
    fn misaligned_contexts_take_the_copy_path() {
        let mut r = Rng(5);
        let mut a: Arm64Context = random(&mut r);
        a.context_flags = CONTEXT_ARM64 | 0xf;
        let n = size_of::<Arm64Context>();
        let mut buf = vec![0u8; n + 16];
        let off = if (buf.as_ptr() as usize).is_multiple_of(16) {
            4
        } else {
            0
        };
        buf[off..off + n].copy_from_slice(as_bytes(&a));
        let mut d = ContextData::zeroed();
        // SAFETY: an ARM64 context at buf + off.
        unsafe { to_server(&mut d, machine::ARM64, buf[off..].as_ptr(), machine::ARM64) };
        buf[off + 8..off + n].fill(0);
        // SAFETY: as above.
        unsafe { from_server(buf[off..].as_mut_ptr(), &d, machine::ARM64) };
        assert_eq!(&buf[off..off + n], as_bytes(&a));
    }

    #[test]
    fn unknown_pairs() {
        let a = [0u8; 0x400];
        let mut d = ContextData::zeroed();
        d.0[100] = 9;
        // SAFETY: a large enough buffer.
        let st = unsafe { to_server(&mut d, machine::ARMNT, a.as_ptr(), machine::AMD64) };
        assert_eq!(st, STATUS_INVALID_PARAMETER);
        assert_eq!(d.machine(), machine::ARMNT as u32);
        assert_eq!(d.0[100], 0);
        // SAFETY: as above.
        let st = unsafe { to_server(&mut d, machine::I386, a.as_ptr(), machine::ARM64) };
        assert_eq!((st, d.flags()), (STATUS_SUCCESS, 0));
    }

    #[test]
    fn xstate_through_context_ex() {
        // AMD64 context + CONTEXT_EX + XSTATE right behind it
        let n = size_of::<Amd64Context>();
        let mut buf = vec![0u8; n + CONTEXT_EX_SIZE + XSTATE_SIZE + 16];
        let mut r = Rng(99);
        let mut c: Amd64Context = random(&mut r);
        c.context_flags = CONTEXT_AMD64 | x86f::XSTATE;
        buf[..n].copy_from_slice(as_bytes(&c));
        buf[n + CEX_XSTATE_OFFSET..n + CEX_XSTATE_OFFSET + 4]
            .copy_from_slice(&(CONTEXT_EX_SIZE as i32).to_ne_bytes());
        let xs = n + CONTEXT_EX_SIZE;
        buf[xs..xs + 8].copy_from_slice(&4u64.to_ne_bytes());
        for (i, b) in buf[xs + 64..xs + 64 + 256].iter_mut().enumerate() {
            *b = i as u8 ^ 0x5a;
        }
        let mut d = ContextData::zeroed();
        // SAFETY: context + CONTEXT_EX + XSTATE in buf.
        unsafe { to_server(&mut d, machine::AMD64, buf.as_ptr(), machine::AMD64) };
        assert_eq!(d.flags(), sctx::YMM_REGISTERS);
        assert_eq!(d.bytes(ContextData::YMM, 256), &buf[xs + 64..xs + 320]);
        // SAFETY: as above.
        let span = unsafe { vmm_context_span(buf.as_ptr().cast(), machine::AMD64 as u32) };
        assert_eq!(span, n + CONTEXT_EX_SIZE + XSTATE_SIZE);
        // back: Mask bit 2 is set again only for non-zero upper halves
        buf[xs + 64..xs + 320].fill(0);
        buf[xs..xs + 8].copy_from_slice(&0u64.to_ne_bytes());
        // SAFETY: as above.
        unsafe { from_server(buf.as_mut_ptr(), &d, machine::AMD64) };
        assert_eq!(u64::from_ne_bytes(buf[xs..xs + 8].try_into().unwrap()), 4);
        assert_eq!(&buf[xs + 64..xs + 320], d.bytes(ContextData::YMM, 256));
    }

    #[test]
    fn x87_tags_survive_fxsave_and_back() {
        let mut fpu = FloatSave {
            tag_word: 0xffff_0000 | 0b11_11_11_11_11_11_00_01, // st0 zero, st1 valid... st2+ empty
            status_word: 0,
            ..Default::default()
        };
        // st(0) = +0.0, st(1) = 1.0 (explicit integer bit)
        fpu.register_area[10..18].copy_from_slice(&(1u64 << 63).to_ne_bytes());
        fpu.register_area[18..20].copy_from_slice(&0x3fffu16.to_ne_bytes());
        // tag 1 (zero) for st0 needs empty bits: tag word above marks st0 = 01, st1 = 00
        // SAFETY: plain data, zero is valid.
        let mut fx: XsaveFormat = unsafe { core::mem::zeroed() };
        fpu_to_fpux(&mut fx, &fpu);
        assert_eq!(fx.tag_word, 0b11);
        let back = fpux_to_fpu(&fx);
        assert_eq!(back.tag_word & 0xf, 0b00_01);
        assert_eq!(back.tag_word >> 4 & 0xfff, 0xfff);
        assert_eq!(back.register_area, fpu.register_area);
    }

    #[test]
    fn ec_mapping_round_trip() {
        let mut r = Rng(0xec);
        for _ in 0..200 {
            let mut a: Arm64Context = random(&mut r);
            a.context_flags = CONTEXT_ARM64 | 7;
            // registers ARM64EC code never has (x13 x14 x18 x23 x24 x28 v16-v31, debug)
            for i in [13, 14, 18, 23, 24, 28] {
                a.x[i] = 0;
            }
            for v in &mut a.v[16..] {
                *v = Neon128::default();
            }
            a.bcr = [0; 8];
            a.bvr = [0; 8];
            a.wcr = [0; 2];
            a.wvr = [0; 2];
            // the flags and FP control bits that have an x64 equivalent
            a.cpsr &= 0xf020_0000;
            a.fpcr &= 0x01c8_9f00;
            a.fpsr &= 0x9f;
            let x = ec::arm_to_x64(&a);
            assert_eq!(x.rcx, a.x[0]);
            assert_eq!(x.rax, a.x[8]);
            assert_eq!(x.flt_save.float_registers[0].low, a.lr);
            assert_eq!(
                x.context_flags,
                CONTEXT_AMD64 | x86f::CONTROL | x86f::INTEGER | x86f::FLOATING_POINT
            );
            assert_eq!(x.eflags & 0x202, 0x202);
            let b = ec::x64_to_arm(&x);
            assert_eq!(as_bytes(&a), as_bytes(&b));
        }
    }

    #[test]
    fn ec_unwound_to_call_passes_both_ways() {
        let f =
            CONTEXT_AMD64 | x86f::CONTROL | CONTEXT_UNWOUND_TO_CALL | CONTEXT_EXCEPTION_REPORTING;
        assert_eq!(
            ec::flags_x64_to_arm(f),
            CONTEXT_ARM64 | armf::CONTROL | CONTEXT_UNWOUND_TO_CALL
        );
        assert_eq!(
            ec::flags_arm_to_x64(CONTEXT_ARM64 | armf::INTEGER | CONTEXT_UNWOUND_TO_CALL),
            CONTEXT_AMD64 | x86f::INTEGER | CONTEXT_UNWOUND_TO_CALL
        );
    }

    #[test]
    fn mxcsr_default_is_fpcr_zero() {
        // 0x1f80: all exceptions masked, round to nearest -> fpcr 0, fpsr 0
        assert_eq!(ec::mxcsr_to_fpcsr(0x1f80), 0);
        assert_eq!(ec::fpcsr_to_mxcsr(0, 0), 0x1f80);
    }

    #[test]
    fn mismatch_offsets() {
        assert_eq!(first_difference(0, 0, b"abc", b"abc"), None);
        assert_eq!(
            first_difference(0, 0, b"abc", b"abd"),
            Some((2, b'c' as u16, b'd' as u16))
        );
        assert_eq!(
            first_difference(0, 0xd, b"", b""),
            Some((0xffff_ffff, 0, 0xd))
        );
    }
}
