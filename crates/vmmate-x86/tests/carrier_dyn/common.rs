//! Dynamic NZCV-CARRIER restore tests (`Config::carrier_dyn_ext`): when `known` is
//! `None` at a block edge (`Tr::carrier_out` -> `carrier_dynamic`), a shared register-only JIT
//! stub converts `SAR`, `ADD`, `SHL`, `DEC`, `INC` and `SHR` at 32 and 64 bits without calling
//! `HostSlot::Materialize` (site 8), while 8 and 16-bit forms fall through to the helper
//! unchanged. Included by both `vmmate-x86`'s `tests/carrier_dyn` and `vmmate-xtajit`'s
//! `tests/carrier_dyn_engine`.

use super::{configs, configs32, off_config};
use std::sync::atomic::Ordering::Relaxed;
use vmmate_x86::jit::{self, Config, HELPER_PROFILE, fault};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

/// CF PF AF ZF SF OF and DF.
const FLAGS: u64 = 0x8d5 | 0x400;

fn setup() -> Option<std::sync::MutexGuard<'static, ()>> {
    if !jit::has_flagm() {
        if cfg!(target_os = "macos") {
            panic!("FEAT_FlagM not detected on macOS");
        }
        eprintln!("carrier_dyn: no FEAT_FlagM on this host: skipped");
        return None;
    }
    fault::install_guest_faults();
    Some(testkit::lock())
}

struct End {
    cpu: CpuState,
    exit: Exit,
}

fn materialize_site8_count() -> u64 {
    jit::helper_profile()
        .into_iter()
        .filter(|(k, _)| k.starts_with("materialize site=8 "))
        .map(|(_, n)| n)
        .sum()
}

fn window_of(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn assemble(body: &str, bits32: bool) -> Vec<u8> {
    let hdr = if bits32 { ".code32\n" } else { "" };
    let src = format!("{hdr}_p0:\n{}\n_e:\n", body.replace("; ", "\n"));
    let o = testkit::assemble(&src).unwrap_or_else(|e| panic!("assemble failed:\n{src}\n{e}"));
    o.func("p0").to_vec()
}

fn base_cpu(bits32: bool, fault_load: bool) -> CpuState {
    let w = window_of(bits32);
    let mut c = CpuState::new();
    c.bits32 = bits32 as u64;
    c.gpr[4] = w.data + 0x8000; // RSP / ESP
    c.gpr[5] = w.data + 0x4000; // RBP / EBP
    c.gpr[7] = if fault_load { 0x10 } else { w.data + 0x3000 }; // RDI / EDI
    c.set_rflags(0x202);
    c.mxcsr = 0x1f80;
    c
}

fn exec(code: &[u8], st: &CpuState, mode: Mode, mut cfg: Config) -> End {
    let bits32 = st.bits32 != 0;
    let w = window_of(bits32);
    assert!(code.len() <= testkit::CODE_LIMIT);
    // SAFETY: testkit::lock() serializes all access to the test window.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::write_bytes(w.data as *mut u8, 0x5a, 0x10000);
    }
    cfg.bits32 = bits32;
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + code.len() as u64);
    let mut cpu = Box::new(st.clone());
    cpu.rip = w.code;
    // SAFETY: code and stack live in the mapped test window.
    let exit = unsafe { emu.run(&mut cpu) };
    End { cpu: *cpu, exit }
}

fn diff(a: &End, b: &End) -> String {
    let mut s = String::new();
    if a.exit != b.exit {
        s += &format!("  exit: oracle {:x?} JIT {:x?}\n", a.exit, b.exit);
    }
    if a.cpu.rip != b.cpu.rip && matches!(a.exit, Exit::Fault(_)) {
        s += &format!("  rip: oracle {:#x} JIT {:#x}\n", a.cpu.rip, b.cpu.rip);
    }
    let ngpr = if a.cpu.bits32 != 0 { 8 } else { 16 };
    for r in 0..ngpr {
        if a.cpu.gpr[r] != b.cpu.gpr[r] {
            s += &format!(
                "  r{r}: oracle {:#x} JIT {:#x}\n",
                a.cpu.gpr[r], b.cpu.gpr[r]
            );
        }
    }
    let (fa, fb) = (a.cpu.rflags() & FLAGS, b.cpu.rflags() & FLAGS);
    if fa != fb {
        s += &format!("  rflags: oracle {fa:#x} JIT {fb:#x}\n");
    }
    s
}

