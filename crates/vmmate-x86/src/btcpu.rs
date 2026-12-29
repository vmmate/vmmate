//! Integration point for Wine's emulator-DLL interfaces (lane A's native arm64 Wine).
//!
//! x86-64 guests run in an ARM64EC process: ntdll loads `xtajit64.dll` and calls its exports
//! (`ProcessInit`, `ThreadInit`, `BeginSimulation`, `DispatchJump`, `RetToEntryThunk`,
//! `ExitToX64`, `ResetToConsistentState`, `BTCpu64FlushInstructionCache`, `Notify*`, ...; see
//! [`XTAJIT64_EXPORTS`]). i386 guests use WoW64's `xtajit.dll` interface ([`XTAJIT_EXPORTS`],
//! `BTCpuSimulate` + `Wow64SystemServiceEx`), which needs the 32-bit decoder (phase 2).
//!
//! The DLL itself is a thin `arm64ec-pc-windows-msvc` cdylib (built with lane A's toolchain)
//! whose exports forward to [`Cpu64`]: guest state lives in a [`CpuState`], the x64 `CONTEXT`
//! that Windows APIs see is converted with [`context_to_amd64`] / [`context_from_amd64`], and
//! leaving emulation for native (EC) code is an [`Exit::Boundary`] at an address the EC code
//! map marks native. Interface shapes: Wine 11 `dlls/xtajit64/xtajit64.spec`,
//! `dlls/ntdll/signal_arm64ec.c`, `dlls/wow64/syscall.c` (read for the
//! interface) and Microsoft's public ARM64EC ABI documentation.

use crate::interp::Fault;
use crate::state::{CpuState, reg};
use crate::{Emulator, Exit, Mode, mem};

/// Exports ntdll resolves from `xtajit64.dll` (x86-64 guests, ARM64EC).
pub const XTAJIT64_EXPORTS: &[&str] = &[
    "BeginSimulation",
    "DispatchJump",
    "RetToEntryThunk",
    "ExitToX64",
    "ProcessInit",
    "ProcessTerm",
    "ThreadInit",
    "ThreadTerm",
    "ResetToConsistentState",
    "UpdateProcessorInformation",
    "BTCpu64IsProcessorFeaturePresent",
    "BTCpu64FlushInstructionCache",
    "FlushInstructionCacheHeavy",
    "BTCpu64NotifyMemoryDirty",
    "BTCpu64NotifyReadFile",
    "NotifyMemoryAlloc",
    "NotifyMemoryFree",
    "NotifyMemoryProtect",
    "NotifyMapViewOfSection",
    "NotifyUnmapViewOfSection",
];

/// Exports wow64.dll resolves from the i386 CPU DLL (`xtajit.dll` on arm64 hosts).
pub const XTAJIT_EXPORTS: &[&str] = &[
    "BTCpuProcessInit",
    "BTCpuThreadInit",
    "BTCpuSimulate",
    "BTCpuGetBopCode",
    "__wine_get_unix_opcode",
    "BTCpuGetContext",
    "BTCpuSetContext",
    "BTCpuResetToConsistentState",
    "BTCpuIsProcessorFeaturePresent",
    "BTCpuUpdateProcessorInformation",
    "BTCpuFlushInstructionCache2",
    "BTCpuFlushInstructionCacheHeavy",
    "BTCpuNotifyMemoryAlloc",
    "BTCpuNotifyMemoryFree",
    "BTCpuNotifyMemoryProtect",
    "BTCpuNotifyMemoryDirty",
    "BTCpuNotifyMapViewOfSection",
    "BTCpuNotifyUnmapViewOfSection",
    "BTCpuNotifyReadFile",
    "BTCpuProcessTerm",
    "BTCpuThreadTerm",
];

/// ARM64EC register for each x86-64 GPR (RAX..R15; 31 = SP), from `ARM64EC_NT_CONTEXT`.
/// Phase 2 pins guest registers to exactly these so EC transitions need no shuffling; the
/// emulator then keeps its own state in x13, x14, x23, x24, x28 and v16-v31, the registers
/// ARM64EC code may not use.
pub const EC_GPR: [u8; 16] = [8, 0, 1, 27, 31, 29, 25, 26, 2, 3, 4, 5, 19, 20, 21, 22];
/// Host registers ARM64EC code never uses (free for the emulator).
pub const EC_EMULATOR_GPRS: [u8; 5] = [13, 14, 23, 24, 28];

