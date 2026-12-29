//! MXCSR's controls across native ARM64EC code (audit A2). Windows' ARM64EC contract
//! makes the x64 MXCSR's controls and FPCR one register, so an x64 program that calls
//! `_controlfp` or `fesetround` in an ARM64EC CRT has changed its rounding mode and its
//! flush-to-zero modes. The native callee here is real host code that writes FPCR's RMode, FZ
//! and FZ16 (Wine's images of RC, FTZ and DAZ: ntdll/unwind.h) and is entered inline through an entry thunk, as the engine's ARM64EC code is. The guest
//! then looks: STMXCSR, CVTSD2SI of 1.5 and -1.5 (the JIT rounds these by MXCSR.RC in the
//! state), 5/3 and -5/3 (rounded by FPCR), DBL_MIN * 0.5 (flushed by FPCR.FZ) and a denormal times 4
//! (its operand flushed by FPCR.FZ); once in the
//! generated code the call returned into, and once more after generated code was left and
//! entered again (which sets FPCR from MXCSR).
//!
//! - Without `Config::native_fpcr` (the default, as shipped): the audit's suspicion holds, and
//!   it is worse than it read. STMXCSR and the conversions show the old controls while the
//!   division and the multiplication already follow the callee's, a state no x86 CPU can be
//!   in; at the next entry of generated code the callee's controls are gone.
//! - With it: every look shows the callee's controls, and they last.
//!
//! That callee writes FPCR, which in the engine only ntdll's context restores do. The
//! engine's ARM64EC CRT reaches MXCSR through the accessors xtajit64.dll hooks
//! (pe/xtajit64.c): the setter stores `CpuState::mxcsr` and marks the FPCR word stale
//! (`state::FPCR_GIVEN_STALE`), and never writes FPCR. `vmm_nfpcr_hook` is that setter, and
//! the same looks run after it (audit A2, MEDIUM-1 of the review): with the switch every look
//! shows the new controls at once, MXCSR standing whatever FPCR holds; without it the
//! division and the multiplications keep the old FPCR until generated code is entered again.
//!
//! Its own test binary: the EC bitmap and the stubs are per emulator, the window is shared.

use vmmate_x86::fpx::Switch;
use vmmate_x86::jit::Config;
use vmmate_x86::{CpuState, Emulator, Exit, Mode, testkit};

// The native callee and its entry thunk. ec_call (jit::build_stubs) enters the thunk with
// x9 = the function, x30 = the guest return address and sp = RSP; the thunk returns through
// `CpuState::resume`, as Wine's RetToEntryThunk does. vmm_nfpcr_set(RCX = x0): FPCR's RMode,
// FZ and FZ16 = x0's bits 22..24 and 19. vmm_nfpcr_hook(RCX = x0) is the hooked MXCSR setter
// and nothing else: x28 is the state, MXCSR = x0's low 16 bits, the FPCR word stale; no MSR.
// On macOS the block is one atom (a symbol at its start, the callees .alt_entry): with
// subsections_via_symbols each global symbol starts an atom, and the linker placed the thunk
// and the offset word away from the callee, which then had no entry thunk (0 before it), so
// ec_call handed it to the dispatcher, which ran the native code as x86 (a page fault).
macro_rules! native_code {
    ($p:literal, $alt_set:literal, $alt_hook:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 4",
            concat!($p, "vmm_nfpcr_block:"),
            "9:",
            "stp x29, x30, [sp, #-16]!",
            "blr x9",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x28, #{resume}]",
            "br x16",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_nfpcr_set) + 1"),
            concat!(".globl ", $p, "vmm_nfpcr_set"),
            $alt_set,
            concat!($p, "vmm_nfpcr_set:"),
            "mrs x9, fpcr",
            "and x9, x9, #0xfffffffffe3fffff",
            "and x9, x9, #0xfffffffffff7ffff",
            "orr x9, x9, x0",
            "msr fpcr, x9",
            "ret",
            ".p2align 4",
            ".word 0, 0, 0",
            concat!(".word (9b - ", $p, "vmm_nfpcr_hook) + 1"),
            concat!(".globl ", $p, "vmm_nfpcr_hook"),
            $alt_hook,
            concat!($p, "vmm_nfpcr_hook:"),
            "and w9, w0, #0xffff",
            "str w9, [x28, #{mxcsr}]",
            "mov w9, #-1",
            "str w9, [x28, #{stale}]",
            "ret",
            resume = const std::mem::offset_of!(CpuState, resume),
            mxcsr = const std::mem::offset_of!(CpuState, mxcsr),
            stale = const std::mem::offset_of!(CpuState, pending) + vmmate_x86::state::PENDING_FPCR,
        );
    };
}
#[cfg(target_os = "macos")]
native_code!(
    "_",
    ".alt_entry _vmm_nfpcr_set",
    ".alt_entry _vmm_nfpcr_hook"
);
#[cfg(not(target_os = "macos"))]
native_code!("", "", "");