/// Consumer reading every arithmetic flag through jcc branches, LAHF (AF/CF/PF/ZF/SF), and
/// PUSHFQ without clobbering flags in between (`mov`, `lea`, `pushfq`, `pop`, `lahf`, `movzx`
/// all leave arithmetic flags intact).
const CONSUMER_ALL_64: &str = concat!(
    "pushfq; pop %r11; ",
    "mov $0, %edx; ",
    "jnc 2f; lea 1(%rdx), %rdx; 2: ",
    "jno 3f; lea 2(%rdx), %rdx; 3: ",
    "jnz 4f; lea 4(%rdx), %rdx; 4: ",
    "jns 5f; lea 8(%rdx), %rdx; 5: ",
    "jnp 6f; lea 16(%rdx), %rdx; 6: ",
    "ja 7f; lea 32(%rdx), %rdx; 7: ",
    "jge 8f; lea 64(%rdx), %rdx; 8: ",
    "jg 9f; lea 128(%rdx), %rdx; 9: ",
    "lahf; movzx %ah, %esi"
);

/// 32-bit equivalent of `CONSUMER_ALL_64` (no R8-R15; saves PUSHFL into `%edi`, jcc mask into
/// `%edx`, LAHF byte into `%esi`).
const CONSUMER_ALL_32: &str = concat!(
    "pushfl; pop %edi; ",
    "mov $0, %edx; ",
    "jnc 2f; lea 1(%edx), %edx; 2: ",
    "jno 3f; lea 2(%edx), %edx; 3: ",
    "jnz 4f; lea 4(%edx), %edx; 4: ",
    "jns 5f; lea 8(%edx), %edx; 5: ",
    "jnp 6f; lea 16(%edx), %edx; 6: ",
    "ja 7f; lea 32(%edx), %edx; 7: ",
    "jge 8f; lea 64(%edx), %edx; 8: ",
    "jg 9f; lea 128(%edx), %edx; 9: ",
    "lahf; movzx %ah, %esi"
);

fn reg_a(size: u8) -> &'static str {
    match size {
        1 => "%al",
        2 => "%ax",
        4 => "%eax",
        8 => "%rax",
        _ => unreachable!(),
    }
}

fn reg_b(size: u8) -> &'static str {
    match size {
        1 => "%bl",
        2 => "%bx",
        4 => "%ebx",
        8 => "%rbx",
        _ => unreachable!(),
    }
}

/// Shift by `%cl` sets `known = None` directly in `Tr::shift_cl`.
fn snippet_shift(op: &str, size: u8, consumer: &str) -> String {
    format!("{op} %cl, {}; jmp 1f; 1: {consumer}", reg_a(size))
}

/// ADD followed by a zero-count shift (`cl == 0`) leaves `FOP = ADD|size<<8` at run time while
/// setting `known = None` at translate time.
fn snippet_add(size: u8, bits32: bool, consumer: &str) -> String {
    let scratch = if bits32 { "%ebp" } else { "%r12d" };
    format!(
        "add {}, {}; mov $0, %ecx; sar %cl, {scratch}; jmp 1f; 1: {consumer}",
        reg_b(size),
        reg_a(size)
    )
}

/// INC / DEC with explicit prior CF (`clc`/`stc`) followed by a zero-count shift (`cl == 0`)
/// leaves `FOP = (INC|DEC)|size<<8` and `RFLAGS.CF` intact while setting `known = None`.
fn snippet_incdec(op: &str, cf_op: &str, size: u8, bits32: bool, consumer: &str) -> String {
    let scratch = if bits32 { "%ebp" } else { "%r12d" };
    format!(
        "{cf_op}; {op} {}; mov $0, %ecx; sar %cl, {scratch}; jmp 1f; 1: {consumer}",
        reg_a(size)
    )
}

/// Non-threadable indirect-jump edge (`Op::JmpInd` is never jump-threaded by `thread_jumps` and
/// never call-inlined by `CALLINL`), guaranteeing `Tr::carrier_out` -> `carrier_dynamic` runs
/// before `1: {consumer}`. Uses `%r10` (x64) / `%esi` (i386), untouched by the producers.
fn snippet_ind_edge(prod: &str, bits32: bool, consumer: &str) -> String {
    if bits32 {
        format!("call 0f; 0: pop %esi; lea 1f-0b(%esi), %esi; {prod}; jmp *%esi; 1: {consumer}")
    } else {
        format!("lea 1f(%rip), %r10; {prod}; jmp *%r10; 1: {consumer}")
    }
}

/// A function that sets the flags with `op`, returns the sum of two numbers in ST(0) and leaves
/// the flags to its caller: `consumer` reads them.
fn snippet_over_loads(op: &str, bits32: bool, consumer: &str) -> String {
    let p = if bits32 { "%edi" } else { "%rdi" };
    format!(
        "jmp 1f; 0: {op}; fldl 16({p}); flds 4({p}); faddp; ret; \
         1: call 0b; {consumer}; fstp %st(0)"
    )
}