/// Size of the AMD64 `CONTEXT` structure.
pub const AMD64_CONTEXT_SIZE: usize = 0x4d0;

mod ctx {
    pub const CONTEXT_FLAGS: usize = 0x30;
    pub const MXCSR: usize = 0x34;
    pub const EFLAGS: usize = 0x44;
    pub const RAX: usize = 0x78;
    pub const RIP: usize = 0xf8;
    pub const FLTSAVE: usize = 0x100;
    pub const FLTSAVE_MXCSR: usize = FLTSAVE + 0x18;
    pub const XMM: usize = FLTSAVE + 0xa0;
    /// CONTEXT_AMD64 | CONTROL | INTEGER | FLOATING_POINT
    pub const FLAGS_FULL: u32 = 0x0010_0000 | 0x1 | 0x2 | 0x8;
    /// CONTEXT_AMD64 | FLOATING_POINT
    pub const FLOATING_POINT: u32 = 0x0010_0000 | 0x8;
}

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    b[at..at + v.len()].copy_from_slice(v);
}

fn get8(b: &[u8], at: usize) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(x)
}

fn get4(b: &[u8], at: usize) -> u32 {
    let mut x = [0u8; 4];
    x.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(x)
}

/// Fill an AMD64 `CONTEXT` (control, integer and floating point) from guest state. With
/// `CpuState::fpx` on (audit D4) FltSave is the whole FXSAVE64 image: the x87 control, status
/// and tag words, FOP, FIP (ErrorOffset, 64 bits as Wine's x64 context carries the kernel's
/// image), FDP and the registers; without it only MxCsr and the XMM registers are written.
pub fn context_to_amd64(c: &CpuState, out: &mut [u8; AMD64_CONTEXT_SIZE]) {
    if c.fpx != 0 {
        let fx: &mut [u8; 512] = (&mut out[ctx::FLTSAVE..ctx::FLTSAVE + 512])
            .try_into()
            .unwrap();
        crate::x87::fxsave_into(c, 16, fx);
    }
    put(out, ctx::CONTEXT_FLAGS, &ctx::FLAGS_FULL.to_le_bytes());
    put(out, ctx::MXCSR, &c.mxcsr.to_le_bytes());
    put(out, ctx::FLTSAVE_MXCSR, &c.mxcsr.to_le_bytes());
    put(out, ctx::EFLAGS, &(c.rflags() as u32).to_le_bytes());
    for r in 0..16 {
        put(out, ctx::RAX + 8 * r, &c.gpr[r].to_le_bytes());
    }
    put(out, ctx::RIP, &c.rip.to_le_bytes());
    for r in 0..16 {
        put(out, ctx::XMM + 16 * r, &c.xmm[r][0].to_le_bytes());
        put(out, ctx::XMM + 16 * r + 8, &c.xmm[r][1].to_le_bytes());
    }
}

/// Load guest state from an AMD64 `CONTEXT` (e.g. `SetThreadContext`, exception resume). With
/// `CpuState::fpx` on and CONTEXT_FLOATING_POINT in its flags, the x87 state comes from FltSave
/// too ([`context_to_amd64`]), ES and B as its flags and masks make them.
pub fn context_from_amd64(c: &mut CpuState, b: &[u8; AMD64_CONTEXT_SIZE]) {
    let fp = ctx::FLOATING_POINT;
    if c.fpx != 0 && get4(b, ctx::CONTEXT_FLAGS) & fp == fp {
        let fx: &[u8; 512] = b[ctx::FLTSAVE..ctx::FLTSAVE + 512].try_into().unwrap();
        crate::x87::load_fxsave_image(c, fx, 16);
    }
    c.mxcsr = get4(b, ctx::MXCSR);
    c.set_rflags(get4(b, ctx::EFLAGS) as u64);
    for r in 0..16 {
        c.gpr[r] = get8(b, ctx::RAX + 8 * r);
    }
    c.rip = get8(b, ctx::RIP);
    for r in 0..16 {
        c.xmm[r] = [get8(b, ctx::XMM + 16 * r), get8(b, ctx::XMM + 16 * r + 8)];
    }
}

