//! `vmmate-x86`: VMMate's own x86-64 emulator for Apple Silicon (phase 1).
//!
//! Windows app code (x86-64) runs on a native arm64 Wine through this crate:
//! a decoder ([`decode`]), a reference interpreter ([`interp`]) and an arm64 JIT ([`jit`]) over a
//! per-thread [`CpuState`] with lazy flags ([`flags`]). Guest memory is the host address space
//! ([`mem`]). [`btcpu`] is the integration point for Wine's emulator-DLL interface (xtajit64 /
//! xtajit), [`pe`] maps a PE image for the end-to-end milestone. Design and measurements:
//! `docs/designs/x86-emulator.md`.
//!
//! Licence note: written from the Intel SDM and the Arm ARM; ideas (lazy flags, block
//! chaining, TSO via LDAPR/STLR) are common emulator practice, also in FEX-Emu (MIT) and
//! Box64 (MIT), which we read as references: see NOTICE section 6.

pub mod btcpu;
pub mod cpuid;
pub mod decode;
pub mod flags;
pub mod fpx;
pub mod interp;
pub mod jit;
pub mod mem;
pub mod pe;
pub mod rand;
pub mod simdl;
pub mod state;
#[doc(hidden)]
pub mod testkit;
pub mod x87;

pub use interp::Fault;
pub use state::CpuState;

/// Which executor runs guest code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Decode and interpret every instruction.
    Interp,
    /// Translate basic blocks to arm64 (falls back to the interpreter per instruction).
    Jit,
}

/// Why [`Emulator::run`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The guest reached a registered exit address (a native-code boundary).
    Boundary(u64),
    /// The guest faulted; `CpuState::rip` points at the faulting instruction.
    Fault(Fault),
}

/// An emulator instance (one per process; per-thread state lives in [`CpuState`]).
pub struct Emulator {
    mode: Mode,
    exits: jit::AddrSet,
    native: Option<std::sync::Arc<dyn Fn(u64) -> bool + Send + Sync>>,
    jit: Option<jit::JitThread>,
    /// Debug registers in interpreter mode (the JIT keeps its own, [`jit::JitThread::dbg`]).
    dbg: std::sync::Arc<state::DebugCell>,
    /// `jit::Config::fp_exceptions` for interpreter mode ([`CpuState::fpx`]; the JIT's thread
    /// keeps its own).
    fpx: u8,
    /// `jit::Config::simd_lower` for interpreter mode ([`CpuState::simdl`]).
    simdl: u8,
}

/// An argument of [`Emulator::call`].
#[derive(Clone, Copy, Debug)]
pub enum Arg {
    Int(u64),
    F64(f64),
    F32(f32),
}

/// Return address used by [`Emulator::call_win64`]: never valid guest code.
pub const CALL_RETURN_MAGIC: u64 = 0x0000_7fff_dead_0000;

impl Emulator {
    pub fn new(mode: Mode) -> Self {
        Self::with_config(mode, jit::Config::default())
    }

    pub fn with_config(mode: Mode, cfg: jit::Config) -> Self {
        mem::set_split_lock_exact(cfg.split_lock_exact);
        let jit = (mode == Mode::Jit).then(|| jit::JitThread::new(jit::SharedJit::new(cfg)));
        Emulator {
            mode,
            exits: jit::AddrSet::default(),
            native: None,
            jit,
            dbg: Default::default(),
            // (the interpreter's switch as the JIT's: VMMATE_X86_LEVERS_FORCE in tests)
            fpx: jit::levers_forced(cfg).fp_exceptions as u8,
            simdl: jit::levers_forced(cfg).simd_lower as u8,
        }
    }