fn shift_operands(size: u8) -> Vec<u64> {
    let sb = 1u64 << (size as u32 * 8 - 1);
    let mask = if size == 8 {
        u64::MAX
    } else {
        (1u64 << (size as u32 * 8)) - 1
    };
    vec![
        0,
        1,
        0x0f,
        0x10,
        0x1f,
        0x55 & mask,
        0xaa & mask,
        sb - 1,
        sb,
        sb | 1,
        sb | (sb >> 1),
        mask,
        mask ^ 1,
    ]
}

fn shift_counts(size: u8) -> Vec<u8> {
    match size {
        1 => vec![1, 2, 7, 8, 9, 15, 31],
        2 => vec![1, 2, 15, 16, 17, 24, 31],
        4 => vec![1, 2, 15, 31],
        8 => vec![1, 2, 31, 63],
        _ => unreachable!(),
    }
}

fn add_pairs(size: u8) -> Vec<(u64, u64)> {
    let sb = 1u64 << (size as u32 * 8 - 1);
    let mask = if size == 8 {
        u64::MAX
    } else {
        (1u64 << (size as u32 * 8)) - 1
    };
    vec![
        (0, 0),
        (0x0f, 1),    // AF=1, PF=0
        (0x10, 0x10), // AF=0
        (0x0f, 0x0f), // AF=1, PF=1
        (sb - 1, 1),  // OF=1, SF=1, AF=1
        (sb, sb),     // CF=1, OF=1, ZF=1
        (mask, 1),    // CF=1, ZF=1, AF=1
        (mask, mask), // CF=1, SF=1, AF=1
        (sb, sb - 1), // SF=1, OF=0, CF=0
        (0x1234_5678_9abc_def0 & mask, 0x0fed_cba9_8765_4321 & mask),
    ]
}

fn incdec_operands(size: u8) -> Vec<u64> {
    let sb = 1u64 << (size as u32 * 8 - 1);
    let mask = if size == 8 {
        u64::MAX
    } else {
        (1u64 << (size as u32 * 8)) - 1
    };
    vec![0, 1, 0x0f, 0x10, sb - 1, sb, mask]
}