/// Load guest state from the AMD64 `CONTEXT` an ARM64EC process enters x64 code with
/// (`ChpeV2CpuAreaInfo->ContextAmd64`: a new thread, NtContinue into x64 code), keeping the x87
/// state. KiUserEmulationDispatcher fills that context with Wine's `context_arm_to_x64`
/// (dlls/ntdll/unwind.h), which zeroes it first, and no ARM64 register holds the x87 words: its
/// FltSave has control word 0 (every exception unmasked, 24-bit precision), an empty tag word and
/// ST registers that alias X16/X17. Taking it made the first inexact x87 operation after any
/// continued exception raise #MF (seen in a game as c000008f). MXCSR survives
/// the conversion and is taken.
///
/// `mf_continued`: the thread raised #MF and this is the first context since. The handler's fix
/// of the status word cannot arrive through the conversion either, so the exception it continued
/// from is cleared as FNCLEX clears it; otherwise the waiting instruction would fault forever.
/// All six flags go, masked sticky ones too (a later FNSTSW or `_statusfp` no longer sees them),
/// as the usual handler's `StatusWord &= ~0xff` or `_clearfp` clears them. A handler's change
/// to the control word is dropped the same way, and it reads control and status word 0.
pub fn context_from_arm64ec(c: &mut CpuState, b: &[u8; AMD64_CONTEXT_SIZE], mf_continued: bool) {
    let x87 = (c.x87, c.x87_cw_sw, c.x87_fip, c.x87_fdp, c.x87_fop);
    context_from_amd64(c, b);
    (c.x87, c.x87_cw_sw, c.x87_fip, c.x87_fdp, c.x87_fop) = x87;
    if mf_continued {
        // FNCLEX: the flags, SF, ES and B (interp.rs)
        c.x87_cw_sw &= 0x7f00_ffff;
    }
}

/// Where an x64 context the emulator filled ([`x87_env_to_context`]) carries its cookie: FltSave
/// bytes 464..472 (`CONTEXT` 0x2d0, inside FXSAVE's bytes 464..511, which are left to software and
/// alias no ARM64 register in `ARM64EC_NT_CONTEXT`). Wine's `RtlCaptureContext` clears it (engine
/// patch arm64ec x87-context), so an unwind into a handler's own context buffer loads nothing.
pub const X87_ENV_COOKIE: usize = 0x2d0;

/// The x87 environment into an AMD64 `CONTEXT`'s FltSave header, with `cookie`: control and
/// status word, abridged tag, FOP and the 64-bit FIP and FDP (FXSAVE64's bytes 0..24, as
/// [`crate::x87::fxsave_into`] writes them; written directly: the fill runs on the dispatcher's
/// stack, stack-overflow dispatches included). Under ARM64EC these bytes alias no ARM64 register
/// (`ARM64EC_NT_CONTEXT` 0x100-0x117), so a handler's context can carry them while the ST
/// registers (aliasing Lr, X16 and X17) cannot (docs/designs/x86-x87-context.md).
pub fn x87_env_to_context(c: &CpuState, b: &mut [u8; AMD64_CONTEXT_SIZE], cookie: u64) {
    let f = ctx::FLTSAVE;
    put(b, f, &c.x87_cw_sw.to_le_bytes());
    b[f + 4] = c.x87.tags as u8;
    b[f + 5] = 0;
    b[f + 6..f + 24].fill(0);
    if c.fpx != 0 {
        put(b, f + 6, &(c.x87_fop & 0x7ff).to_le_bytes());
        put(b, f + 8, &c.x87_fip.to_le_bytes());
        put(b, f + 16, &c.x87_fdp.to_le_bytes());
    }
    put(b, X87_ENV_COOKIE, &cookie.to_le_bytes());
}

/// The cookie of a context with CONTEXT_FLOATING_POINT, if it carries one (non-zero).
pub fn x87_env_cookie(b: &[u8; AMD64_CONTEXT_SIZE]) -> Option<u64> {
    let fp = ctx::FLOATING_POINT;
    let cookie = get8(b, X87_ENV_COOKIE);
    (get4(b, ctx::CONTEXT_FLAGS) & fp == fp && cookie != 0).then_some(cookie)
}

/// Load the x87 environment [`x87_env_to_context`] wrote, as a handler left it: control word,
/// status word (ES and B as its flags and masks make them, FXRSTOR's rule,
/// [`crate::fpx::x87_es`]), FOP, FIP and FDP. TOP and the tags stay the thread's: the ST
/// registers never travel in the context, so a stale TOP or tag would rotate or empty them.
/// The caller checks the cookie.
pub fn x87_env_from_context(c: &mut CpuState, b: &[u8; AMD64_CONTEXT_SIZE]) {
    let f = ctx::FLTSAVE;
    let cw_sw = get4(b, f);
    let top = c.x87_cw_sw & 0x3800 << 16;
    c.x87_cw_sw = crate::fpx::x87_es((cw_sw & !(0x3800 << 16)) | top);
    if c.fpx != 0 {
        c.x87_fop = u16::from_le_bytes([b[f + 6], b[f + 7]]) & 0x7ff;
        c.x87_fip = get8(b, f + 8);
        c.x87_fdp = get8(b, f + 16);
    }
}