unsafe extern "C" {
    fn vmm_nfpcr_set();
    fn vmm_nfpcr_hook();
}

const RN: u64 = 0;
const RP: u64 = 1 << 22;
const RM: u64 = 2 << 22;
const RZ: u64 = 3 << 22;
const FZ: u64 = 1 << 24;
const FZ16: u64 = 1 << 19;
const IDE: u64 = 1 << 15;
/// DBL_MIN * 0.5: a denormal, or 0 when results are flushed.
const TINY: u64 = 0x0008_0000_0000_0000;
/// That denormal times 4: DBL_MIN * 2, or 0 when operands are flushed.
const DEN4: u64 = 0x0020_0000_0000_0000;

/// One look by the guest: MXCSR's controls and masks, 1.5 and -1.5 converted, the last bit of
/// 5/3 and of -5/3, DBL_MIN * 0.5, and a denormal times 4.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Look {
    mxcsr: u32,
    cvt: (i32, i32),
    div: (u64, u64),
    tiny: u64,
    den4: u64,
    half: (u64, u64),
}

/// 2^-20 to half precision (a denormal half) and the smallest denormal half to single: exact,
/// and no control reaches them, FPCR.FZ16 included (it is for half-precision arithmetic;
/// conversions ignore it). Every look sees these under any MXCSR and any FPCR.
const HALF: (u64, u64) = (0x0010, 0x3380_0000);

/// (1.5 and -1.5 converted, the last bits of 5/3 and -5/3) under x86's RC `rc`.
fn rounded(rc: u32) -> ((i32, i32), (u64, u64)) {
    match rc {
        0 => ((2, -2), (1, 1)),
        1 => ((1, -2), (0, 1)),
        2 => ((2, -1), (1, 0)),
        _ => ((1, -1), (0, 0)),
    }
}

/// What an x86 CPU shows under `mxcsr`.
fn under(mxcsr: u32) -> Look {
    let (cvt, div) = rounded((mxcsr >> 13) & 3);
    Look {
        mxcsr: mxcsr & 0xffc0,
        cvt,
        div,
        tiny: if mxcsr & 0x8000 != 0 { 0 } else { TINY },
        den4: if mxcsr & 0x40 != 0 { 0 } else { DEN4 },
        half: HALF,
    }
}

/// `got` with the one value this host cannot show put right: under MXCSR.FTZ alone generated
/// code runs with FPCR.FZ, which flushes operands too, and relies on the FPCR.IDE trap to
/// run such an instruction exactly (jit::fpcr_stub). qemu implements no trap enables.
fn no_ide_trap(mut got: Look, want: Look) -> Look {
    if cfg!(target_os = "linux") && want.mxcsr & 0x8040 == 0x8000 {
        got.den4 = want.den4;
    }
    got
}