fn run_matrix(bits32: bool, cfgs: &[(String, Config)]) {
    let consumer = if bits32 {
        CONSUMER_ALL_32
    } else {
        CONSUMER_ALL_64
    };
    let sizes: &[u8] = if bits32 { &[1, 2, 4] } else { &[1, 2, 4, 8] };
    let prev_prof = HELPER_PROFILE.swap(true, Relaxed);
    let mut bad = Vec::new();

    // 1. Shifts: SAR, SHL, SHR
    for op in ["sar", "shl", "shr"] {
        for &size in sizes {
            let code = assemble(&snippet_shift(op, size, consumer), bits32);
            let inlined = size >= 4;
            for (cname, cfg) in cfgs {
                let mut total_site8 = 0u64;
                for &val in &shift_operands(size) {
                    for &cnt in &shift_counts(size) {
                        let mut cpu = base_cpu(bits32, false);
                        cpu.gpr[0] = val; // RAX / EAX
                        cpu.gpr[1] = cnt as u64; // RCX / ECX (CL)
                        let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                        let h0 = materialize_site8_count();
                        let got = exec(&code, &cpu, Mode::Jit, *cfg);
                        let h1 = materialize_site8_count();
                        total_site8 += h1 - h0;
                        let d = diff(&oracle, &got);
                        if !d.is_empty() {
                            bad.push(format!(
                                "{cname} b32={bits32} {op}/s={size} val={val:#x} cnt={cnt}:\n{d}"
                            ));
                        }
                    }
                }
                if inlined {
                    if total_site8 != 0 {
                        bad.push(format!(
                            "{cname} b32={bits32} {op}/s={size}: expected 0 materialize site=8 calls, got {total_site8}"
                        ));
                    }
                } else {
                    let expected = (shift_operands(size).len() * shift_counts(size).len()) as u64;
                    if total_site8 != expected {
                        bad.push(format!(
                            "{cname} b32={bits32} {op}/s={size}: expected unchanged fall-through materialize site=8 = {expected}, got {total_site8}"
                        ));
                    }
                }
            }
        }
    }

    // 2. ADD
    for &size in sizes {
        let code = assemble(&snippet_add(size, bits32, consumer), bits32);
        let inlined = size >= 4;
        for (cname, cfg) in cfgs {
            let mut total_site8 = 0u64;
            for &(a, b) in &add_pairs(size) {
                let mut cpu = base_cpu(bits32, false);
                cpu.gpr[0] = a;
                cpu.gpr[3] = b;
                cpu.gpr[12] = 1;
                let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                let h0 = materialize_site8_count();
                let got = exec(&code, &cpu, Mode::Jit, *cfg);
                let h1 = materialize_site8_count();
                total_site8 += h1 - h0;
                let d = diff(&oracle, &got);
                if !d.is_empty() {
                    bad.push(format!(
                        "{cname} b32={bits32} add/s={size} a={a:#x} b={b:#x}:\n{d}"
                    ));
                }
            }
            if inlined {
                if total_site8 != 0 {
                    bad.push(format!(
                        "{cname} b32={bits32} add/s={size}: expected 0 materialize site=8 calls, got {total_site8}"
                    ));
                }
            } else {
                let expected = add_pairs(size).len() as u64;
                if total_site8 != expected {
                    bad.push(format!(
                        "{cname} b32={bits32} add/s={size}: expected unchanged fall-through materialize site=8 = {expected}, got {total_site8}"
                    ));
                }
            }
        }
    }

    // 3. INC and DEC (with CF in {0, 1} preserved through [ST, #RFLAGS])
    for op in ["inc", "dec"] {
        for cf_op in ["clc", "stc"] {
            for &size in sizes {
                let code = assemble(&snippet_incdec(op, cf_op, size, bits32, consumer), bits32);
                let inlined = size >= 4;
                for (cname, cfg) in cfgs {
                    let mut total_site8 = 0u64;
                    for &a in &incdec_operands(size) {
                        let mut cpu = base_cpu(bits32, false);
                        cpu.gpr[0] = a;
                        cpu.gpr[12] = 1;
                        let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                        let h0 = materialize_site8_count();
                        let got = exec(&code, &cpu, Mode::Jit, *cfg);
                        let h1 = materialize_site8_count();
                        total_site8 += h1 - h0;
                        let d = diff(&oracle, &got);
                        if !d.is_empty() {
                            bad.push(format!(
                                "{cname} b32={bits32} {cf_op};{op}/s={size} a={a:#x}:\n{d}"
                            ));
                        }
                    }
                    if inlined {
                        if total_site8 != 0 {
                            bad.push(format!(
                                "{cname} b32={bits32} {cf_op};{op}/s={size}: expected 0 materialize site=8 calls, got {total_site8}"
                            ));
                        }
                    } else {
                        let expected = incdec_operands(size).len() as u64;
                        if total_site8 != expected {
                            bad.push(format!(
                                "{cname} b32={bits32} {cf_op};{op}/s={size}: expected unchanged fall-through materialize site=8 = {expected}, got {total_site8}"
                            ));
                        }
                    }
                }
            }
        }
    }

    // 4. Flags set before x87 loads and read after the return: known all the way
    let mut over_loads: Vec<(String, Vec<(u64, u64)>)> =
        vec![("add %ebx, %eax".into(), add_pairs(4))];
    for op in ["inc", "dec"] {
        for cf_op in ["clc", "stc"] {
            let operands = incdec_operands(4).into_iter().map(|a| (a, 0)).collect();
            over_loads.push((format!("{cf_op}; {op} %eax"), operands));
        }
    }
    for op in ["shl", "shr", "sar"] {
        for cnt in [1, 6, 31] {
            let operands = shift_operands(4).into_iter().map(|a| (a, 0)).collect();
            over_loads.push((format!("{op} ${cnt}, %eax"), operands));
        }
    }
    for (op, operands) in over_loads {
        let code = assemble(&snippet_over_loads(&op, bits32, consumer), bits32);
        for (cname, cfg) in cfgs {
            let mut total_site8 = 0u64;
            for &(a, b) in &operands {
                let mut cpu = base_cpu(bits32, false);
                cpu.gpr[0] = a;
                cpu.gpr[3] = b;
                let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                let h0 = materialize_site8_count();
                let got = exec(&code, &cpu, Mode::Jit, *cfg);
                total_site8 += materialize_site8_count() - h0;
                let d = diff(&oracle, &got);
                if !d.is_empty() {
                    bad.push(format!(
                        "{cname} b32={bits32} {op} over loads a={a:#x} b={b:#x}:\n{d}"
                    ));
                }
            }
            if total_site8 != 0 {
                bad.push(format!(
                    "{cname} b32={bits32} {op} over loads: expected 0 materialize site=8 calls, got {total_site8}"
                ));
            }
        }
    }

    HELPER_PROFILE.store(prev_prof, Relaxed);
    assert!(
        bad.is_empty(),
        "carrier_dynamic (bits32={bits32}) mismatches:\n{}",
        bad.join("\n")
    );
}

#[test]
fn carrier_dynamic_inlines_add_inc_dec_sar_shl_shr_32_64_and_matches_interp() {
    let Some(_g) = setup() else { return };
    run_matrix(false, &configs());
}

#[test]
fn carrier_dynamic_inlines_i386_add_inc_dec_sar_shl_shr_and_matches_interp() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_matrix(true, &configs32());
}