/// Size of the i386 `CONTEXT` (`WOW64_CONTEXT`).
pub const I386_CONTEXT_SIZE: usize = 0x2cc;

/// i386 `CONTEXT` layout (Windows SDK `WOW64_CONTEXT`).
pub mod ctx32 {
    pub const CONTEXT_FLAGS: usize = 0x00;
    pub const FLOAT_SAVE: usize = 0x1c;
    pub const SEG_GS: usize = 0x8c;
    pub const SEG_FS: usize = 0x90;
    pub const SEG_ES: usize = 0x94;
    pub const SEG_DS: usize = 0x98;
    pub const EDI: usize = 0x9c;
    pub const ESI: usize = 0xa0;
    pub const EBX: usize = 0xa4;
    pub const EDX: usize = 0xa8;
    pub const ECX: usize = 0xac;
    pub const EAX: usize = 0xb0;
    pub const EBP: usize = 0xb4;
    pub const EIP: usize = 0xb8;
    pub const SEG_CS: usize = 0xbc;
    pub const EFLAGS: usize = 0xc0;
    pub const ESP: usize = 0xc4;
    pub const SEG_SS: usize = 0xc8;
    pub const EXTENDED: usize = 0xcc;
    pub const CONTEXT_I386: u32 = 0x0001_0000;
    pub const CONTROL: u32 = CONTEXT_I386 | 0x01;
    pub const INTEGER: u32 = CONTEXT_I386 | 0x02;
    pub const SEGMENTS: u32 = CONTEXT_I386 | 0x04;
    pub const FLOATING_POINT: u32 = CONTEXT_I386 | 0x08;
    pub const EXTENDED_REGISTERS: u32 = CONTEXT_I386 | 0x20;
    /// CONTROL | INTEGER | SEGMENTS | FLOATING_POINT | EXTENDED_REGISTERS
    pub const ALL: u32 = CONTEXT_I386 | 0x01 | 0x02 | 0x04 | 0x08 | 0x20;
}

/// Fill an i386 `CONTEXT` from the state of a 32-bit guest thread (every part; the caller's
/// `ContextFlags` are kept).
pub fn context_to_i386(c: &CpuState, out: &mut [u8; I386_CONTEXT_SIZE]) {
    context_to_i386_regs(c, out);
    context_to_i386_fp(c, out);
}

/// The x87 / SSE state a 32-bit `CONTEXT` holds, as plain words: equal keys = the same
/// FLOATING_SAVE_AREA and ExtendedRegisters (lets the WoW64 system-call path skip converting
/// an unchanged FPU state into the CPU area that already holds it).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fp32Key {
    /// [`crate::x87::X87`]'s bytes (repr(C), no padding: its last field `st_stale` ends at 160)
    x87: [u8; X87_BYTES],
    xmm: [[u64; 2]; 8],
    cw_sw_mxcsr: u64,
    /// FIP, FDP and FOP (zero without `CpuState::fpx`).
    ptrs: (u64, u64, u16),
}

const X87_BYTES: usize = 160;
const _: () = assert!(std::mem::offset_of!(crate::x87::X87, st_stale) + 4 == X87_BYTES);
const _: () = assert!(std::mem::size_of::<crate::x87::X87>() == X87_BYTES);

impl Default for Fp32Key {
    fn default() -> Self {
        Fp32Key {
            x87: [0xff; X87_BYTES],
            xmm: [[0; 2]; 8],
            cw_sw_mxcsr: u64::MAX,
            ptrs: (u64::MAX, u64::MAX, u16::MAX),
        }
    }
}

fn x87_bytes(c: &CpuState) -> &[u8; X87_BYTES] {
    // SAFETY: X87 is repr(C) with no padding in its first X87_BYTES bytes (asserted above).
    unsafe { &*(std::ptr::addr_of!(c.x87) as *const [u8; X87_BYTES]) }
}

