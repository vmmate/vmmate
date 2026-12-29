//! XPERF-FLAGINL (Config::flag_inline; ALGO 1-flags.md F1/F2): flag work inline
//! instead of a helper. Every case runs in the interpreter (the oracle) and in the JIT under
//! the engine's levers with and without the switch:
//! - TZCNT/LZCNT/BSF/BSR: the flags Intel defines equal the interpreter's, the undefined ones
//!   follow the switch's rule (TZCNT/LZCNT: OF = SF = AF = 0, PF of the result; BSF/BSR: a TEST
//!   of the source), and no flag helper runs;
//! - SHRD with OF read: the interpreter's flags exactly, without the interpreter;
//! - a condition after an INC/DEC/ADD from an earlier block, the CF INC/DEC keep after a shift
//!   or ADC/SBB from an earlier block, and full materializations (BT, ROL with other flags
//!   read) of ADD/SUB/LOGIC/INC/DEC records: the interpreter's state exactly, without the
//!   helper (with the switch off the same cases call it: they reach the paths it replaces);
//! - each case also with a fault right after it (an access through RDI = 0x10), where every
//!   flag is read (Config::fault_flags).
//!
//! x64 cases run on macOS and Linux; the i386 ones run where the window below 4 GiB can be
//! mapped, on macOS in the signed runner.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{self, Config, fault};
use vmmate_x86::testkit::{self, Window};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const CF: u64 = 0x1;
const PF: u64 = 0x4;
const AF: u64 = 0x10;
const ZF: u64 = 0x40;
const SF: u64 = 0x80;
const OF: u64 = 0x800;
/// The arithmetic flags and DF.
const FLAGS: u64 = CF | PF | AF | ZF | SF | OF | 0x400;

/// The engine's lever sets the switch runs beside.
const LEVERS: &[&str] = &[
    "fault_flags",
    "every,ic,fault_flags,x87_t1",
    "every,ic,fault_flags,statemap,flags2",
    "every,ic,fault_flags,dispatch2,region,avxq",
];

fn cfg(levers: &str) -> Config {
    Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"))
}

fn setup() -> std::sync::MutexGuard<'static, ()> {
    fault::install_guest_faults();
    jit::HELPER_PROFILE.store(true, Ordering::Relaxed);
    testkit::lock()
}

/// Every body assembled in one clang run.
fn asm_all(bodies: &[String], bits32: bool) -> Vec<Vec<u8>> {
    let mut src = String::from(if bits32 { ".code32\n" } else { "" });
    for (n, b) in bodies.iter().enumerate() {
        src += &format!("_p{n}:\n{}\n", b.replace("; ", "\n"));
    }
    src += "_e:\n";
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble: {e}"));
    (0..bodies.len())
        .map(|n| o.func(&format!("p{n}")).to_vec())
        .collect()
}

fn window_of(bits32: bool) -> Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

/// RAX 100, RCX 7, RDX 0; RBX, RSI, RBP and RSP into the data region; RDI 0x10 for a fault
/// run, else into the data region; R8-R15 values whose sums and differences carry, overflow
/// and change sign (64-bit only).
fn start(bits32: bool, fault: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.gpr[0] = 100;
    c.gpr[1] = 7;
    c.gpr[3] = w.data + 0x1000;
    c.gpr[4] = w.data + 0x8000;
    c.gpr[5] = w.data + 0x4000;
    c.gpr[6] = w.data + 0x2000;
    c.gpr[7] = if fault { 0x10 } else { w.data + 0x3000 };
    if !bits32 {
        c.gpr[8..16].copy_from_slice(&[
            0x7fff_ffff_ffff_ffff,
            1,
            0x8000_0000,
            0xffff_ffff,
            u64::MAX,
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
            0x8000_0000_0000_0000,
        ]);
    }
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c.bits32 = bits32 as u64;
    c
}

struct End {
    cpu: CpuState,
    data: Vec<u8>,
    exit: Exit,
}

fn exec(code: &[u8], st: &CpuState, mode: Mode, mut cfg: Config) -> End {
    let bits32 = st.bits32 != 0;
    let w = window_of(bits32);
    let data: Vec<u8> = (0..0x10000u32).map(|k| (k * 7 + 3) as u8).collect();
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: the window is mapped read/write for the life of the process, and setup()'s lock
    // makes this test its only user.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    cfg.bits32 = bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    let end = w.code + code.len() as u64;
    emu.add_exit(end);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: the snippet's code, data and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    assert!(
        !matches!(exit, Exit::Boundary(a) if a != end),
        "stopped at an unexpected boundary: {exit:x?}"
    );
    // SAFETY: the data region, read after the run.
    let data = unsafe { std::slice::from_raw_parts(w.data as *const u8, data.len()) }.to_vec();
    End {
        cpu: *cpu,
        data,
        exit,
    }
}