#[test]
fn carrier_dynamic_kill_switch_off_restores_helper_path() {
    let Some(_g) = setup() else { return };
    let Some(off_cfg) = off_config() else {
        return;
    };
    let prev_prof = HELPER_PROFILE.swap(true, Relaxed);
    let mut bad = Vec::new();

    for (label, body, setup_cpu) in [
        (
            "sar/4",
            snippet_shift("sar", 4, CONSUMER_ALL_64),
            (|c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
                c.gpr[1] = 1;
            }) as fn(&mut CpuState),
        ),
        (
            "shl/4",
            snippet_shift("shl", 4, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
                c.gpr[1] = 1;
            },
        ),
        (
            "shr/4",
            snippet_shift("shr", 4, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
                c.gpr[1] = 1;
            },
        ),
        (
            "add/4",
            snippet_add(4, false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x7fff_ffff;
                c.gpr[3] = 1;
                c.gpr[12] = 1;
            },
        ),
        (
            "add/8",
            snippet_add(8, false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x7fff_ffff_ffff_ffff;
                c.gpr[3] = 1;
                c.gpr[12] = 1;
            },
        ),
        (
            "dec/4",
            snippet_incdec("dec", "stc", 4, false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0000;
                c.gpr[12] = 1;
            },
        ),
        (
            "inc/8",
            snippet_incdec("inc", "stc", 8, false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x7fff_ffff_ffff_ffff;
                c.gpr[12] = 1;
            },
        ),
        (
            "over loads: add %ebx, %eax",
            snippet_over_loads("add %ebx, %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x7fff_ffff;
                c.gpr[3] = 1;
            },
        ),
        (
            "over loads: stc; inc %eax",
            snippet_over_loads("stc; inc %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x7fff_ffff;
            },
        ),
        (
            "over loads: stc; dec %eax",
            snippet_over_loads("stc; dec %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0000;
            },
        ),
        (
            "over loads: shl $1, %eax",
            snippet_over_loads("shl $1, %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
            },
        ),
        (
            "over loads: shr $1, %eax",
            snippet_over_loads("shr $1, %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
            },
        ),
        (
            "over loads: sar $1, %eax",
            snippet_over_loads("sar $1, %eax", false, CONSUMER_ALL_64),
            |c: &mut CpuState| {
                c.gpr[0] = 0x8000_0001;
            },
        ),
    ] {
        let code = assemble(&body, false);
        let mut cpu = base_cpu(false, false);
        setup_cpu(&mut cpu);
        let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
        let h0 = materialize_site8_count();
        let got = exec(&code, &cpu, Mode::Jit, off_cfg);
        let h1 = materialize_site8_count();
        let d = diff(&oracle, &got);
        if !d.is_empty() {
            bad.push(format!("off {label}:\n{d}"));
        }
        // `known == None` cases must hit materialize site=8 > 0 with the kill switch off. Loads
        // leave the flags known, so those cases never need it.
        if label.starts_with("over loads") {
            if h1 != h0 {
                bad.push(format!(
                    "off {label}: expected 0 materialize site=8 calls, got {}",
                    h1 - h0
                ));
            }
        } else if h1 - h0 == 0 {
            bad.push(format!(
                "off {label}: expected materialize site=8 > 0 with kill switch off, got 0"
            ));
        }
    }

    HELPER_PROFILE.store(prev_prof, Relaxed);
    assert!(
        bad.is_empty(),
        "kill switch off failures:\n{}",
        bad.join("\n")
    );
}