pub fn fp32_key(c: &CpuState) -> Fp32Key {
    let mut xmm = [[0u64; 2]; 8];
    xmm.copy_from_slice(&c.xmm[..8]);
    Fp32Key {
        x87: *x87_bytes(c),
        xmm,
        cw_sw_mxcsr: c.x87_cw_sw as u64 | (c.mxcsr as u64) << 32,
        ptrs: (c.x87_fip, c.x87_fdp, c.x87_fop),
    }
}

impl Fp32Key {
    /// Whether `c`'s FPU state is the one this key was taken from (bitwise).
    pub fn matches(&self, c: &CpuState) -> bool {
        self.cw_sw_mxcsr == (c.x87_cw_sw as u64 | (c.mxcsr as u64) << 32)
            && self.xmm[..] == c.xmm[..8]
            && self.x87 == *x87_bytes(c)
            && self.ptrs == (c.x87_fip, c.x87_fdp, c.x87_fop)
    }
}

/// [`context_to_i386`] without the floating-point parts (FLOATING_SAVE_AREA and
/// ExtendedRegisters are left as they are).
pub fn context_to_i386_regs(c: &CpuState, out: &mut [u8; I386_CONTEXT_SIZE]) {
    use ctx32::*;
    let regs = [
        (EAX, 0usize),
        (ECX, 1),
        (EDX, 2),
        (EBX, 3),
        (ESP, 4),
        (EBP, 5),
        (ESI, 6),
        (EDI, 7),
    ];
    for (at, r) in regs {
        put(out, at, &(c.gpr[r] as u32).to_le_bytes());
    }
    put(out, EIP, &(c.rip as u32).to_le_bytes());
    put(out, EFLAGS, &(c.rflags() as u32).to_le_bytes());
    let sel = |v: i64| (v as u32).to_le_bytes();
    put(out, SEG_CS, &sel(crate::decode::SEL_CS));
    put(out, SEG_SS, &sel(crate::decode::SEL_DS));
    put(out, SEG_DS, &sel(crate::decode::SEL_DS));
    put(out, SEG_ES, &sel(crate::decode::SEL_DS));
    put(out, SEG_GS, &sel(crate::decode::SEL_DS));
    put(out, SEG_FS, &sel(crate::decode::SEL_FS));
}

/// The floating-point parts of [`context_to_i386`].
pub fn context_to_i386_fp(c: &CpuState, out: &mut [u8; I386_CONTEXT_SIZE]) {
    use ctx32::*;
    // one conversion, in place: the FNSAVE area takes the environment and the registers of
    // the image (the WoW64 system-call path does this per call)
    let (head, ext) = out.split_at_mut(EXTENDED);
    let fx: &mut [u8; 512] = (&mut ext[..512]).try_into().unwrap();
    crate::x87::fxsave_into(c, 8, fx);
    let fs = &mut head[FLOAT_SAVE..FLOAT_SAVE + 108];
    crate::x87::fsave_env_into(c, &mut fs[..28]);
    for i in 0..8 {
        fs[28 + 10 * i..38 + 10 * i].copy_from_slice(&fx[32 + 16 * i..42 + 16 * i]);
    }
}

/// Load a 32-bit guest thread's state from the parts of an i386 `CONTEXT` its `ContextFlags`
/// name (the FS base, the TEB32, is not part of a CONTEXT and stays).
pub fn context_from_i386(c: &mut CpuState, b: &[u8; I386_CONTEXT_SIZE]) {
    context_from_i386_regs(c, b);
    context_from_i386_fp(c, b);
}

/// [`context_from_i386`] without the floating-point parts (the FPU and SSE state is left as it
/// is: the WoW64 system-call path when the CONTEXT's are the ones it already holds).
pub fn context_from_i386_regs(c: &mut CpuState, b: &[u8; I386_CONTEXT_SIZE]) {
    use ctx32::*;
    // an i386 context is 32-bit code's: a thread that was in 64-bit code leaves it
    crate::interp::leave_code64(c);
    let flags = get4(b, CONTEXT_FLAGS);
    let has = |f: u32| flags & f == f;
    if has(INTEGER) {
        for (at, r) in [
            (EAX, 0usize),
            (ECX, 1),
            (EDX, 2),
            (EBX, 3),
            (ESI, 6),
            (EDI, 7),
        ] {
            c.gpr[r] = get4(b, at) as u64;
        }
    }
    if has(CONTROL) {
        c.gpr[reg::RSP] = get4(b, ESP) as u64;
        c.gpr[reg::RBP] = get4(b, EBP) as u64;
        c.rip = get4(b, EIP) as u64;
        c.set_rflags(get4(b, EFLAGS) as u64);
    }
}

