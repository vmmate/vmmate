//! The harness of the differential oracle (docs/designs/x86-difforacle.md): run a generated
//! program under the interpreter (the oracle) and under each tier, resume after every fault at a
//! generated fault site (as an SEH handler that skips the instruction would), record the full
//! state at every fault and at the end, and compare.
//!
//! A tier is anything that implements [`Tier`]: it hands out an [`Engine`] (run guest code from
//! a state until an exit address or a fault, drop translations of a range). [`EmuTier`] is a
//! `vmmate_x86::Emulator` with a `Mode` and a `jit::Config` (tier 1 under any lever set, tier-1
//! regions, tier 2); a new tier either becomes a `Config` switch (then a preset or a
//! `VMMATE_X86_DIFFORACLE_TIERS` entry names it) or implements `Engine` itself.

use super::progen::{self, Layout, Patch, Program};

#[path = "allon.rs"]
pub mod allon;
use vmmate_x86::jit::Config;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode, testkit};

/// Fault events per run at most (a fault in a loop repeats); the run stops after them.
pub const MAX_EVENTS: usize = 48;

/// Something that runs guest code.
pub trait Engine {
    fn add_exit(&mut self, addr: u64);
    /// Run from `cpu.rip` until an exit address or a fault (`cpu.rip` at the faulting
    /// instruction).
    ///
    /// # Safety
    /// The guest code and every address it touches are mapped (the harness's windows).
    unsafe fn run(&mut self, cpu: &mut CpuState) -> Exit;
    /// Guest code in `[addr, addr + len)` changed: drop its translations (Wine's
    /// NtFlushInstructionCache). x86 needs no such call, so the harness makes it only sometimes.
    fn invalidate(&mut self, addr: u64, len: u64);
}

impl Engine for Emulator {
    fn add_exit(&mut self, addr: u64) {
        Emulator::add_exit(self, addr)
    }
    unsafe fn run(&mut self, cpu: &mut CpuState) -> Exit {
        // SAFETY: the caller's contract is Emulator::run's.
        unsafe { Emulator::run(self, cpu) }
    }
    fn invalidate(&mut self, addr: u64, len: u64) {
        Emulator::invalidate(self, addr, len)
    }
}

/// An executor under test (or the oracle).
pub trait Tier {
    fn name(&self) -> &str;
    /// Whether it runs 32-bit (i386) code.
    fn runs32(&self) -> bool {
        true
    }
    /// Whether it keeps MXCSR.DE (the JIT does only with `Config::exact_de`).
    fn tracks_de(&self) -> bool;
    /// Whether its arithmetic flags at a fault are the instruction's (else they are not
    /// compared at faults; documented per tier).
    fn precise_fault_flags(&self) -> bool {
        true
    }
    /// Whether it turns an access to an inaccessible page into Fault::PageFault (Mode::Interp
    /// cannot: the process takes the signal); programs with such sites skip it.
    fn takes_page_faults(&self) -> bool {
        true
    }
    /// Whether code on a page the smc table gave up on stays exact (the JIT: only with
    /// `Config::given_up_checks`); if not, differences from the event whose run gave a page
    /// up are known (`smc-given-up`, finding F4).
    fn checks_given_up(&self) -> bool {
        false
    }
    /// The same tier with that check on, if it has one: an `smc-given-up` difference counts as
    /// known only when this variant matches the oracle (so a bug the give-up would hide shows).
    fn given_up_variant(&self) -> Option<Box<dyn Tier>> {
        None
    }
    /// A fresh engine for one program.
    fn engine(&self, bits32: bool) -> Box<dyn Engine>;
}

/// The emulator in a mode and configuration.
pub struct EmuTier {
    pub name: String,
    pub mode: Mode,
    pub cfg: Config,
}

impl Tier for EmuTier {
    fn name(&self) -> &str {
        &self.name
    }
    fn tracks_de(&self) -> bool {
        self.mode == Mode::Interp || self.cfg.exact_de || self.cfg.interp_only
    }
    fn takes_page_faults(&self) -> bool {
        self.mode == Mode::Jit
    }
    /// The JIT's flags at a fault are the instruction's only under `Config::fault_flags` (the
    /// engine's default; off in `Config::default`), which turns tier 2 off; the interpreter's
    /// always are.
    fn precise_fault_flags(&self) -> bool {
        self.mode == Mode::Interp || self.cfg.interp_only || self.cfg.fault_flags
    }
    fn checks_given_up(&self) -> bool {
        self.mode == Mode::Interp || self.cfg.interp_only || self.cfg.given_up_checks
    }
    fn given_up_variant(&self) -> Option<Box<dyn Tier>> {
        Some(Box::new(EmuTier {
            name: format!("{}+givenup", self.name),
            mode: self.mode,
            cfg: Config {
                given_up_checks: true,
                ..self.cfg
            },
        }))
    }
    fn engine(&self, bits32: bool) -> Box<dyn Engine> {
        let cfg = Config { bits32, ..self.cfg };
        Box::new(Emulator::with_config(self.mode, cfg))
    }
}