fn run_faults(bits32: bool, cfgs: &[(String, Config)]) {
    let fault_consumer = if bits32 {
        "mov (%edi), %edx"
    } else {
        "mov (%rdi), %edx"
    };
    let scratch = if bits32 { "%ebp" } else { "%r12d" };
    let oracle_cfg = Config {
        interp_only: true,
        ..Config::default()
    };
    let prev_prof = HELPER_PROFILE.swap(true, Relaxed);
    let mut bad = Vec::new();

    // (label, inlined_when_ext_on, producer_leaving_known_none, rax, rbx_or_cl)
    let mut cases: Vec<(&str, bool, String, u64, u64)> = vec![
        ("sar/4", true, "sar %cl, %eax".into(), 0x8000_0003u64, 2u64),
        ("shl/4", true, "shl %cl, %eax".into(), 0x4000_0001, 1),
        ("shr/4", true, "shr %cl, %eax".into(), 0x8000_0001, 1),
        ("sar/1>w", false, "sar %cl, %al".into(), 0x80, 15),
        ("shl/2>w", false, "shl %cl, %ax".into(), 0x8001, 20),
        (
            "add/4",
            true,
            format!("add %ebx, %eax; mov $0, %ecx; sar %cl, {scratch}"),
            0x7fff_ff0f,
            0x11,
        ),
        (
            "add/1",
            false,
            format!("add %bl, %al; mov $0, %ecx; sar %cl, {scratch}"),
            0x7f,
            1,
        ),
        (
            "dec/4/stc",
            true,
            format!("stc; dec %eax; mov $0, %ecx; sar %cl, {scratch}"),
            0x8000_0000,
            0,
        ),
        (
            "inc/4/clc",
            true,
            format!("clc; inc %eax; mov $0, %ecx; sar %cl, {scratch}"),
            0x7fff_ffff,
            0,
        ),
        (
            "dec/1/stc",
            false,
            format!("stc; dec %al; mov $0, %ecx; sar %cl, {scratch}"),
            0x80,
            0,
        ),
    ];
    if !bits32 {
        cases.extend([
            (
                "sar/8",
                true,
                "sar %cl, %rax".into(),
                0x8000_0000_0000_0001,
                63,
            ),
            (
                "shl/8",
                true,
                "shl %cl, %rax".into(),
                0x8000_0000_0000_0000,
                1,
            ),
            (
                "shr/8",
                true,
                "shr %cl, %rax".into(),
                0x8000_0000_0000_0001,
                63,
            ),
            (
                "add/8",
                true,
                format!("add %rbx, %rax; mov $0, %ecx; sar %cl, {scratch}"),
                0x7fff_ffff_ffff_ff0f,
                0x11,
            ),
            (
                "dec/8/stc",
                true,
                format!("stc; dec %rax; mov $0, %ecx; sar %cl, {scratch}"),
                0x8000_0000_0000_0000,
                0,
            ),
            (
                "inc/8/stc",
                true,
                format!("stc; inc %rax; mov $0, %ecx; sar %cl, {scratch}"),
                0x7fff_ffff_ffff_ffff,
                0,
            ),
        ]);
    }

    let off = if !bits32 { off_config() } else { None };
    for (label, inlined, prod, a, b_or_cnt) in cases {
        let body = snippet_ind_edge(&prod, bits32, fault_consumer);
        let code = assemble(&body, bits32);
        let mut cpu = base_cpu(bits32, true);
        cpu.gpr[0] = a;
        if label.starts_with("add") {
            cpu.gpr[3] = b_or_cnt;
            cpu.gpr[12] = 1;
        } else if label.starts_with("inc") || label.starts_with("dec") {
            cpu.gpr[12] = 1;
        } else {
            cpu.gpr[1] = b_or_cnt;
        }
        let oracle = exec(&code, &cpu, Mode::Jit, oracle_cfg);
        assert!(
            matches!(oracle.exit, Exit::Fault(_)),
            "b32={bits32} {label}: oracle did not fault: {:?}",
            oracle.exit
        );
        for (cname, cfg) in cfgs {
            let mut c = *cfg;
            c.fault_flags = true;
            let h0 = materialize_site8_count();
            let got = exec(&code, &cpu, Mode::Jit, c);
            let h1 = materialize_site8_count();
            let d = diff(&oracle, &got);
            if !d.is_empty() {
                bad.push(format!("{cname} b32={bits32} fault {label}:\n{d}"));
            }
            let expected_site8 = if inlined { 0 } else { 1 };
            if h1 - h0 != expected_site8 {
                bad.push(format!(
                    "{cname} b32={bits32} fault {label}: expected materialize site=8 = {expected_site8}, got {}",
                    h1 - h0
                ));
            }
        }
        // Prove non-vacuously that the fault crosses carrier_dynamic: with carrier_dyn_ext off,
        // every 32/64-bit case must hit materialize site=8 before faulting.
        if inlined && let Some(mut off_c) = off {
            off_c.fault_flags = true;
            let h0 = materialize_site8_count();
            let got = exec(&code, &cpu, Mode::Jit, off_c);
            let h1 = materialize_site8_count();
            let d = diff(&oracle, &got);
            if !d.is_empty() {
                bad.push(format!("off_fault {label}:\n{d}"));
            }
            if h1 - h0 == 0 {
                bad.push(format!(
                    "off_fault {label}: expected materialize site=8 > 0 with kill switch off, got 0"
                ));
            }
        }
    }

    HELPER_PROFILE.store(prev_prof, Relaxed);
    assert!(
        bad.is_empty(),
        "fault exactness (bits32={bits32}) failures:\n{}",
        bad.join("\n")
    );
}