/// The floating-point parts of [`context_from_i386`] its `ContextFlags` name.
pub fn context_from_i386_fp(c: &mut CpuState, b: &[u8; I386_CONTEXT_SIZE]) {
    use ctx32::*;
    let flags = get4(b, CONTEXT_FLAGS);
    let has = |f: u32| flags & f == f;
    if has(EXTENDED_REGISTERS) {
        let img: &[u8; 512] = b[EXTENDED..EXTENDED + 512].try_into().unwrap();
        crate::x87::load_fxsave_image(c, img, 8);
    } else if has(FLOATING_POINT) {
        let mut img = [0u8; 108];
        img.copy_from_slice(&b[FLOAT_SAVE..FLOAT_SAVE + 108]);
        crate::x87::load_fsave_image(c, &img);
    }
}

/// `PF_*` processor features the emulator reports for 64-bit code: the process's CPUID
/// profile ([`crate::cpuid::pf_mask`]), the same mask the PE sides return.
pub fn is_processor_feature_present(feature: u32) -> bool {
    feature < 64 && crate::cpuid::pf_mask(crate::cpuid::table(), false) >> feature & 1 != 0
}

/// Why [`Cpu64::simulate`] stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Returned to the given address (the caller's native return point).
    Returned(u64),
    /// A guest fault, to be raised as a Windows exception at `CpuState::rip`.
    Fault(Fault),
}

/// One guest thread's CPU: the state `BeginSimulation`/`DispatchJump` run and the
/// `CONTEXT` views ntdll asks for.
pub struct Cpu64 {
    pub emu: Emulator,
    pub state: CpuState,
}

impl Cpu64 {
    /// `ThreadInit`: a fresh CPU for the calling thread.
    pub fn thread_init(mode: Mode) -> Self {
        Cpu64 {
            emu: Emulator::new(mode),
            state: CpuState::new(),
        }
    }

    /// Run guest code until control returns to `return_to` (the native caller), calling
    /// `native(addr, state)` whenever guest code calls into native (EC) code: that is the
    /// entry-thunk path (arguments in the Windows x64 registers, result in RAX/XMM0), after
    /// which the guest return address is popped as `__os_arm64x_dispatch_ret` does.
    ///
    /// # Safety
    /// Guest code, data and stack must be mapped; `native` must implement the functions at
    /// the addresses the emulator's native check reports.
    pub unsafe fn simulate(
        &mut self,
        return_to: u64,
        mut native: impl FnMut(u64, &mut CpuState),
    ) -> Stop {
        self.emu.add_exit(return_to);
        loop {
            // SAFETY: this fn's contract (guest code, data and stack are mapped) is `run`'s
            match unsafe { self.emu.run(&mut self.state) } {
                Exit::Boundary(a) if a == return_to => return Stop::Returned(a),
                Exit::Boundary(a) => {
                    native(a, &mut self.state);
                    // x64 `ret` on behalf of the native callee
                    let sp = self.state.gpr[reg::RSP];
                    // SAFETY: the guest stack is mapped (caller's contract).
                    self.state.rip = unsafe { mem::read(sp, 8) };
                    self.state.gpr[reg::RSP] = sp + 8;
                }
                Exit::Fault(f) => return Stop::Fault(f),
            }
        }
    }

    /// `BTCpu64FlushInstructionCache` / `NotifyMemoryProtect` / `NotifyUnmapViewOfSection`:
    /// guest code in the range may have changed. A null base with size 0 is the whole process
    /// ([`crate::jit::flush_request`]).
    pub fn flush_instruction_cache(&mut self, addr: u64, size: u64) {
        let (addr, size) = crate::jit::flush_request(addr, size);
        self.emu.flush(addr, size);
    }
}

/// CONTEXT_i386_DEBUG_REGISTERS and CONTEXT_AMD64_DEBUG_REGISTERS (ContextFlags bits).
pub const CONTEXT_I386_DEBUG: u32 = 0x0001_0010;
pub const CONTEXT_AMD64_DEBUG: u32 = 0x0010_0010;
/// Dr0..Dr3, Dr6, Dr7 in an i386 CONTEXT (DWORDs) and an AMD64 one (DWORD64s).
const I386_DR: [usize; 6] = [0x04, 0x08, 0x0c, 0x10, 0x14, 0x18];
const AMD64_DR: [usize; 6] = [0x48, 0x50, 0x58, 0x60, 0x68, 0x70];