/// The guest code of one look, stored at `at`(%rbx).
fn look(at: u32) -> String {
    format!(
        "stmxcsr {at:#x}(%rbx); \
         cvtsd2si 0x100(%rbx),%eax; mov %eax,{at:#x}+8(%rbx); \
         cvtsd2si 0x108(%rbx),%eax; mov %eax,{at:#x}+12(%rbx); \
         movsd 0x110(%rbx),%xmm1; mulsd 0x118(%rbx),%xmm1; movsd %xmm1,{at:#x}+16(%rbx); \
         movsd 0xe0(%rbx),%xmm1; divsd 0xe8(%rbx),%xmm1; movsd %xmm1,{at:#x}+24(%rbx); \
         movsd 0xf0(%rbx),%xmm1; divsd 0xe8(%rbx),%xmm1; movsd %xmm1,{at:#x}+32(%rbx); \
         movsd 0xd0(%rbx),%xmm1; mulsd 0xd8(%rbx),%xmm1; movsd %xmm1,{at:#x}+40(%rbx); \
         movd 0xc0(%rbx),%xmm1; vcvtps2ph $4,%xmm1,%xmm2; movq %xmm2,{at:#x}+48(%rbx); \
         movd 0xc4(%rbx),%xmm1; vcvtph2ps %xmm1,%xmm2; movq %xmm2,{at:#x}+56(%rbx)"
    )
}

/// The guest starts with `mxcsr`, calls the native function twice and looks after the second
/// call (`.0`) and again after generated code was left and entered (`.1`). The first call sets
/// the controls MXCSR already has, so it changes nothing and only gets every block
/// translated: the second call's return then stays in generated code (the case the audit
/// describes), where the first one's leaves it to translate the block at the return address.
fn run(native_fpcr: bool, mxcsr: u32, fpcr: u64) -> (Look, Look) {
    run_fpx(native_fpcr, Switch::On, mxcsr, fpcr)
}

/// [`run`] with Config::fp_exceptions at `fpx` (on, the default, in [`run`]).
fn run_fpx(native_fpcr: bool, fpx: Switch, mxcsr: u32, fpcr: u64) -> (Look, Look) {
    let keep = vmmate_x86::interp::fpcr_ctl_of(mxcsr);
    run_callee(
        native_fpcr,
        fpx,
        mxcsr,
        vmm_nfpcr_set as *const () as u64,
        keep,
        fpcr,
    )
}

/// [`run`] with any native callee `f` (RCX = `keep` at the first call, `second` at the second).
fn run_callee(
    native_fpcr: bool,
    fpx: Switch,
    mxcsr: u32,
    f: u64,
    keep: u64,
    second: u64,
) -> (Look, Look) {
    let asm = |body: String| {
        testkit::assemble(&format!("_p:\n{}\n_e:\n", body.replace("; ", "\n")))
            .expect("assemble")
            .func("p")
            .to_vec()
    };
    let mut code = asm(format!(
        "movabs $0x3ff8000000000000,%rax; mov %rax,0x100(%rbx); \
         movabs $0xbff8000000000000,%rax; mov %rax,0x108(%rbx); \
         movabs $0x0010000000000000,%rax; mov %rax,0x110(%rbx); \
         movabs $0x3fe0000000000000,%rax; mov %rax,0x118(%rbx); \
         movabs $0x4014000000000000,%rax; mov %rax,0xe0(%rbx); \
         movabs $0x4008000000000000,%rax; mov %rax,0xe8(%rbx); \
         movabs $0xc014000000000000,%rax; mov %rax,0xf0(%rbx); \
         movabs $0x0008000000000000,%rax; mov %rax,0xd0(%rbx); \
         movabs $0x4010000000000000,%rax; mov %rax,0xd8(%rbx); \
         movabs $0x0000000135800000,%rax; mov %rax,0xc0(%rbx); \
         mov $2,%r12d; mov ${keep:#x},%ecx; \
         0: movabs ${f:#x},%rax; call *%rax; \
         {}; \
         mov ${second:#x},%ecx; dec %r12d; jnz 0b",
        look(0x120)
    ));
    // (a byte that is never run: the exit is its address, and the second run starts past it)
    let mid = code.len() as u64;
    code.push(0x90);
    code.extend(asm(look(0x160)));
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    // the EC code map (bit (a >> 12) & 7 of byte a >> 15), reserved lazily: the function's page
    let len = (1usize << 48) >> 15;
    // SAFETY: a fresh anonymous mapping, unmapped below.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    // SAFETY: inside the mapping.
    unsafe { *(map as *mut u8).add((f >> 15) as usize) |= 1 << ((f >> 12) & 7) };
    let mut emu = Emulator::with_config(
        Mode::Jit,
        Config {
            inline_ec: true,
            native_fpcr,
            fp_exceptions: fpx,
            ..Config::default()
        },
    );
    let mid = w.code + mid;
    let end = w.code + code.len() as u64;
    emu.add_exit(mid);
    emu.add_exit(end);
    emu.set_ec_bitmap(map as u64);
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = w.code;
    cpu.gpr[3] = w.data + 0x1000;
    cpu.gpr[4] = w.data + 0x8000;
    cpu.mxcsr = mxcsr;
    for stop in [mid, end] {
        if cpu.rip == mid {
            cpu.rip += 1;
        }
        // SAFETY: code, data and stack live in the window; the native callee is this binary's.
        let exit = unsafe { emu.run(&mut cpu) };
        assert_eq!(
            exit,
            Exit::Boundary(stop),
            "mxcsr {mxcsr:#x} second {second:#x}"
        );
    }
    drop(emu);
    // SAFETY: the mapping made above, which the emulator no longer reads.
    unsafe { libc::munmap(map, len) };
    let at = |o: u64| {
        // SAFETY: the data region, read after the run.
        let q = |k: u64| unsafe { *((w.data + 0x1000 + o + k) as *const u64) };
        Look {
            mxcsr: q(0) as u32 & 0xffc0,
            cvt: (q(8) as i32, (q(8) >> 32) as i32),
            div: (q(24) & 1, q(32) & 1),
            tiny: q(16),
            den4: q(40),
            half: (q(48), q(56)),
        }
    };
    (at(0x120), at(0x160))
}