/// Edge-case coverage for `carrier_dynamic` + `Stubs::carrier_dyn`:
/// - `MATERIALIZED` (`FOP = 0`): `cbz w17` bypasses the stub and reaches `carrier_from_rflags`;
/// - `ADC` / `SBB`: stub returns `not_handled` (`w17 = 0`) with lazy regs intact for the helper;
/// - `SHR/8` with count 64 from `BT` on bit 63 (`FS2 = 64`);
/// - `INC` / `DEC` whose preserved `CF` comes from a lazy `ADD`/`SUB` producer, not `clc`/`stc`.
#[test]
fn carrier_dynamic_edge_kinds_materialized_adc_sbb_bt63_and_lazy_incdec() {
    let Some(_g) = setup() else { return };
    let prev_prof = HELPER_PROFILE.swap(true, Relaxed);
    let cfgs = configs();
    let mut bad = Vec::new();

    // 1. MATERIALIZED (`FOP = 0`) via `rol $1` (always MATERIALIZED even with flags_nzcv) and
    //    `pushfq`/`popfq` across non-threadable indirect jump edge: 0 site=8 materialize calls.
    for (label, prod, vals) in [
        (
            "mat/rol",
            "rol $1, %eax; mov $0, %ecx; sar %cl, %r12d",
            &[0u64, 1, 0x4000_0000, 0x8000_0000, 0xffff_ffff][..],
        ),
        (
            "mat/popfq_8d5",
            "push $0x8d5; popfq; mov $0, %ecx; sar %cl, %r12d",
            &[0u64][..],
        ),
        (
            "mat/popfq_002",
            "push $0x2; popfq; mov $0, %ecx; sar %cl, %r12d",
            &[0u64][..],
        ),
    ] {
        let code = assemble(&snippet_ind_edge(prod, false, CONSUMER_ALL_64), false);
        for (cname, cfg) in &cfgs {
            let mut site8 = 0u64;
            for &v in vals {
                let mut cpu = base_cpu(false, false);
                cpu.gpr[0] = v;
                cpu.gpr[12] = 1;
                let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                let h0 = materialize_site8_count();
                let got = exec(&code, &cpu, Mode::Jit, *cfg);
                let h1 = materialize_site8_count();
                site8 += h1 - h0;
                let d = diff(&oracle, &got);
                if !d.is_empty() {
                    bad.push(format!("{cname} {label} v={v:#x}:\n{d}"));
                }
            }
            if site8 != 0 {
                bad.push(format!(
                    "{cname} {label}: expected 0 materialize site=8 calls, got {site8}"
                ));
            }
        }
    }

    // 2. ADC and SBB fall through `Stubs::carrier_dyn`'s not-handled path (w17 = 0) to
    //    `HostSlot::Materialize` (site=8) with lazy registers preserved and flags exact.
    for (op, size, pairs) in [
        (
            "adc",
            4u8,
            &[
                (0u64, 0u64),
                (0xffff_ffff, 0),
                (0x7fff_ffff, 0),
                (0x8000_0000, 0x8000_0000),
                (0x0f, 0),
            ][..],
        ),
        (
            "sbb",
            4,
            &[
                (0, 0),
                (0, 1),
                (0x8000_0000, 0),
                (0x10, 0),
                (0xffff_ffff, 0xffff_ffff),
            ],
        ),
        (
            "adc",
            8,
            &[
                (0, 0),
                (u64::MAX, 0),
                (0x7fff_ffff_ffff_ffff, 0),
                (0x8000_0000_0000_0000, 0x8000_0000_0000_0000),
                (0x0f, 0),
            ],
        ),
        (
            "sbb",
            8,
            &[
                (0, 0),
                (0, 1),
                (0x8000_0000_0000_0000, 0),
                (0x10, 0),
                (u64::MAX, u64::MAX),
            ],
        ),
    ] {
        let (ra, rb) = (reg_a(size), reg_b(size));
        for cf_op in ["clc", "stc"] {
            let prod = format!("{cf_op}; {op} {rb}, {ra}; mov $0, %ecx; sar %cl, %r12d");
            let code = assemble(&snippet_ind_edge(&prod, false, CONSUMER_ALL_64), false);
            for (cname, cfg) in &cfgs {
                let mut site8 = 0u64;
                for &(a, b) in pairs {
                    let mut cpu = base_cpu(false, false);
                    cpu.gpr[0] = a;
                    cpu.gpr[3] = b;
                    cpu.gpr[12] = 1;
                    let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                    let h0 = materialize_site8_count();
                    let got = exec(&code, &cpu, Mode::Jit, *cfg);
                    let h1 = materialize_site8_count();
                    site8 += h1 - h0;
                    let d = diff(&oracle, &got);
                    if !d.is_empty() {
                        bad.push(format!(
                            "{cname} {cf_op};{op}/s={size} a={a:#x} b={b:#x}:\n{d}"
                        ));
                    }
                }
                let expected = pairs.len() as u64;
                if site8 != expected {
                    bad.push(format!(
                        "{cname} {cf_op};{op}/s={size}: expected fall-through materialize site=8 = {expected}, got {site8}"
                    ));
                }
            }
        }
    }

    // 3. SHR/8 with count = 64 produced by `bt $63, %rax` and `bt %r8, %rax` (`r8 = 63`).
    let bt_vals = [
        0u64,
        1,
        0x7fff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        u64::MAX,
    ];
    for (label, prod) in [
        ("bt_imm63", "bt $63, %rax; mov $0, %ecx; sar %cl, %r12d"),
        (
            "bt_reg63",
            "mov $63, %r8d; bt %r8, %rax; mov $0, %ecx; sar %cl, %r12d",
        ),
    ] {
        let code = assemble(&snippet_ind_edge(prod, false, CONSUMER_ALL_64), false);
        for (cname, cfg) in &cfgs {
            let mut site8 = 0u64;
            for &v in &bt_vals {
                let mut cpu = base_cpu(false, false);
                cpu.gpr[0] = v;
                cpu.gpr[12] = 1;
                let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                let h0 = materialize_site8_count();
                let got = exec(&code, &cpu, Mode::Jit, *cfg);
                let h1 = materialize_site8_count();
                site8 += h1 - h0;
                let d = diff(&oracle, &got);
                if !d.is_empty() {
                    bad.push(format!("{cname} {label} v={v:#x}:\n{d}"));
                }
            }
            if site8 != 0 {
                bad.push(format!(
                    "{cname} {label}: expected 0 materialize site=8 calls, got {site8}"
                ));
            }
        }
    }

    // 4. INC / DEC whose preserved CF comes from a lazy ADD or SUB producer (CF=0 and CF=1).
    for size in [4u8, 8] {
        let (ra, rb) = (reg_a(size), reg_b(size));
        let umax = if size == 8 { u64::MAX } else { u32::MAX as u64 };
        let lazy_cfs: &[(&str, &str, u64)] = &[
            ("add_cf0", "add $1", 0x10),
            ("add_cf1", "add $1", umax),
            ("sub_cf0", "sub $1", 0x10),
            ("sub_cf1", "sub $2", 1),
        ];
        for op in ["inc", "dec"] {
            for &(cf_lbl, cf_insn, bval) in lazy_cfs {
                let prod = format!("{cf_insn}, {rb}; {op} {ra}; mov $0, %ecx; sar %cl, %r12d");
                let code = assemble(&snippet_ind_edge(&prod, false, CONSUMER_ALL_64), false);
                for (cname, cfg) in &cfgs {
                    let mut site8 = 0u64;
                    for &a in &incdec_operands(size) {
                        let mut cpu = base_cpu(false, false);
                        cpu.gpr[0] = a;
                        cpu.gpr[3] = bval;
                        cpu.gpr[12] = 1;
                        let oracle = exec(&code, &cpu, Mode::Interp, Config::default());
                        let h0 = materialize_site8_count();
                        let got = exec(&code, &cpu, Mode::Jit, *cfg);
                        let h1 = materialize_site8_count();
                        site8 += h1 - h0;
                        let d = diff(&oracle, &got);
                        if !d.is_empty() {
                            bad.push(format!(
                                "{cname} {cf_lbl};{op}/s={size} a={a:#x} b={bval:#x}:\n{d}"
                            ));
                        }
                    }
                    if site8 != 0 {
                        bad.push(format!(
                            "{cname} {cf_lbl};{op}/s={size}: expected 0 materialize site=8 calls, got {site8}"
                        ));
                    }
                }
            }
        }
    }

    HELPER_PROFILE.store(prev_prof, Relaxed);
    assert!(
        bad.is_empty(),
        "carrier_dynamic edge-kind failures:\n{}",
        bad.join("\n")
    );
}