fn dr_slots(d: &mut crate::state::DebugRegs) -> [&mut u64; 6] {
    let [a, b, c, e] = &mut d.dr;
    [a, b, c, e, &mut d.dr6, &mut d.dr7]
}

/// The debug registers of an i386 (`wide` false) or AMD64 CONTEXT when its ContextFlags name
/// them, else None (the thread keeps its own).
pub fn debug_from_context(b: &[u8], wide: bool) -> Option<crate::state::DebugRegs> {
    let flags = u32::from_le_bytes(b.get(0x30 * wide as usize..)?.get(..4)?.try_into().ok()?);
    let want = if wide {
        CONTEXT_AMD64_DEBUG
    } else {
        CONTEXT_I386_DEBUG
    };
    if flags & want != want {
        return None;
    }
    let mut d = crate::state::DebugRegs::default();
    let offs = if wide { AMD64_DR } else { I386_DR };
    for (slot, off) in dr_slots(&mut d).into_iter().zip(offs) {
        *slot = if wide {
            u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?)
        } else {
            u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?) as u64
        };
    }
    Some(d)
}

/// Store the debug registers into an i386 or AMD64 CONTEXT (the bytes only; ContextFlags is the
/// caller's).
pub fn debug_to_context(d: &crate::state::DebugRegs, out: &mut [u8], wide: bool) {
    let mut d = *d;
    let offs = if wide { AMD64_DR } else { I386_DR };
    for (slot, off) in dr_slots(&mut d).into_iter().zip(offs) {
        if wide {
            out[off..off + 8].copy_from_slice(&slot.to_le_bytes());
        } else {
            out[off..off + 4].copy_from_slice(&(*slot as u32).to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_round_trip() {
        let mut c = CpuState::new();
        for r in 0..16 {
            c.gpr[r] = 0x1111 * (r as u64 + 1);
            c.xmm[r] = [r as u64, !(r as u64)];
        }
        c.rip = 0x1_4000_1234;
        c.set_rflags(0x8d5 | 0x400);
        c.mxcsr = 0x1fa0;
        let mut b = [0u8; AMD64_CONTEXT_SIZE];
        context_to_amd64(&c, &mut b);
        // fixed offsets of the Windows SDK layout
        assert_eq!(get8(&b, 0x80), c.gpr[1], "Rcx at 0x80");
        assert_eq!(get8(&b, 0x98), c.gpr[4], "Rsp at 0x98");
        assert_eq!(get8(&b, 0x1a0 + 16), 1, "Xmm1 at 0x1b0");
        let mut d = CpuState::new();
        context_from_amd64(&mut d, &b);
        assert_eq!(
            (d.gpr, d.rip, d.xmm, d.mxcsr),
            (c.gpr, c.rip, c.xmm, c.mxcsr)
        );
        assert_eq!(d.rflags(), c.rflags());
    }

    /// The context Wine's ARM64EC dispatcher hands BeginSimulation (zeroed FltSave)
    /// keeps the thread's x87 state; after a raised #MF its exception is cleared.
    #[test]
    fn arm64ec_context_keeps_x87() {
        let mut c = CpuState::new();
        c.fpx = crate::fpx::Switch::On as u8;
        c.x87_cw_sw = 0x027f | 0x0020 << 16;
        c.x87.st[7] = 1.5;
        c.x87.top = 7;
        c.x87.tags = 0x80;
        c.x87_fip = 0x1_4000_1000;
        let mut b = [0u8; AMD64_CONTEXT_SIZE];
        put(&mut b, ctx::CONTEXT_FLAGS, &ctx::FLAGS_FULL.to_le_bytes());
        put(&mut b, ctx::MXCSR, &0x1fa1u32.to_le_bytes());
        put(&mut b, ctx::RIP, &0x1_4000_2000u64.to_le_bytes());

        let mut plain = c.clone();
        context_from_amd64(&mut plain, &b);
        assert_eq!(
            crate::fpx::x87_unmasked(plain.x87_cw_sw),
            0x3f,
            "the zeroed FltSave unmasks all"
        );

        let before = c.clone();
        context_from_arm64ec(&mut c, &b, false);
        assert_eq!((c.rip, c.mxcsr), (0x1_4000_2000, 0x1fa1));
        assert_eq!(c.x87_cw_sw, before.x87_cw_sw);
        assert_eq!((c.x87, c.x87_fip), (before.x87, before.x87_fip));

        c.x87_cw_sw = 0x025f | (0x0020 | 0x0080 | 0x8000 | 7 << 11) << 16;
        assert!(crate::fpx::x87_pending(c.x87_cw_sw));
        context_from_arm64ec(&mut c, &b, true);
        assert_eq!(
            c.x87_cw_sw,
            0x025f | (7 << 11) << 16,
            "FNCLEX: TOP and CW stay"
        );
        assert!(!crate::fpx::x87_pending(c.x87_cw_sw));
    }

    /// X87-CTX: the environment a handler sees and what it writes back; TOP and the tags stay
    /// the thread's; contexts without a cookie or CONTEXT_FLOATING_POINT carry none.
    #[test]
    fn x87_env_through_a_context() {
        let mut c = CpuState::new();
        c.fpx = crate::fpx::Switch::On as u8;
        c.x87_cw_sw = 0x0272 | (0x8084 | 7 << 11) << 16;
        c.x87.top = 7;
        c.x87.tags = 0x80;
        c.x87_fop = 0x5f1;
        c.x87_fip = 0x1_4000_1550;
        c.x87_fdp = 0x7fff_0010;
        let mut b = [0u8; AMD64_CONTEXT_SIZE];
        put(&mut b, ctx::CONTEXT_FLAGS, &ctx::FLAGS_FULL.to_le_bytes());
        x87_env_to_context(&c, &mut b, 0x1234_5678_9abc_def1);
        let f = ctx::FLTSAVE;
        assert_eq!(get4(&b, f), 0x0272 | (0x8084 | 7 << 11) << 16);
        assert_eq!(b[f + 4], 0x80);
        assert_eq!(
            (get8(&b, f + 8), get8(&b, f + 16)),
            (0x1_4000_1550, 0x7fff_0010)
        );
        assert_eq!(get4(&b, f + 4) >> 16, 0x5f1);
        assert_eq!(x87_env_cookie(&b), Some(0x1234_5678_9abc_def1));
        assert_eq!(X87_ENV_COOKIE, ctx::FLTSAVE + 464);

        // the handler masks zero-divide and clears the flags (mask and retry); its TOP and tag
        // bytes are ignored
        put(&mut b, f, &0x0276u16.to_le_bytes());
        put(&mut b, f + 2, &((3u16 << 11) | 0x80 | 0x04).to_le_bytes());
        b[f + 4] = 0;
        let mut d = c.clone();
        d.x87_fop = 0;
        d.x87_fip = 0;
        x87_env_from_context(&mut d, &b);
        assert_eq!(
            d.x87_cw_sw,
            0x0276 | (7 << 11) << 16 | 0x04 << 16,
            "ES and B dropped (masked), live TOP kept"
        );
        assert_eq!((d.x87.top, d.x87.tags, d.x87_fop), (7, 0x80, 0x5f1));
        assert_eq!((d.x87_fip, d.x87_fdp), (0x1_4000_1550, 0x7fff_0010));

        // an unmasked flag left set: ES and B set again (the waiting instruction faults)
        put(&mut b, f, &0x0272u16.to_le_bytes());
        x87_env_from_context(&mut d, &b);
        assert!(crate::fpx::x87_pending(d.x87_cw_sw));
        assert_eq!(d.x87_cw_sw >> 16 & 0x8080, 0x8080);

        let zeroed = {
            let mut z = [0u8; AMD64_CONTEXT_SIZE];
            put(&mut z, ctx::CONTEXT_FLAGS, &ctx::FLAGS_FULL.to_le_bytes());
            z
        };
        assert_eq!(x87_env_cookie(&zeroed), None, "no cookie");
        let mut no_fp = b;
        put(
            &mut no_fp,
            ctx::CONTEXT_FLAGS,
            &(ctx::FLAGS_FULL & !0x8).to_le_bytes(),
        );
        assert_eq!(x87_env_cookie(&no_fp), None, "no CONTEXT_FLOATING_POINT");
    }

    #[test]
    fn ec_mapping_is_a_permutation() {
        let mut seen = [false; 32];
        for &h in EC_GPR.iter() {
            assert!(!seen[h as usize]);
            seen[h as usize] = true;
        }
        for &h in EC_EMULATOR_GPRS.iter() {
            assert!(!seen[h as usize], "emulator register x{h} is guest-mapped");
        }
    }
}