/// What differs between the oracle's end a and the JIT's b, the flags in `undef` aside.
fn diff(a: &End, b: &End, undef: u64) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    for r in 0..if a.cpu.bits32 != 0 { 8 } else { 16 } {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (
        a.cpu.rflags() & FLAGS & !undef,
        b.cpu.rflags() & FLAGS & !undef,
    );
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x} (undefined {undef:#x} aside)\n");
    }
    if let Some(k) = (0..a.data.len()).find(|&k| a.data[k] != b.data[k]) {
        s += &format!(
            "  data[{k:#x}]: oracle {:#04x} JIT {:#04x}\n",
            a.data[k], b.data[k]
        );
    }
    s
}

/// The rule the switch defines the undefined flags by, checked on the JIT's end state.
#[derive(Clone, Copy)]
enum Rule {
    None,
    /// TZCNT/LZCNT into this register: OF = SF = AF = 0, PF of the count.
    Count(usize),
    /// BSF/BSR of this 32-bit source register: CF = OF = AF = 0, SF and PF of the source.
    Scan(usize),
}

/// A case: its body, the flags it leaves undefined, the helper-profile keys (prefixes) that
/// must not count with the switch on, and its rule.
struct Case {
    body: String,
    undef: u64,
    keys: &'static [&'static str],
    rule: Rule,
}

fn case(body: String, undef: u64, keys: &'static [&'static str], rule: Rule) -> Case {
    Case {
        body,
        undef,
        keys,
        rule,
    }
}

const MAT: &[&str] = &["materialize"];
const COND: &[&str] = &[
    "cond cc=0 ",
    "cond cc=1 ",
    "cond cc=12",
    "cond cc=13",
    "cond cc=14",
    "cond cc=15",
];
const NONE: &[&str] = &[];