#[test]
fn carrier_dynamic_fault_after_restore_preserves_exact_eflags() {
    let Some(_g) = setup() else { return };
    run_faults(false, &configs());
}

#[test]
fn carrier_dynamic_fault_after_restore_preserves_exact_eflags_i386() {
    if testkit::skip_i386() {
        return;
    }
    let Some(_g) = setup() else { return };
    run_faults(true, &configs32());
}

#[test]
fn carrier_dynamic_word_count_delta() {
    let Some(_g) = setup() else { return };
    let Some(off_cfg) = off_config() else {
        return;
    };
    let on_cfg = configs()[0].1;
    let code = assemble(&snippet_shift("sar", 4, CONSUMER_ALL_64), false);
    let w = testkit::window();
    // SAFETY: testkit::lock() serializes all access to the test window.
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_REGION);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
    }
    let off_w = jit::block_words(off_cfg, w.code).expect("off block");
    let on_w = jit::block_words(on_cfg, w.code).expect("on block");
    let delta = on_w.len() - off_w.len();
    // Inline growth at each known==None exit must stay <= 4 words (cbz + bl stub + cbnz = 3).
    assert_eq!(
        delta,
        3,
        "expected inline carrier_dynamic ext delta of 3 words (<= 4), got {delta} (off={}, on={})",
        off_w.len(),
        on_w.len()
    );
    // Out-of-line shared stub size: SAR(30)+ADD(14)+SHL(34)+DEC(18)+INC(18)+SHR(30)+2+2 = 148.
    let stub_w = jit::carrier_dyn_stub_words();
    assert_eq!(
        stub_w, 148,
        "unexpected shared carrier_dyn_stub word count: {stub_w}"
    );
}