    /// A JIT emulator for one more thread of a process, sharing `shared`'s translations.
    pub fn with_shared(shared: std::sync::Arc<jit::SharedJit>) -> Self {
        Emulator {
            mode: Mode::Jit,
            exits: jit::AddrSet::default(),
            native: None,
            jit: Some(jit::JitThread::new(shared)),
            dbg: Default::default(),
            fpx: 0,
            simdl: 0,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The thread's live debug registers. A host that loads or stores contexts while the
    /// thread may be inside [`Emulator::run`] (a suspension's delivery at a safe point) keeps
    /// this handle and goes through it, never through the `Emulator` (which `run` borrows
    /// mutably meanwhile).
    pub fn debug_cell(&self) -> std::sync::Arc<state::DebugCell> {
        self.jit.as_ref().map_or(&self.dbg, |j| &j.dbg).clone()
    }

    /// The thread's debug registers (DR6 as the last #DB left it).
    pub fn debug_regs(&self) -> state::DebugRegs {
        self.jit.as_ref().map_or(&self.dbg, |j| &j.dbg).load()
    }

    /// Load the thread's debug registers (a context with CONTEXT_DEBUG_REGISTERS).
    pub fn set_debug_regs(&self, d: state::DebugRegs) {
        self.jit.as_ref().map_or(&self.dbg, |j| &j.dbg).store(d);
    }

    /// Register an address at which guest execution leaves the emulator (native code, thunk,
    /// or the end of a test snippet).
    pub fn add_exit(&mut self, addr: u64) {
        self.exits.insert(addr);
        if let Some(j) = &self.jit {
            j.shared().lock().add_exit(addr);
        }
    }

    /// Bind a native implementation to guest address `addr` (i386 JIT, jit::native): false
    /// in interpreter mode (the caller registers an exit instead).
    pub fn bind_native(&mut self, addr: u64, b: jit::native::NativeBind) -> bool {
        match &self.jit {
            Some(j) => {
                j.shared().lock().bind_native(addr, b);
                true
            }
            None => false,
        }
    }

    /// Remove a native binding made with [`Emulator::bind_native`] (the x86 code alone runs
    /// at `addr` from its next translation on).
    pub fn unbind_native(&mut self, addr: u64) {
        if let Some(j) = &self.jit {
            j.shared().lock().unbind_native(addr);
        }
    }

    /// Treat every address for which `f` holds as native code: guest control reaching one
    /// leaves the emulator with [`Exit::Boundary`] (in ARM64EC: the EC code map).
    pub fn set_native_check(&mut self, f: impl Fn(u64) -> bool + Send + Sync + 'static) {
        let f: std::sync::Arc<dyn Fn(u64) -> bool + Send + Sync> = std::sync::Arc::new(f);
        if let Some(j) = &self.jit {
            j.shared().lock().set_native_check(f.clone());
        }
        self.native = Some(f);
    }

    /// The process's ARM64EC code bitmap for inline native calls (see `jit::Config::inline_ec`).
    pub fn set_ec_bitmap(&mut self, map: u64) {
        if let Some(j) = &self.jit {
            j.shared().lock().set_ec_bitmap(map);
        }
    }

    /// See `jit::Jit::set_stage_miss` and `jit::Jit::set_stage_always`.
    pub fn set_stage_miss(&mut self, mode: u8, always: bool) {
        if let Some(j) = &self.jit {
            let mut g = j.shared().lock();
            g.set_stage_miss(mode);
            g.set_stage_always(always);
        }
    }

    /// See `jit::Jit::set_x64_resolver`.
    pub fn set_x64_resolver(&mut self, f: unsafe extern "C" fn(u64) -> u64) {
        if let Some(j) = &self.jit {
            j.shared().lock().set_x64_resolver(f);
        }
    }

    /// Guest code in `[addr, addr+len)` changed (or was unmapped): drop its translations.
    pub fn invalidate(&mut self, addr: u64, len: u64) {
        if let Some(j) = &self.jit {
            let _s = jit::lockprof::Site::new(jit::lockprof::INVAL);
            j.shared().lock().invalidate(addr, len);
        }
    }

    /// [`Self::invalidate`] of the range of an instruction-cache flush request
    /// ([`jit::flush_request`]): the blocks a flush of the whole process drops are counted
    /// ([`jit::Jit::invalidate_flush`]).
    pub fn flush(&mut self, addr: u64, len: u64) {
        if let Some(j) = &self.jit {
            let _s = jit::lockprof::Site::new(jit::lockprof::INVAL);
            j.shared().lock().invalidate_flush(addr, len);
        }
    }

    pub fn jit_stats(&self) -> Option<jit::Stats> {
        self.jit.as_ref().map(|j| j.shared().lock().stats())
    }

    /// The JIT's blocks as (guest entry, host address, host bytes) (tests/align.rs).
    #[doc(hidden)]
    pub fn jit_block_hosts(&self) -> Vec<(u64, usize, usize)> {
        self.jit
            .as_ref()
            .map_or_else(Vec::new, |j| j.shared().lock().block_hosts())
    }

    /// Run guest code from `cpu.rip` until it reaches an exit address or faults.
    ///
    /// # Safety
    /// Guest code and all memory it touches must be mapped in this process (identity mapping).
    pub unsafe fn run(&mut self, cpu: &mut CpuState) -> Exit {
        let inside = mem::Inside::enter(cpu);
        if let Some(j) = &mut self.jit {
            // SAFETY: this fn's contract (guest code and memory are mapped) is `Jit::run`'s
            return unsafe { j.run(cpu) };
        }
        cpu.fpx = self.fpx;
        cpu.simdl = self.simdl;
        interp::sync_fpsr(cpu);
        loop {
            if inside.is_some() {
                mem::park();
            }
            if self.exits.contains(&cpu.rip) || self.native.as_ref().is_some_and(|f| f(cpu.rip)) {
                return Exit::Boundary(cpu.rip);
            }
            let tf = cpu.flags.rflags & state::fl::TF != 0;
            // debug registers: an execute breakpoint faults before the instruction, a data
            // breakpoint traps after it (as on the JIT's single-step path)
            let dbg_on = self.dbg.active();
            if dbg_on && interp::dbg_exec_fault(&self.dbg, cpu) {
                return Exit::Fault(Fault::SingleStep);
            }
            // SAFETY: this fn's contract (guest code at rip is mapped)
            let acc = dbg_on.then(|| unsafe { interp::dbg_accesses(cpu) });
            // (with TF or breakpoints a REP string instruction runs one iteration at a time)
            // SAFETY: this fn's contract (guest code and memory are mapped) is `step`'s
            let r = match (tf || dbg_on)
                .then(|| unsafe { interp::step_rep_iteration(cpu) })
                .flatten()
            {
                // (RF as the iteration left it: set while iterations remain)
                Some(r) => r,
                None => {
                    // SAFETY: as above.
                    let r = unsafe { interp::step(cpu) };
                    cpu.flags.rflags &= !state::RF;
                    r
                }
            };
            if let Err(f) = r {
                return Exit::Fault(f);
            }
            // a data breakpoint the instruction hit or the trap flag: one #DB after it (TF
            // cleared as Windows reports it)
            if interp::dbg_trap(&self.dbg, cpu, acc, tf) {
                return Exit::Fault(Fault::SingleStep);
            }
        }
    }

    /// Call the guest function at `f` with the Windows x64 calling convention: integer args in
    /// RCX, RDX, R8, R9 then the stack, 32-byte home space. Returns RAX.
    ///
    /// # Safety
    /// As [`Emulator::run`]; `stack_top` must point just past writable stack memory.
    pub unsafe fn call_win64(
        &mut self,
        cpu: &mut CpuState,
        f: u64,
        args: &[u64],
        stack_top: u64,
    ) -> Result<u64, Fault> {
        let a: Vec<Arg> = args.iter().map(|&v| Arg::Int(v)).collect();
        // SAFETY: this fn's contract is `call`'s: guest code and the stack below `stack_top` are mapped
        unsafe { self.call(cpu, f, &a, stack_top) }?;
        Ok(cpu.gpr[state::reg::RAX])
    }

    /// Call `f` with mixed integer/floating-point arguments (Windows x64: argument k uses
    /// RCX/RDX/R8/R9 or XMM0..3 by position, the rest go on the stack). Results are in
    /// `cpu.gpr[RAX]` / `cpu.xmm[0]`.
    ///
    /// # Safety
    /// As [`Emulator::call_win64`].
    pub unsafe fn call(
        &mut self,
        cpu: &mut CpuState,
        f: u64,
        args: &[Arg],
        stack_top: u64,
    ) -> Result<(), Fault> {
        const ARG_REGS: [usize; 4] = [
            state::reg::RCX,
            state::reg::RDX,
            state::reg::R8,
            state::reg::R9,
        ];
        let stack_args = args.len().saturating_sub(4) as u64;
        // RSP % 16 == 8 at function entry (the return address was just pushed)
        let mut sp = (stack_top & !15) - 8 * ((stack_args + 1) & !1) - 32 - 8;
        if !(sp + 8).is_multiple_of(16) {
            sp -= 8;
        }
        for (k, a) in args.iter().enumerate() {
            let bits = match *a {
                Arg::Int(v) => v,
                Arg::F64(x) => x.to_bits(),
                Arg::F32(x) => x.to_bits() as u64,
            };
            if k < 4 {
                match a {
                    Arg::Int(_) => cpu.gpr[ARG_REGS[k]] = bits,
                    _ => cpu.xmm[k] = [bits, 0],
                }
            } else {
                // SAFETY: a stack argument slot below `stack_top`, mapped by this fn's contract
                unsafe { mem::write(sp + 8 + 32 + 8 * (k as u64 - 4), 8, bits) };
            }
        }
        // SAFETY: the return-address slot at `sp`, below `stack_top`, mapped by this fn's contract
        unsafe { mem::write(sp, 8, CALL_RETURN_MAGIC) };
        cpu.gpr[state::reg::RSP] = sp;
        cpu.rip = f;
        if !self.exits.contains(&CALL_RETURN_MAGIC) {
            self.add_exit(CALL_RETURN_MAGIC);
        }
        // SAFETY: this fn's contract (guest code and stack are mapped) is `run`'s
        match unsafe { self.run(cpu) } {
            Exit::Boundary(CALL_RETURN_MAGIC) => Ok(()),
            Exit::Boundary(_) => Err(Fault::GeneralProtection),
            Exit::Fault(f) => Err(f),
        }
    }
}