/// The cases; 32-bit code uses only the first eight registers.
fn cases(bits32: bool) -> Vec<Case> {
    let mut v = Vec::new();
    // producers whose records the TZCNT/BSF and BT/ROL cases follow, with the kind the run-time
    // switch of a materialization covers at the code's width (32-bit code: SUB, LOGIC and ADD
    // at 4 bytes; 64-bit code: SUB and LOGIC at 4, SUB at 8)
    let mut producers = vec![
        ("and %ecx,%eax", true),
        ("cmp %ecx,%eax", true),
        ("add %ecx,%eax", bits32),
        ("sub %ecx,%eax", true),
        ("inc %eax", false),
        ("dec %ecx", false),
        ("test %eax,%eax", true),
        ("or $0x80000000,%eax", true),
    ];
    if !bits32 {
        producers.extend([
            ("sub %r9,%r8", true),
            ("add %r8,%r8", false),
            ("test %r15,%r15", false),
            ("dec %r12", false),
            ("inc %r8", false),
        ]);
    }
    let mem8 = if bits32 { "8(%ebp)" } else { "8(%rbp)" };
    let (pushf, pop) = if bits32 {
        ("pushfl", "pop %esi")
    } else {
        ("pushfq", "pop %rsi")
    };
    for &(p, dynamic) in &producers {
        // known at translation, and from an earlier block (a Jcc whose both exits go on: the
        // next block's entry knows no producer)
        for (seam, mat) in [
            ("", MAT),
            ("jne 1f; nop; 1: ", if dynamic { MAT } else { NONE }),
        ] {
            let tz = OF | SF | AF | PF;
            let bs = CF | OF | SF | AF | PF;
            v.push(case(
                format!("{p}; {seam}tzcnt %ebx,%edx"),
                tz,
                MAT,
                Rule::Count(2),
            ));
            v.push(case(
                format!("{p}; {seam}lzcnt %eax,%edx"),
                tz,
                MAT,
                Rule::Count(2),
            ));
            v.push(case(
                format!("{p}; {seam}tzcnt {mem8},%edx"),
                tz,
                MAT,
                Rule::Count(2),
            ));
            v.push(case(
                format!("{p}; {seam}tzcntw %cx,%dx"),
                tz,
                NONE,
                Rule::None,
            ));
            v.push(case(
                format!("{p}; {seam}bsf %ebx,%edx"),
                bs,
                MAT,
                Rule::Scan(3),
            ));
            v.push(case(
                format!("{p}; {seam}bsr %eax,%edx"),
                bs,
                MAT,
                Rule::Scan(0),
            ));
            if !bits32 {
                v.push(case(
                    format!("{p}; {seam}tzcnt %r13,%r14"),
                    tz,
                    MAT,
                    Rule::None,
                ));
                v.push(case(
                    format!("{p}; {seam}lzcnt %r8,%r9"),
                    tz,
                    MAT,
                    Rule::None,
                ));
            }
            // a full materialization: BT and ROL with the other flags read after them (BT
            // keeps SF/OF/AF/PF, as hardware does; ROL changes only CF and OF)
            v.push(case(
                format!("{p}; {seam}bt $3,%ebx; {pushf}; {pop}"),
                0,
                mat,
                Rule::None,
            ));
            v.push(case(
                format!("{p}; {seam}rol $3,%ebx; {pushf}; {pop}"),
                0,
                mat,
                Rule::None,
            ));
            // CMPXCHG8B (and CMPXCHG16B) change only ZF: every other materialized flag, CF
            // included, shows
            let base = if bits32 { "%ebx" } else { "%rbx" };
            v.push(case(
                format!("{p}; {seam}cmpxchg8b ({base}); {pushf}; {pop}"),
                0,
                mat,
                Rule::None,
            ));
            if !bits32 {
                v.push(case(
                    format!("{p}; {seam}cmpxchg16b (%rbx); {pushf}; {pop}"),
                    0,
                    mat,
                    Rule::None,
                ));
            }
        }
    }
    // SHRD with OF read: counts 1 (OF defined), 2..width-1, CL (0 included: nothing changes),
    // register and memory destinations, after records that are not materialized
    let mem = if bits32 { "16(%ebp)" } else { "16(%rbp)" };
    let mut shrd = vec![
        "shrd $1,%ebx,%eax".to_string(),
        "shrd $5,%ebx,%eax".into(),
        "shrd $31,%ecx,%eax".into(),
        "mov $3,%ecx; shrd %cl,%ebx,%eax".into(),
        "mov $1,%ecx; shrd %cl,%ebx,%eax".into(),
        "xor %ecx,%ecx; shrd %cl,%ebx,%eax".into(),
        "mov $0x23,%ecx; shrd %cl,%ebx,%eax".into(),
        format!("shrd $4,%ebx,{mem}"),
        format!("shrdl $1,%ebx,{mem}"),
        format!("mov $9,%ecx; shrd %cl,%eax,{mem}"),
        "mov $0x80000000,%eax; shrd $1,%ebx,%eax".into(),
        "mov $0x7fffffff,%eax; mov $0xffffffff,%ebx; shrd $1,%ebx,%eax".into(),
    ];
    if !bits32 {
        shrd.extend([
            "shrd $7,%r9,%r8".to_string(),
            "shrd $63,%r12,%r13".into(),
            "shrd $1,%r12,%r15".into(),
            "mov $40,%ecx; shrd %cl,%r12,%r13".into(),
            "mov $64,%ecx; shrd %cl,%r12,%r13".into(),
        ]);
    }
    for s in &shrd {
        for pre in ["", "cmp %ecx,%eax; ", "inc %edx; "] {
            v.push(case(format!("{pre}{s}"), 0, &["Shrd"], Rule::None));
        }
    }
    // a condition after an INC/DEC/ADD from an earlier block (not the CF ones: their CF is
    // not a CMN/CMP's), at values that overflow and change sign
    let mut ops = vec![
        ("inc %eax", "mov $0x7fffffff,%eax"),
        ("inc %eax", "mov $0xffffffff,%eax"),
        ("inc %eax", "mov $5,%eax"),
        ("dec %eax", "mov $0x80000000,%eax"),
        ("dec %eax", "mov $1,%eax"),
        ("dec %eax", "mov $0,%eax"),
        ("add %ecx,%eax", "mov $0x7ffffffc,%eax"),
        ("add %ecx,%eax", "mov $0xfffffff9,%eax"),
        ("add %ecx,%eax", "mov $3,%eax"),
    ];
    if !bits32 {
        ops.extend([
            ("inc %r8", "nop"),
            ("dec %r15", "nop"),
            ("add %r9,%r8", "nop"),
            ("add %r12,%r12", "nop"),
        ]);
    }
    for (op, init) in &ops {
        for cc in ["o", "no", "s", "ns", "l", "ge", "le", "g"] {
            v.push(case(
                format!("{init}; {op}; jne 1f; nop; 1: set{cc} %dl"),
                0,
                COND,
                Rule::None,
            ));
        }
    }
    // the CF INC/DEC keep, after a shift or ADC/SBB from an earlier block (SHL r32 and
    // SBB r8), read after them
    let mut cfs = vec![
        "shl $3,%eax",
        "shl $1,%ebx",
        "shr $2,%ebx",
        "sar $31,%eax",
        "mov $0x80000001,%eax; sar $1,%eax",
        "mov $4,%ecx; shl %cl,%ebx",
        "adc %ecx,%eax",
        "stc; adc %ecx,%eax",
        "sbb %ecx,%eax",
        "stc; sbb %eax,%eax",
        "sbb %cl,%al",
        "stc; sbb %cl,%dl",
    ];
    if !bits32 {
        cfs.extend([
            "shl $63,%r9",
            "shr $1,%r9",
            "sar $5,%r15",
            "adc %r12,%r12",
            "sbb %r8,%r11",
        ]);
    }
    for p in &cfs {
        for (incdec, reader) in [("inc %edx", "adc $0,%esi"), ("dec %edx", "setc %dl")] {
            v.push(case(
                format!("{p}; jne 1f; nop; 1: {incdec}; {reader}"),
                0,
                &["save_cf"],
                Rule::None,
            ));
        }
    }
    v
}