/// The oracle: the interpreter, every instruction run by it as the JIT's interpreter helper
/// (`Config::interp_only`), which is the interpreter's code with the JIT's guest-fault handling
/// round it: Mode::Interp cannot take a fault of an inaccessible page (tests/xregion.rs). The
/// plain interpreter runs as the tier `interp` on the programs without such faults.
pub fn oracle() -> EmuTier {
    EmuTier {
        name: "oracle".into(),
        mode: Mode::Jit,
        cfg: Config {
            interp_only: true,
            ..Config::default()
        },
    }
}

/// The MXCSR flags the JIT's x87 arithmetic sets (finding F1): every exception flag (IE, DE,
/// ZE, OE, UE, PE), since host FPSR's cumulative bits are MXCSR's; the integration campaign saw
/// OE and UE from overflowing and underflowing x87 arithmetic in every JIT tier, t1 included.
const X87_MXCSR: u32 = 0x3f;

/// The tier presets (names for VMMATE_X86_DIFFORACLE_TIERS):
/// - interp: the plain interpreter (Mode::Interp; programs without page faults only);
/// - t1: tier 1, `Config::default()`;
/// - levers: tier 1 with every control-transfer, flag and form lever and the inline caches;
/// - engine: what xtajit runs by default (levers, fault flag records, the x87 levers, regions
///   and AVXQ as their switches say);
/// - region: tier-1 local regions (REGION) with fault flag records;
/// - dispatch2: XPERF-79B's arms together (DISPATCH2, REGION, AVXQ over the levers);
/// - t2: tier 2 (XO1 regions after 2 profiled iterations; i386 too: TIER2_I386);
/// - t2-levers: tier 2 over the levers;
/// - allon, allon-t2: the shipping translator (allon.txt: every default-on and about-to-be-on
///   switch), at tier 1 and over tier 2; `allon+lever+lever` adds levers.
///
/// A custom entry is `name=lever+lever` (jit::Config::with_levers names; `t2:N` sets
/// Config::tier2 = N and Config::tier2_i386).
pub fn preset(spec: &str) -> Option<EmuTier> {
    if let Some(base) = spec.strip_suffix("+givenup") {
        let mut t = preset(base)?;
        t.name = spec.into();
        t.cfg.given_up_checks = true;
        return Some(t);
    }
    if spec == "givenup" {
        // (the engine exactly, switches included, with the check: F4's fix)
        let mut t = preset("engine+givenup")?;
        t.name = spec.into();
        return Some(t);
    }
    if spec == "interp" {
        return Some(EmuTier {
            name: "interp".into(),
            mode: Mode::Interp,
            cfg: Config::default(),
        });
    }
    // SIMDLOWER (Config::simd_lower) changes RCP/RSQRT's bits: the interpreter follows it
    if spec == "interp-simdlower" {
        return Some(EmuTier {
            name: spec.into(),
            mode: Mode::Interp,
            cfg: Config {
                simd_lower: true,
                ..Config::default()
            },
        });
    }
    // DEFAULT-ON AUDIT: the shipping translator (allon.txt and allon::on), at tier 1
    // (allon) and with tier 2 after 2 profiled iterations (allon-t2); `allon-x64` / `allon-x64-t2`
    // clear `nzcv_carrier` to match the x64 shipping default (37829ef028) so x64 S-1 (`jcc_sink`,
    // `v8_codegen`) executes; `allon+a+b` and `allon-t2+a+b` add levers
    if let Some(rest) = spec.strip_prefix("allon") {
        let (x64, rest) = match rest.strip_prefix("-x64") {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (t2, rest) = match rest.strip_prefix("-t2") {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let extra = match rest {
            "" => String::new(),
            r => r.strip_prefix('+')?.replace('+', ","),
        };
        let mut cfg = allon::on(Config::default(), "");
        if x64 {
            cfg.nzcv_carrier = false;
        }
        if !extra.is_empty() {
            cfg = cfg.with_levers(&extra)?;
        }
        if t2 {
            cfg.tier2 = 2;
            cfg.tier2_i386 = true;
        }
        return Some(EmuTier {
            name: spec.into(),
            mode: Mode::Jit,
            cfg,
        });
    }
    let (name, levers) = match spec.split_once('=') {
        Some((n, l)) => (n, l.replace('+', ",")),
        None => (
            spec,
            match spec {
                "t1" => "".into(),
                "levers" => "every,ic".into(),
                "engine" => "every,ic,fault_flags,x87_t1".into(),
                "region" => "region,fault_flags".into(),
                "dispatch2" => "every,ic,fault_flags,dispatch2,region,avxq".into(),
                "t2" => "t2:2".into(),
                "t2-levers" => "every,ic,t2:2".into(),
                // XLAT-LINK (Config::t2_poll, Config::t2_ret_fwd) over tier 2, and over the levers
                "t2link" => "t2:2,t2poll,t2retfwd".into(),
                "t2link-levers" => "every,ic,fault_flags,t2:2,t2poll,t2retfwd".into(),
                // XLAT-LINK (Config::call_lit, Config::ring_fault) over the engine's levers
                "t1link" => "every,ic,fault_flags,x87_t1,dispatch2,region,calllit,ringfault".into(),
                // XPERF-FLAGINL (Config::flag_inline) beside the engine's levers, and alone
                "flaginl" => "every,ic,fault_flags,x87_t1,flaginl".into(),
                "flaginl-t1" => "flaginl".into(),
                // XLAT-2X PUSHIDX (Config::push_index) beside the engine's levers (DISPATCH2 is
                // on in the engine: its CALL/RET pushes use the same writeback forms), and alone
                "pushidx" => "every,ic,fault_flags,x87_t1,dispatch2,pushidx".into(),
                "pushidx-t1" => "pushidx".into(),
                // XPERF-ADDR32FOLD (Config::addr32_fold; i386 only) beside the engine's levers
                "addr32fold" => "every,ic,fault_flags,x87_t1,addr32fold".into(),
                // CALLINL (Config::call_inline) beside the engine's levers, and alone
                "callinl" => "every,ic,fault_flags,x87_t1,callinl".into(),
                "callinl-t1" => "callinl".into(),
                // CALLINL-U and CALLINL-X87 (Config::call_inline_unit, call_inline_x87) in function
                // units beside the engine's levers (x87 double and static runs included), and with
                // call continuations alone
                "callinl-unit" => {
                    "every,ic,fault_flags,x87_t1,x87_f64,x87_range,x87_static,unit,callinl_unit,callinl_x87"
                        .into()
                }
                "callinl-unit-t1" => "call_cont,unit,callinl_unit,callinl_x87".into(),
                // I386-FSCOPE (Config::fscope): FLAGS2's pending records across inlined CALLs and
                // RETs and direct CALLs, in blocks and in function units, with and without the
                // NZCV carrier (the engine's tier-3 set)
                "fscope" => "every,ic,fault_flags,x87_t1,statemap,flags2,callinl,fscope".into(),
                "fscope-unit" => {
                    "every,ic,fault_flags,x87_t1,statemap,flags2,unit,callinl_unit,fscope".into()
                }
                // (in blocks: units under the carrier mismatch on seed 11000014 without FSCOPE
                // and without FLAGS2 too)
                "fscope-carrier" => {
                    "every,ic,fault_flags,x87_t1,statemap,flags2,callinl,nzcv_carrier,fscope".into()
                }
                // SIMDLOWER (Config::simd_lower) beside the engine's levers, and alone; compared
                // against interp-simdlower
                "simdlower" => "every,ic,fault_flags,x87_t1,simdlower".into(),
                "simdlower-t1" => "simdlower".into(),
                // X87-STATIC (Config::x87_static) on the engine's x87 double runs, and with PC 64
                "x87static" => "every,ic,fault_flags,x87_t1,x87_f64,x87_range,x87_static".into(),
                "x87static-pc64" => {
                    "every,ic,fault_flags,x87_t1,x87_f64,x87_pc64,x87_static".into()
                }
                _ => return None,
            },
        ),
    };
    let mut cfg = Config::default();
    let mut rest = Vec::new();
    for l in levers.split(',').filter(|l| !l.is_empty()) {
        if let Some(n) = l.strip_prefix("t2:") {
            cfg.tier2 = n.parse().ok()?;
            cfg.tier2_i386 = true;
        } else if l == "givenup" {
            cfg.given_up_checks = true;
        } else {
            rest.push(l);
        }
    }
    if !rest.is_empty() {
        let keep = (cfg.tier2, cfg.tier2_i386, cfg.given_up_checks);
        cfg = cfg.with_levers(&rest.join(","))?;
        (cfg.tier2, cfg.tier2_i386, cfg.given_up_checks) = keep;
    }
    if name == "engine" && !spec.contains('=') {
        cfg.region_max = vmmate_x86::jit::region_switch(None);
        cfg.avxq = vmmate_x86::jit::avxq_switch();
    }
    // (a custom entry keeps its whole spec as its name, so the replay line and
    // `given_up_variant`'s `<name>+givenup` parse back to the same configuration)
    Some(EmuTier {
        name: spec.into(),
        mode: Mode::Jit,
        cfg,
    })
}

/// The tiers to compare: VMMATE_X86_DIFFORACLE_TIERS (comma-separated presets or custom
/// entries) or `default`.
pub fn tiers(default: &str) -> Vec<EmuTier> {
    let spec = std::env::var("VMMATE_X86_DIFFORACLE_TIERS").unwrap_or_else(|_| default.into());
    spec.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| preset(s).unwrap_or_else(|| panic!("unknown tier {s}")))
        .collect()
}

/// The fixed mappings of one bitness: the window, the guard area (64 KiB read-write, then a
/// 64 KiB guard, never accessible) and the guest JIT buffer.
pub fn layout(bits32: bool) -> Layout {
    static L64: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();
    static L32: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();
    let make = |bits32: bool| {
        let len = 0x30000usize;
        let base = if bits32 {
            testkit::map_fixed(0x2000_0000, len).expect("i386 guard area at 0x20000000")
        } else {
            // SAFETY: a fresh anonymous mapping of our own, kept for the process.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            p as u64
        };
        // SAFETY: the middle 64 KiB of the mapping just made.
        let rc = unsafe {
            libc::mprotect(
                (base + 0x10000) as *mut libc::c_void,
                0x10000,
                libc::PROT_NONE,
            )
        };
        assert_eq!(rc, 0);
        let w = if bits32 {
            testkit::window32()
        } else {
            testkit::window()
        };
        Layout {
            code: w.code,
            data: w.data,
            guard: base + 0x10000,
            jitbuf: base + 0x20000,
        }
    };
    if bits32 {
        *L32.get_or_init(|| make(true))
    } else {
        *L64.get_or_init(|| make(false))
    }
}

/// The architectural state at an event.
#[derive(Clone)]
pub struct St {
    /// RIP as a code offset (or the address, when outside the code).
    pub rip: u64,
    pub gpr: [u64; 16],
    pub rflags: u64,
    pub mxcsr: u32,
    pub xmm: [[u64; 2]; 16],
    pub ymmh: [[u64; 2]; 16],
    /// The FNSAVE image (control, status and tag words, ST0-7 as 80-bit values) without the
    /// instruction and operand pointers (bytes 12..28), which the emulator does not model.
    pub fsave: [u8; 108],
    pub fault_addr: u64,
    pub fault_info: u64,
    /// The data area, the guard tail and the JIT buffer.
    pub mem: Vec<u8>,
}

#[derive(Clone)]
pub enum Ev {
    /// The program reached its end.
    End(St),
    /// A fault (the state at it, before the harness resumes).
    Fault(Fault, St),
    /// It left at an address that is not the end.
    Stray(u64, St),
}

pub struct Trace {
    pub events: Vec<Ev>,
    /// The first event whose run gave up tracking a code page (`smc::GIVE_UPS`).
    pub gave_up_at: Option<usize>,
}

fn capture(cpu: &CpuState, lay: &Layout) -> St {
    let mut fsave = vmmate_x86::x87::fsave_image(cpu);
    fsave[12..28].fill(0);
    let mut mem =
        Vec::with_capacity(progen::DATA_LEN + (progen::GUARD_TAIL + progen::JITBUF_LEN) as usize);
    // SAFETY: the data window, the guard area's read-write part and the JIT buffer are mapped
    // for the process; the run is over.
    unsafe {
        mem.extend_from_slice(std::slice::from_raw_parts(
            lay.data as *const u8,
            progen::DATA_LEN,
        ));
        mem.extend_from_slice(std::slice::from_raw_parts(
            (lay.guard - progen::GUARD_TAIL) as *const u8,
            progen::GUARD_TAIL as usize,
        ));
        mem.extend_from_slice(std::slice::from_raw_parts(
            lay.jitbuf as *const u8,
            progen::JITBUF_LEN as usize,
        ));
    }
    St {
        rip: cpu.rip.wrapping_sub(lay.code),
        gpr: cpu.gpr,
        rflags: cpu.rflags(),
        mxcsr: cpu.mxcsr,
        xmm: cpu.xmm,
        ymmh: cpu.ymmh,
        fsave,
        fault_addr: cpu.fault_addr,
        fault_info: cpu.fault_info,
        mem,
    }
}

/// Write `code` into the code window (0xCC after it). Hold testkit::lock.
pub fn install(code: &[u8], lay: &Layout) {
    assert!(
        code.len() <= testkit::CODE_LIMIT,
        "program of {:#x} bytes",
        code.len()
    );
    // SAFETY: the code window is mapped read-write for the process (pages smc protected take
    // the host write through its fault handler); testkit::lock holders are its only users.
    let c = unsafe { std::slice::from_raw_parts_mut(lay.code as *mut u8, testkit::CODE_REGION) };
    c[..code.len()].copy_from_slice(code);
    c[code.len()..].fill(0xcc);
}

/// Run `prog` (its code already installed) in `eng` from its start state. Hold testkit::lock.
pub fn run(prog: &Program, eng: &mut dyn Engine) -> Trace {
    let lay = layout(prog.bits32);
    // SAFETY: as in capture; these regions are ours while testkit::lock is held.
    unsafe {
        std::ptr::copy_nonoverlapping(prog.data.as_ptr(), lay.data as *mut u8, progen::DATA_LEN);
        std::ptr::write_bytes((lay.guard - 0x1000) as *mut u8, 0x5a, 0x1000);
        std::ptr::write_bytes(
            lay.jitbuf as *mut u8,
            0xcc,
            0x1000 + progen::JITBUF_LEN as usize,
        );
    }
    let end = lay.code + prog.code.len() as u64;
    eng.add_exit(end);
    let mut cpu = Box::new(CpuState::new());
    cpu.gpr = prog.gpr;
    cpu.gpr[3] = lay.data;
    cpu.gpr[4] = lay.data + progen::STACK_TOP;
    cpu.gpr[5] = lay.data + progen::STACK_TOP + 0x40;
    if prog.bits32 {
        cpu.bits32 = 1;
        for r in &mut cpu.gpr[..8] {
            *r &= 0xffff_ffff;
        }
    }
    cpu.set_rflags(prog.rflags);
    cpu.mxcsr = 0x1f80;
    cpu.xmm = prog.xmm;
    cpu.ymmh = prog.ymmh;
    cpu.rip = lay.code;
    let mut events = Vec::new();
    // (pages given up and not tracked again since: smc re-tracks a given-up page when its own
    // first block is translated)
    let give_ups = || {
        use std::sync::atomic::Ordering::Relaxed;
        use vmmate_x86::jit::smc::{GIVE_UPS, GIVE_UPS_UNDONE};
        GIVE_UPS
            .load(Relaxed)
            .wrapping_sub(GIVE_UPS_UNDONE.load(Relaxed))
    };
    let give_ups0 = give_ups();
    let mut gave_up_at = None;
    loop {
        // SAFETY: the program's code, data, guard area and JIT buffer are mapped; the generator
        // addresses nothing else.
        let exit = unsafe { eng.run(&mut cpu) };
        if gave_up_at.is_none() && give_ups() != give_ups0 {
            gave_up_at = Some(events.len());
        }
        match exit {
            Exit::Boundary(a) if a == end => {
                events.push(Ev::End(capture(&cpu, &lay)));
                break;
            }
            Exit::Boundary(a) => {
                events.push(Ev::Stray(a, capture(&cpu, &lay)));
                break;
            }
            Exit::Fault(f) => {
                events.push(Ev::Fault(f, capture(&cpu, &lay)));
                let off = cpu.rip.wrapping_sub(lay.code) as usize;
                let site = prog.site_at(off).or_else(|| {
                    // a trap reports the next instruction
                    (f == Fault::Breakpoint)
                        .then(|| prog.sites.iter().find(|s| s.resume == off))
                        .flatten()
                });
                match site {
                    Some(s) if events.len() < MAX_EVENTS => {
                        cpu.rip = lay.code + s.resume as u64;
                        // the handler sets the arithmetic flags (from the site), so that a tier
                        // without precise flags at faults takes the oracle's path after it
                        let fl = (s.at as u64).wrapping_mul(0x9e37_79b9) & progen::ALL;
                        cpu.set_rflags((cpu.rflags() & !progen::ALL) | fl);
                        if s.what == "rep-stos" {
                            // the handler sets what the REP STOS left (finding F2: the
                            // interpreter's differs from x86's), so later events compare
                            cpu.gpr[1] = 0;
                            cpu.gpr[7] = lay.guard;
                            // SAFETY: the guard area's read-write part, ours under testkit::lock.
                            unsafe {
                                std::ptr::write_bytes((lay.guard - 0x1000) as *mut u8, 0x5a, 0x1000)
                            };
                        }
                    }
                    _ => break,
                }
            }
        }
    }
    // (the JIT registered the state for its fault handler and kicks: never leave a freed one
    // there)
    vmmate_x86::jit::fault::forget_cpu(&mut *cpu);
    Trace { events, gave_up_at }
}

/// Whether `prog` has sites that touch an inaccessible page (tiers without
/// [`Tier::takes_page_faults`] skip it: the process would take the signal).
pub fn has_page_faults(prog: &Program) -> bool {
    prog.sites.iter().any(|s| {
        !matches!(
            s.what,
            "div0" | "idiv-overflow" | "int3" | "ud2" | "movaps-misaligned"
        )
    })
}

/// Run `prog` in a fresh engine of `tier` (installing its code first). Hold testkit::lock.
pub fn run_fresh(prog: &Program, tier: &dyn Tier) -> Trace {
    install(&prog.code, &layout(prog.bits32));
    let mut eng = tier.engine(prog.bits32);
    run(prog, eng.as_mut())
}

/// `code` with `patches` applied from `rng`'s choices: new immediates for about half the
/// immediates, about a third of the forward Jcc inverted.
pub fn mutate(code: &[u8], patches: &[Patch], rng: &mut testkit::Rng) -> Vec<u8> {
    let mut c = code.to_vec();
    for p in patches {
        match *p {
            Patch::Imm32(at) if rng.below(2) == 0 => {
                c[at..at + 4].copy_from_slice(&(rng.u64() as u32).to_le_bytes())
            }
            Patch::Cond(at) if rng.below(3) == 0 => c[at] ^= 1,
            _ => {}
        }
    }
    c
}

fn fault_name(e: &Ev) -> String {
    match e {
        Ev::End(_) => "end".into(),
        Ev::Fault(f, _) => format!("{f:?}"),
        Ev::Stray(a, _) => format!("stray exit {a:#x}"),
    }
}

fn st(e: &Ev) -> &St {
    match e {
        Ev::End(s) | Ev::Fault(_, s) | Ev::Stray(_, s) => s,
    }
}

/// Differences the oracle knows the cause of (each a bug reported in
/// docs/designs/x86-difforacle.md, section "Findings"); a campaign counts them apart from
/// mismatches. VMMATE_X86_DIFFORACLE_STRICT=1 reports them as mismatches.
/// - `x87-mxcsr`: the JIT sets MXCSR exception flags (PE, also IE and ZE) for x87 arithmetic,
///   which never writes MXCSR (finding F1); only in programs whose x87 items are not fenced
///   (`Program::x87_fenced`: 7 in 8 save and restore MXCSR round every x87 item, so an MXCSR
///   difference there is a mismatch);
/// - `rep-fault-progress`: at a REP STOS that faults part-way, the interpreter reports RCX, RDI
///   and the memory of the instruction's start (and a fault address inside the page), where
///   x86 and the JIT report the faulting iteration's (finding F2);
/// - `smc-given-up`: after the smc table gave up a code page (`smc::MAX_FAULTS` write rounds
///   that left its code as it was), a store into code on it is not seen by a tier without
///   `Config::given_up_checks`, which runs the old translation (finding F4); every difference
///   from the event whose run gave the page up on.
pub const KNOWN: [&str; 3] = ["x87-mxcsr", "rep-fault-progress", "smc-given-up"];

fn strict() -> bool {
    std::env::var("VMMATE_X86_DIFFORACLE_STRICT").as_deref() == Ok("1")
}

/// How a tier's trace compares with the oracle's.
pub enum Verdict {
    Same,
    /// Only differences of these known kinds.
    Known(Vec<&'static str>),
    /// The first unexplained difference, described.
    Mismatch(String),
}

/// Compare the oracle's trace `a` with `b`, from `tier`.
pub fn compare(prog: &Program, a: &Trace, b: &Trace, tier: &dyn Tier) -> Verdict {
    let x87 = !prog.x87_fenced && (prog.src.contains("\nfld") || prog.src.contains("\nfild"));
    let mut known = Vec::new();
    let given_up = |i: usize, mut known: Vec<&'static str>| {
        let g = b.gave_up_at.is_some_and(|g| i >= g) && !tier.checks_given_up() && !strict();
        g.then(|| {
            known.push("smc-given-up");
            known.sort_unstable();
            known.dedup();
            Verdict::Known(known)
        })
    };
    let n = a.events.len().max(b.events.len());
    for i in 0..n {
        let (Some(ea), Some(eb)) = (a.events.get(i), b.events.get(i)) else {
            if let Some(v) = given_up(i, known) {
                return v;
            }
            return Verdict::Mismatch(format!(
                "event {i}: the oracle has {}, the tier {} ({} vs {} events)\n",
                a.events.get(i).map_or("nothing".into(), fault_name),
                b.events.get(i).map_or("nothing".into(), fault_name),
                a.events.len(),
                b.events.len()
            ));
        };
        let (sa, sb) = (st(ea), st(eb));
        let site = prog
            .site_at(sa.rip as usize)
            .or_else(|| prog.sites.iter().find(|s| s.resume == sa.rip as usize));
        let (undef, what) = match ea {
            Ev::End(_) => (prog.end_undef, "end"),
            Ev::Fault(..) => match site {
                Some(s) if tier.precise_fault_flags() => (s.undef, s.what),
                Some(s) => (progen::ALL, s.what),
                None => (progen::ALL, "unexpected fault"),
            },
            Ev::Stray(..) => (progen::ALL, "stray"),
        };
        let rep = matches!(ea, Ev::Fault(..)) && what == "rep-stos" && !strict();
        // (each difference: its text, and the known kind that explains it)
        let mut d: Vec<(String, Option<&'static str>)> = Vec::new();
        if fault_name(ea) != fault_name(eb) {
            d.push((
                format!(
                    "  kind: oracle {} tier {}\n",
                    fault_name(ea),
                    fault_name(eb)
                ),
                None,
            ));
        }
        if sa.rip != sb.rip {
            d.push((
                format!("  rip: oracle +{:#x} tier +{:#x}\n", sa.rip, sb.rip),
                None,
            ));
        }
        for r in 0..16 {
            if sa.gpr[r] != sb.gpr[r] {
                // (x86's progress: RDI at the guard page, RCX less by the bytes stored)
                let stored = sb.gpr[7].wrapping_sub(sa.gpr[7]);
                let progress = sb.gpr[7] & 0xfff == 0
                    && stored < 0x1000
                    && sa.gpr[1].wrapping_sub(sb.gpr[1]) == stored;
                let k = (rep && progress && (r == 1 || r == 7)).then_some("rep-fault-progress");
                d.push((
                    format!("  r{r}: oracle {:#x} tier {:#x}\n", sa.gpr[r], sb.gpr[r]),
                    k,
                ));
            }
        }
        if (sa.rflags ^ sb.rflags) & !undef != 0 {
            d.push((
                format!(
                    "  rflags: oracle {:#x} tier {:#x} (undefined {undef:#x})\n",
                    sa.rflags, sb.rflags
                ),
                None,
            ));
        }
        let mx = if tier.tracks_de() && oracle().tracks_de() {
            0xffff
        } else {
            0xfffd
        };
        let dm = (sa.mxcsr ^ sb.mxcsr) & mx;
        if dm != 0 {
            let k = (x87 && !strict() && dm & !X87_MXCSR == 0 && sa.mxcsr & dm == 0)
                .then_some("x87-mxcsr");
            d.push((
                format!("  mxcsr: oracle {:#x} tier {:#x}\n", sa.mxcsr, sb.mxcsr),
                k,
            ));
        }
        for r in 0..16 {
            if sa.xmm[r] != sb.xmm[r] || sa.ymmh[r] != sb.ymmh[r] {
                d.push((
                    format!(
                        "  ymm{r}: oracle {:x?}{:x?} tier {:x?}{:x?}\n",
                        sa.ymmh[r], sa.xmm[r], sb.ymmh[r], sb.xmm[r]
                    ),
                    None,
                ));
            }
        }
        if sa.fsave != sb.fsave {
            let k = (0..108).find(|&k| sa.fsave[k] != sb.fsave[k]).unwrap_or(0);
            d.push((
                format!(
                    "  x87 (FNSAVE image byte {k}): oracle {:02x?} tier {:02x?}\n",
                    sa.fsave, sb.fsave
                ),
                None,
            ));
        }
        if matches!(ea, Ev::Fault(Fault::PageFault, _))
            && (sa.fault_addr != sb.fault_addr || sa.fault_info != sb.fault_info)
        {
            d.push((
                format!(
                    "  fault address/info: oracle {:#x}/{:#x} tier {:#x}/{:#x}\n",
                    sa.fault_addr, sa.fault_info, sb.fault_addr, sb.fault_info
                ),
                // (x86 reports the first byte of the guard page, as a write)
                (rep && sa.fault_info == sb.fault_info
                    && sb.fault_addr == sb.gpr[7]
                    && sb.gpr[7] & 0xfff == 0)
                    .then_some("rep-fault-progress"),
            ));
        }
        let diff: Vec<usize> = (0..sa.mem.len())
            .filter(|&j| sa.mem[j] != sb.mem[j])
            .collect();
        if let Some(&k) = diff.first() {
            let tail = progen::DATA_LEN..progen::DATA_LEN + progen::GUARD_TAIL as usize;
            let (area, off) = if k < progen::DATA_LEN {
                ("data", k)
            } else if tail.contains(&k) {
                ("guard tail", k - progen::DATA_LEN)
            } else {
                ("jit buffer", k - tail.end)
            };
            // (only the bytes x86 stored before the guard page: the last `stored` of the tail)
            let stored = sb.gpr[7].wrapping_sub(sa.gpr[7]) as usize;
            let kn = (rep
                && stored <= progen::GUARD_TAIL as usize
                && diff.iter().all(|&j| j < tail.end && j >= tail.end - stored))
            .then_some("rep-fault-progress");
            d.push((
                format!(
                    "  memory: {area}+{off:#x} oracle {:#04x} tier {:#04x} ({} bytes differ)\n",
                    sa.mem[k],
                    sb.mem[k],
                    diff.len()
                ),
                kn,
            ));
        }
        if d.iter().any(|x| x.1.is_none()) {
            if let Some(v) = given_up(i, known) {
                return v;
            }
            let text: String = d.iter().map(|x| x.0.as_str()).collect();
            return Verdict::Mismatch(format!("event {i} ({what} at +{:#x}):\n{text}", sa.rip));
        }
        known.extend(d.iter().filter_map(|x| x.1));
    }
    known.sort_unstable();
    known.dedup();
    if known.is_empty() {
        Verdict::Same
    } else {
        Verdict::Known(known)
    }
}

/// What a campaign saw.
#[derive(Default, Debug)]
pub struct Tally {
    pub programs: u64,
    pub ended: u64,
    /// Programs whose oracle run stopped at MAX_EVENTS fault resumptions (a fault site in a loop).
    pub capped: u64,
    /// Programs that did not end in the oracle: seed, events, last event.
    pub unended: Vec<String>,
    pub faults: u64,
    pub runs: u64,
    /// Tier runs by tier name: a tier that skipped programs shows here.
    pub tier_runs: std::collections::BTreeMap<String, u64>,
    /// Fault sites reached in the oracle, by kind.
    pub kinds: std::collections::BTreeMap<String, u64>,
    /// Tier runs with only known differences, by kind.
    pub known: std::collections::BTreeMap<&'static str, u64>,
    pub mismatches: Vec<String>,
}

impl Tally {
    pub fn add(&mut self, t: Tally) {
        self.programs += t.programs;
        self.ended += t.ended;
        self.capped += t.capped;
        self.unended.extend(t.unended);
        self.faults += t.faults;
        self.runs += t.runs;
        for (k, v) in t.tier_runs {
            *self.tier_runs.entry(k).or_default() += v;
        }
        for (k, v) in t.kinds {
            *self.kinds.entry(k).or_default() += v;
        }
        for (k, v) in t.known {
            *self.known.entry(k).or_default() += v;
        }
        self.mismatches.extend(t.mismatches);
    }
}

/// Compare `prog` under `tiers` with the oracle; differences go to `tally` (a mismatch with
/// the seed, the tier and how to replay it).
pub fn check(prog: &Program, tiers: &[&dyn Tier], tally: &mut Tally) {
    let want = run_fresh(prog, &oracle());
    tally.programs += 1;
    match want.events.last() {
        Some(Ev::End(_)) => tally.ended += 1,
        last => {
            let capped = want.events.len() >= MAX_EVENTS && matches!(last, Some(Ev::Fault(..)));
            tally.capped += capped as u64;
            tally.unended.push(format!(
                "seed {} bits32 {}: {} events, last {}{}",
                prog.seed,
                prog.bits32,
                want.events.len(),
                last.map_or("none".into(), fault_name),
                if capped { " (MAX_EVENTS)" } else { "" }
            ));
        }
    }
    for e in &want.events {
        if let Ev::Fault(f, s) = e {
            tally.faults += 1;
            let what = prog
                .site_at(s.rip as usize)
                .or_else(|| prog.sites.iter().find(|x| x.resume == s.rip as usize))
                .map_or(format!("unexpected {f:?}"), |x| x.what.to_string());
            *tally.kinds.entry(what).or_default() += 1;
        }
    }
    let page_faults = has_page_faults(prog);
    for t in tiers {
        if prog.bits32 && !t.runs32() || page_faults && !t.takes_page_faults() {
            continue;
        }
        let got = run_fresh(prog, *t);
        tally.runs += 1;
        *tally.tier_runs.entry(t.name().to_string()).or_default() += 1;
        match compare(prog, &want, &got, *t) {
            Verdict::Same => {}
            Verdict::Known(k) => {
                if k.contains(&"smc-given-up")
                    && let Some(v) = t.given_up_variant()
                    && let Verdict::Mismatch(d) = compare(prog, &want, &run_fresh(prog, &*v), &*v)
                {
                    tally.mismatches.push(report(prog, v.name(), &d));
                }
                for k in k {
                    *tally.known.entry(k).or_default() += 1;
                }
            }
            Verdict::Mismatch(d) => tally.mismatches.push(report(prog, t.name(), &d)),
        }
    }
}

/// A mismatch report: seed, bitness, tier, the difference and the replay line.
pub fn report(prog: &Program, tier: &str, d: &str) -> String {
    format!(
        "MISMATCH seed {} {} tier {tier}\n{d}  replay: VMMATE_X86_DIFFORACLE_SEED={} VMMATE_X86_DIFFORACLE_BITS={} VMMATE_X86_DIFFORACLE_TIERS={tier}{}{} (test difforacle::replay, --ignored --nocapture prints the source)\n",
        prog.seed,
        if prog.bits32 { "i386" } else { "x64" },
        prog.seed,
        if prog.bits32 { 32 } else { 64 },
        if prog.src.contains("Lt0:") {
            " VMMATE_X86_DIFFORACLE_SMC=1"
        } else {
            ""
        },
        if prog.family.is_empty() {
            String::new()
        } else {
            format!(" VMMATE_X86_DIFFORACLE_FAMILY={}", prog.family)
        },
    )
}