/// (the guest's MXCSR, the RMode, FZ and FZ16 the callee sets, MXCSR afterwards)
const CASES: [(u32, u64, u32); 14] = [
    // rounding: up, down, toward zero
    (0x1f80, RP, 0x5f80),
    (0x1f80, RM, 0x3f80),
    (0x1f80, RZ, 0x7f80),
    // _DN_FLUSH: FTZ and DAZ; then each alone (DAZ alone: generated code is left for the
    // interpreter at the return)
    (0x1f80, FZ | FZ16, 0x9fc0),
    (0x1f80, FZ | FZ16 | RZ, 0xffc0),
    (0x1f80, FZ, 0x9f80),
    (0x1f80, FZ16, 0x1fc0),
    // from a guest that had set everything: back to the default, and DAZ or FTZ dropped
    (0xffc0, RN, 0x1f80),
    (0xffc0, FZ | RZ, 0xff80),
    (0xffc0, FZ16 | RZ, 0x7fc0),
    // what the callee leaves alone keeps MXCSR's bits: nothing changes; FTZ alone (FPCR.IDE
    // beside FZ) stays so beside a new rounding mode, and goes when the callee clears FZ
    (0x5f80, RP, 0x5f80),
    (0x9f80, FZ, 0x9f80),
    (0x9f80, FZ | RP, 0xdf80),
    (0x9f80, RN, 0x1f80),
];