/// The helper-profile counts of keys starting with any of `keys`.
fn helper_calls(keys: &[&str]) -> u64 {
    if keys.is_empty() {
        return 0;
    }
    jit::helper_profile()
        .into_iter()
        .filter(|(k, _)| keys.iter().any(|p| k.starts_with(p)))
        .map(|(_, n)| n)
        .sum()
}

fn parity(v: u64) -> bool {
    (v as u8).count_ones().is_multiple_of(2)
}

fn run(bits32: bool) {
    let _g = setup();
    let cases = cases(bits32);
    let bodies: Vec<String> = cases.iter().map(|c| c.body.clone()).collect();
    let code = asm_all(&bodies, bits32);
    let mut bad = Vec::new();
    let (mut off_calls, mut on_calls) = (0u64, 0u64);
    for fault in [false, true] {
        // (the oracle of a fault: every instruction through the interpreter helper, which
        // takes the host fault as generated code does)
        let (oracle_mode, oracle) = if fault {
            (
                Mode::Jit,
                Config {
                    interp_only: true,
                    ..Config::default()
                },
            )
        } else {
            (Mode::Interp, Config::default())
        };
        for (c, code) in cases.iter().zip(&code) {
            let mut code = code.clone();
            if fault {
                // mov (%rdi),%eax: a fault right after the case, where every flag is read
                code.extend([0x8b, 0x07]);
            }
            let st = start(bits32, fault);
            let i = exec(&code, &st, oracle_mode, oracle);
            for levers in LEVERS {
                let before = helper_calls(c.keys);
                let off = exec(&code, &st, Mode::Jit, cfg(levers));
                let mid = helper_calls(c.keys);
                let on = exec(&code, &st, Mode::Jit, cfg(&format!("{levers},flaginl")));
                let after = helper_calls(c.keys);
                off_calls += mid - before;
                on_calls += after - mid;
                let d = diff(&i, &off, c.undef);
                if !d.is_empty() {
                    bad.push(format!("{} [{levers}] off, fault {fault}\n{d}", c.body));
                }
                let d = diff(&i, &on, c.undef);
                if !d.is_empty() {
                    bad.push(format!("{} [{levers},flaginl], fault {fault}\n{d}", c.body));
                }
                if after != mid {
                    bad.push(format!(
                        "{} [{levers},flaginl], fault {fault}: {} helper calls of {:?}",
                        c.body,
                        after - mid,
                        c.keys
                    ));
                }
                let f = on.cpu.rflags();
                let (mask, want) = match c.rule {
                    Rule::None => continue,
                    Rule::Count(r) => (
                        OF | SF | AF | PF,
                        if parity(on.cpu.gpr[r]) { PF } else { 0 },
                    ),
                    Rule::Scan(r) => {
                        let v = i.cpu.gpr[r] & 0xffff_ffff;
                        (
                            CF | OF | SF | AF | PF,
                            (if parity(v) { PF } else { 0 })
                                | (if v & 0x8000_0000 != 0 { SF } else { 0 }),
                        )
                    }
                };
                if f & mask != want {
                    bad.push(format!(
                        "{} [{levers},flaginl], fault {fault}: flags {:#x} under {mask:#x}, want {want:#x}",
                        c.body,
                        f & mask
                    ));
                }
            }
        }
    }
    eprintln!(
        "{} cases x {} lever sets x 2: helper calls of the cases' keys off {off_calls}, on {on_calls}",
        cases.len(),
        LEVERS.len()
    );
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
    // the cases reach the paths the switch replaces
    assert!(off_calls > 0, "no helper call with the switch off");
}

#[test]
fn flag_inline_matches_the_interpreter_without_helpers_x64() {
    run(false);
}

#[test]
fn flag_inline_matches_the_interpreter_without_helpers_i386() {
    if testkit::skip_i386() {
        return;
    }
    run(true);
}