/// With the switch: the guest sees the native callee's controls in every look, and they last.
#[test]
fn native_fpcr_changes_reach_mxcsr() {
    let _g = testkit::lock();
    let mut bad = Vec::new();
    for (mxcsr, fpcr, want) in CASES {
        let w = under(want);
        let got = run(true, mxcsr, fpcr);
        let got = (no_ide_trap(got.0, w), no_ide_trap(got.1, w));
        if got != (w, w) {
            bad.push(format!(
                "MXCSR {mxcsr:#x}, callee sets FPCR {fpcr:#x}:\n  got  {got:x?}\n  want {w:x?} twice"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Without it and without Config::fp_exceptions (=0; each is on by default): the audit's
/// suspicion, proven. In the generated code the call
/// returned into, STMXCSR and CVTSD2SI show the old controls while the division and the
/// multiplications follow the callee's FPCR (its FZ; FZ16 does nothing); once generated code
/// is entered again MXCSR's old controls are back everywhere. The run still ends cleanly
/// (the stubs are the shipped ones).
#[test]
fn without_the_switch_the_change_is_lost() {
    let _g = testkit::lock();
    let ide_traps = !cfg!(target_os = "linux");
    let mut bad = Vec::new();
    for (mxcsr, fpcr, want) in CASES {
        let old = under(mxcsr);
        let rmode = (fpcr >> 22) as u32 & 3;
        let w = (
            Look {
                mxcsr: old.mxcsr,
                cvt: old.cvt,
                div: rounded((rmode & 1) << 1 | rmode >> 1).1,
                tiny: if fpcr & FZ != 0 { 0 } else { TINY },
                // (under MXCSR.FTZ alone the callee keeps FPCR.IDE, so where the host traps on
                // it, an Apple core, the denormal operand runs in the interpreter: not flushed)
                den4: if fpcr & FZ != 0 && !(ide_traps && mxcsr & 0x8040 == 0x8000) {
                    0
                } else {
                    DEN4
                },
                half: HALF,
            },
            old,
        );
        let got = run_fpx(false, Switch::Off, mxcsr, fpcr);
        let got = (got.0, no_ide_trap(got.1, old));
        if got != w {
            bad.push(format!(
                "MXCSR {mxcsr:#x}, callee sets FPCR {fpcr:#x} (with the switch: {want:#x}):\n  got  {got:x?}\n  want {w:x?}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// (the guest's MXCSR, what the hooked setter is given and MXCSR afterwards). The setter
/// stores its argument, so the second is the controls the guest must see at once. The first
/// is one the generated code ran under (default, round to zero, FTZ|DAZ|RZ), or one that needs
/// no FPCR of its own to be told apart (a mask alone).
const HOOK_CASES: [(u32, u32); 12] = [
    (0x1f80, 0x7f80),
    (0x1f80, 0x5f80),
    (0x1f80, 0x3f80),
    (0x1f80, 0x9fc0),
    (0x1f80, 0xffc0),
    (0x1f80, 0x9f80),
    (0x1f80, 0x1fc0),
    (0x7f80, 0x1f80),
    (0xffc0, 0x1f80),
    (0xffc0, 0x9f80),
    (0x1f80, 0x1f80),
    (0x1f80, 0x1d80),
];

/// The hooked setter (what `_controlfp` and `fesetround` of an ARM64EC CRT reach in the
/// engine; it writes no FPCR) with the switch: every look shows the new controls at once,
/// the division and the multiplications included, and they last.
#[test]
fn the_hooked_setter_reaches_every_look() {
    let _g = testkit::lock();
    let f = vmm_nfpcr_hook as *const () as u64;
    let mut bad = Vec::new();
    for (old, new) in HOOK_CASES {
        let w = under(new);
        let got = run_callee(true, Switch::On, old, f, old as u64, new as u64);
        let got = (no_ide_trap(got.0, w), no_ide_trap(got.1, w));
        if got != (w, w) {
            bad.push(format!(
                "MXCSR {old:#x}, the setter stores {new:#x}:\n  got  {got:x?}\n  want {w:x?} twice"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Without the switch and without Config::fp_exceptions (=0): the setter's MXCSR shows at once in STMXCSR and
/// CVTSD2SI, while the division and the multiplications run under the FPCR generated code was
/// entered with (the old controls) until it is entered again, a state no x86 CPU can be in.
/// That is the audit's suspicion, and the engine's real path to it; once generated code is
/// entered again (the second look) everything is right.
#[test]
fn without_the_switch_the_hooked_setter_is_lost_for_the_arithmetic() {
    let _g = testkit::lock();
    let f = vmm_nfpcr_hook as *const () as u64;
    let mut bad = Vec::new();
    for (old, new) in HOOK_CASES {
        let was = under(old);
        let now = under(new);
        let flushed = old & 0x8040 != 0;
        let w = (
            Look {
                mxcsr: now.mxcsr,
                cvt: now.cvt,
                div: was.div,
                tiny: if flushed { 0 } else { TINY },
                den4: if flushed { 0 } else { DEN4 },
                half: HALF,
            },
            now,
        );
        let got = run_callee(false, Switch::Off, old, f, old as u64, new as u64);
        let got = (got.0, no_ide_trap(got.1, now));
        if got != w {
            bad.push(format!(
                "MXCSR {old:#x}, the setter stores {new:#x}:\n  got  {got:x?}\n  want {w:x?}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The fold in Rust (the dispatcher's side, xtajit `xt_run`) is the resume stub's: the same
/// cases from MXCSR's exact image, with the IDE or the stray trap enable the callee may find
/// or leave, and from what generated code runs under where that differs (FZ beside FZ16 for
/// DAZ alone).
#[test]
fn the_rust_fold_is_the_stubs() {
    use vmmate_x86::interp::{fpcr_ctl_of, mxcsr_with_fpcr_ctl as fold};
    for (mxcsr, fpcr, want) in CASES {
        let given = fpcr_ctl_of(mxcsr);
        for flags in [0, 0x3f] {
            assert_eq!(
                fold(mxcsr | flags, given, fpcr),
                want | flags,
                "{mxcsr:#x} {fpcr:#x}"
            );
            assert_eq!(fold(mxcsr | flags, given | IDE, fpcr), want | flags);
            assert_eq!(fold(mxcsr | flags, given, fpcr | 0x1f00), want | flags);
        }
    }
    assert_eq!(fpcr_ctl_of(0x1fc0), FZ16);
    assert_eq!(fpcr_ctl_of(0xffc0), FZ | FZ16 | RZ);
    assert_eq!(fpcr_ctl_of(0x3f80), RM);
    // DAZ alone under generated code's FZ | FZ16: a callee that changes the rounding only
    assert_eq!(fold(0x1fc0, FZ | FZ16, FZ | FZ16 | RM), 0x3fc0);
    assert_eq!(fold(0x1fc0, FZ | FZ16, FZ | FZ16), 0x1fc0);
    assert_eq!(fold(0x1fc0, FZ | FZ16, RN), 0x1f80);
}

fn fpcr() -> u64 {
    let v: u64;
    // SAFETY: reads this thread's FPCR.
    unsafe { std::arch::asm!("mrs {o}, fpcr", o = out(reg) v) };
    v
}

fn set_fpcr(v: u64) {
    // SAFETY: this thread's FPCR; every caller puts the default back before any float work.
    unsafe { std::arch::asm!("msr fpcr, {n}", n = in(reg) v) };
}

/// The dispatcher's side (xtajit `xt_run` with the switch): native code is left under
/// MXCSR's controls, what it did to them is folded in on the way back, and the emulator's own
/// code runs under the host default. After a context load the context's MXCSR stands.
#[test]
fn the_dispatcher_side() {
    use vmmate_x86::interp::{fpcr_enter, fpcr_leave};
    let mut c = Box::new(CpuState::new());
    c.mxcsr = 0x3fc0;
    fpcr_leave(&mut c);
    let left = fpcr();
    // "native code": toward zero, results flushed, operands no longer
    set_fpcr(RZ | FZ);
    let given = c.fpcr_given();
    let changed = fpcr_enter(&mut c, true);
    let inside = fpcr();
    assert_eq!((left, given), (RM | FZ16, RM | FZ16));
    assert!(changed);
    assert_eq!((c.mxcsr, inside), (0xff80, 0));
    // the word is the FPCR last written, the host default now
    assert_eq!(c.fpcr_given(), 0);
    // nothing changed: nothing folded
    fpcr_leave(&mut c);
    let left = fpcr();
    let changed = fpcr_enter(&mut c, true);
    assert_eq!(
        (left, changed, c.mxcsr, fpcr()),
        (RZ | FZ, false, 0xff80, 0)
    );
    // a context load in between: its MXCSR stands, whatever FPCR holds
    fpcr_leave(&mut c);
    c.mxcsr = 0x1f80;
    let changed = fpcr_enter(&mut c, false);
    assert_eq!((changed, c.mxcsr, fpcr()), (false, 0x1f80, 0));
}
/// The hooked setter on the dispatcher's side: it stored MXCSR and marked the FPCR word
/// stale, so MXCSR stands whatever FPCR holds (the resume stub's rule: the tests above run
/// the stub through `vmm_nfpcr_hook`), and the word is the host default's after the entry.
#[test]
fn the_dispatcher_side_after_the_hooked_setter() {
    use vmmate_x86::interp::{fpcr_enter, fpcr_leave};
    use vmmate_x86::state::FPCR_GIVEN_STALE;
    for (old, new) in HOOK_CASES {
        for fpcr_now in [RN, RZ | FZ, FZ16, RM | FZ | FZ16 | 0x1f00] {
            let mut c = Box::new(CpuState::new());
            c.mxcsr = old;
            fpcr_leave(&mut c);
            assert!(!c.fpcr_given_stale());
            c.mxcsr = new;
            c.pending |= (FPCR_GIVEN_STALE as u64) << 32;
            assert!(c.fpcr_given_stale());
            set_fpcr(fpcr_now);
            let changed = fpcr_enter(&mut c, true);
            assert_eq!(
                (
                    changed,
                    c.mxcsr,
                    fpcr(),
                    c.fpcr_given(),
                    c.fpcr_given_stale()
                ),
                (false, new, 0, 0, false),
                "{old:#x} to {new:#x}, FPCR {fpcr_now:#x}"
            );
        }
    }
}

/// A run started from inside a run (a special user APC served from a deferred suspension,
/// xtajit `xt_run_inner`) enters with FPCR at the host default the outer entry left. That
/// default is not what native code did: MXCSR must stay, and the way out puts its controls
/// back.
#[test]
fn a_nested_entry_finds_the_host_default() {
    use vmmate_x86::interp::{fpcr_enter, fpcr_leave};
    let mut c = Box::new(CpuState::new());
    c.mxcsr = 0x3fc0;
    fpcr_leave(&mut c);
    assert_eq!((fpcr(), c.fpcr_given()), (RM | FZ16, RM | FZ16));
    assert!(!fpcr_enter(&mut c, true));
    assert_eq!((c.mxcsr, fpcr(), c.fpcr_given()), (0x3fc0, 0, 0));
    assert!(!fpcr_enter(&mut c, true));
    assert_eq!((c.mxcsr, fpcr(), c.fpcr_given()), (0x3fc0, 0, 0));
    fpcr_leave(&mut c);
    assert_eq!((fpcr(), c.fpcr_given()), (RM | FZ16, RM | FZ16));
    fpcr_enter(&mut c, true);
    assert_eq!((c.mxcsr, fpcr()), (0x3fc0, 0));
}

/// Without the switch but with Config::fp_exceptions (its default; resume
/// stub compare): the guest sees one state in both looks, never the mixed one of
/// [`without_the_switch_the_change_is_lost`]. A callee's FPCR change is overruled by MXCSR,
/// which stands (the old controls everywhere); the hooked setter's MXCSR reaches the
/// arithmetic at once (the new controls everywhere).
#[test]
fn fp_exceptions_alone_keeps_one_state() {
    if std::env::var("VMMATE_X86_LEVERS_FORCE").is_ok_and(|v| v.contains("fp_exceptions_off")) {
        eprintln!("SKIPPED: the switch is forced off");
        return;
    }
    let _g = testkit::lock();
    let mut bad = Vec::new();
    for (mxcsr, fpcr, _) in CASES {
        let old = under(mxcsr);
        let got = run_fpx(false, Switch::On, mxcsr, fpcr);
        let got = (no_ide_trap(got.0, old), no_ide_trap(got.1, old));
        if got != (old, old) {
            bad.push(format!(
                "MXCSR {mxcsr:#x}, callee sets FPCR {fpcr:#x}:\n  got  {got:x?}\n  want {old:x?} twice"
            ));
        }
    }
    let f = vmm_nfpcr_hook as *const () as u64;
    for (old, new) in HOOK_CASES {
        let now = under(new);
        let got = run_callee(false, Switch::On, old, f, old as u64, new as u64);
        let got = (no_ide_trap(got.0, now), no_ide_trap(got.1, now));
        if got != (now, now) {
            bad.push(format!(
                "MXCSR {old:#x}, the setter stores {new:#x}:\n  got  {got:x?}\n  want {now:x?} twice"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
