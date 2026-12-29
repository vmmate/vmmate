//! partial_reg_8_16:
//! 8/16-bit register forms and AH..BH under Config::narrow_fast whose flags no one reads, against
//! FEX's OpcodeDispatcher lowering. OR/XOR/AND with an immediate as one 64-bit operation on the
//! guest register; ADD/SUB of AH..BH with a small immediate at bit 8 and a 16-bit insert; an
//! AH..BH operand of an 8-bit ALU operation through LSR #8; INC/DEC/NEG from the register as it
//! is and NOT as one EOR; MOV of a register into itself as nothing, of AH..BH into a low byte as
//! one BFXIL, of zero as one BFI from XZR; MOVSX into a 16-bit register without the
//! zero-extension. The words (x64 and i386), and the interpreter (the oracle) against the JIT
//! with flags mask 0x8d5, AH..BH and the destination as the source, under Config::default and
//! the engine's levers (crates/vmmate-xtajit engine_config_zero_idiom_and_div_match_the_
//! interpreter has rows with the Config the engine builds). i386 runs need the low 4 GiB:
//! skipped (with a SKIP line) where the window cannot be mapped (macOS outside the entitled
//! runner).

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Rng, Snap};

/// The engine's default-on switches as levers (tests/zeroidiom.rs ENGINE_ALL).
const ENGINE_ALL: &str = "every,ic,region,unit,callinl,callinl_unit,callinl_x87,fault_flags,\
     split_lock_exact,x87_t1,dispatch2,avxq,statemap,flags2,ywb,shuf1,shuf2,flagx,nzcv_carrier,\
     addr32fold,calllit,ringfault,t2poll,t2retfwd,mmx_lazy,mmxv,mmxwb,rmw_pend,narrow,repchunk,\
     maddkeep,simdlower,blendm,intfast";

fn engine() -> Config {
    let mut c = Config::default().with_levers(ENGINE_ALL).expect("levers");
    c.zero_idiom = true;
    c
}

fn words_of(src: &str, c: Config) -> usize {
    let obj = testkit::assemble(&format!("_p:\n{src}\nret\n_e:\n")).expect("assemble");
    let code = obj.func("p");
    let w = testkit::window();
    // SAFETY: the window is mapped read/write for the life of the process; the caller holds
    // testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(code);
    jit::block_words(c, w.code).expect("block").len()
}

/// (form, its words under the engine's levers with its flags dead: before, after). REX-free,
/// so the same bytes are the i386 form.
const WORDS: &[(&str, usize, usize)] = &[
    // the TGAP kernel's (at parity with FEX already)
    ("movb %al,%ah", 1, 1),
    ("addb %cl,%al", 2, 2),
    ("movw %ax,%dx", 1, 1),
    ("addw %dx,%bx", 2, 2),
    ("movzbl %ah,%ecx", 1, 1),
    // MOV
    ("movb %ah,%bl", 2, 1),
    ("movb %al,%al", 1, 0),
    ("movb %ah,%ah", 2, 0),
    ("movw %bx,%bx", 1, 0),
    ("movb $0,%ah", 2, 1),
    ("movw $0,%cx", 2, 1),
    ("movsbw %al,%cx", 3, 2),
    ("movsbw %ah,%cx", 3, 2),
    // ALU with AH..BH
    ("addb %ah,%al", 3, 2),
    ("addb %al,%ah", 3, 2),
    ("addb %ah,%ch", 4, 3),
    ("addb %ah,%ah", 4, 3),
    ("subb %ah,%cl", 3, 2),
    ("subb %cl,%ah", 3, 3),
    ("andb %al,%dh", 3, 2),
    ("orb %bh,%ch", 4, 3),
    ("xorb %ah,%bl", 3, 2),
    // ALU with an immediate
    ("orb $5,%al", 3, 2),
    ("andb $5,%al", 3, 2),
    ("xorb $5,%al", 3, 2),
    ("orb $5,%ah", 4, 2),
    ("andb $0xf0,%ah", 3, 1),
    ("orw $0x100,%ax", 2, 1),
    ("andw $0xff,%ax", 2, 1),
    ("xorw $0x1234,%cx", 3, 2),
    ("addb $3,%bh", 3, 2),
    ("subb $1,%ah", 3, 2),
    ("addb $0xff,%ch", 3, 2),
    ("addb $0x80,%ah", 3, 3),
    // INC/DEC/NEG/NOT
    ("incb %al", 3, 2),
    ("decb %ah", 3, 2),
    ("incw %ax", 3, 2),
    ("decw %bx", 3, 2),
    ("negb %al", 3, 2),
    ("negw %dx", 3, 2),
    ("notb %ah", 3, 1),
    ("notb %cl", 3, 1),
    ("notw %ax", 3, 1),
];

#[test]
fn partial_register_forms_take_fewer_words() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut bad = Vec::new();
    for bits32 in [false, true] {
        let on = Config { bits32, ..engine() };
        let off = Config {
            narrow_fast: false,
            ..on
        };
        let base = words_of("cmp %esi,%ebp", on);
        for &(form, _, after) in WORDS {
            let n = words_of(&format!("{form}\ncmp %esi,%ebp"), on) - base;
            if n != after {
                bad.push(format!("{form} bits32 {bits32}: {n} words, want {after}"));
            }
            let killed = words_of(&format!("{form}\ncmp %esi,%ebp"), off) - base;
            if killed < n {
                bad.push(format!(
                    "{form} bits32 {bits32}: {killed} words with NARROW off"
                ));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Values that carry out of a byte or a word, in registers whose upper bits are set (a stray
/// carry or a wide write shows there).
const PRE: &[&str] = &[
    "",
    "movabs $0x5a5a5a5a5a5affff,%rax\nmovabs $0xa5a5a5a5a5a5ff01,%rcx\nmovabs $0x1234567800ff80ff,%rdx\nmovabs $0x87654321ffff7f80,%rbx",
    "movabs $0xffffffffffff0000,%rax\nmovabs $0x00000000000000ff,%rcx\nmovabs $0x7fffffff00008000,%rdx\nmovabs $0xffffffff0000ff00,%rbx",
];

/// The forms checked against the interpreter: WORDS' and the destination as the source.
fn forms() -> Vec<&'static str> {
    let mut f: Vec<&str> = WORDS.iter().map(|w| w.0).collect();
    f.extend([
        "orb %ah,%ah",
        "andb %bh,%bh",
        "subb %ah,%ah",
        "xorb %ch,%ch",
        "addb %al,%al",
        "subb %cl,%cl",
        "addw %bx,%bx",
        "movb %bh,%bh",
        "movb %bh,%ch",
        "movb %ch,%al",
        "notb %bh",
        "negb %ah",
        "incb %ah",
        "decb %bl",
        "addb $0xf1,%dh",
        "subb $0xff,%bh",
        "subb $15,%ch",
        "andb $0,%ah",
        "orb $0xff,%bl",
        "xorw $-1,%dx",
        "andw $0x8001,%cx",
        "movsbw %bh,%bx",
        "movsbw %al,%ax",
    ]);
    f
}

/// (tail, flags compared): flags dead (a CMP after), the form's own flags at the end, read by
/// SETcc/ADC, and through a Jcc
const TAILS64: &[(&str, u64)] = &[
    ("cmp %r8,%r9", 0x8d5),
    ("", 0x8d5),
    ("setc %r10b\nsetz %r11b\nadc $0,%r12", 0x8d5),
    ("jz 1f\ninc %r13\n1:\ncmp %r8,%r9", 0x8d5),
];

fn diff(
    want: &Result<(Snap, Vec<u8>), vmmate_x86::Fault>,
    got: &Result<(Snap, Vec<u8>), vmmate_x86::Fault>,
    flags: u64,
) -> String {
    match (want, got) {
        (Ok(w), Ok(g)) => testkit::diff(w, g, flags),
        (Err(w), Err(g)) if w == g => String::new(),
        (w, g) => format!(
            "interpreter {:?} JIT {:?}",
            w.as_ref().err(),
            g.as_ref().err()
        ),
    }
}

#[test]
fn partial_register_forms_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0u64;
    for form in forms() {
        for pre in PRE {
            for &(tail, flags) in TAILS64 {
                let src = format!("{pre}\n{form}\n{tail}");
                let obj = testkit::assemble(&format!("_p:\n{src}\n_e:\n")).expect("assemble");
                let code = obj.func("p");
                for seed in 0..3 {
                    let mut rng = Rng(0x8a27_16b0 ^ (n << 8) ^ seed);
                    let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
                    let snap = testkit::random_snap(&mut rng, data.len() as u64);
                    let case = Case {
                        name: form,
                        code,
                        data: &data,
                        snap,
                        flag_mask: flags,
                    };
                    let want = testkit::run_emulated(&case, Mode::Interp, Config::default());
                    for (arm, c) in [("default", Config::default()), ("engine", engine())] {
                        let got = testkit::run_emulated(&case, Mode::Jit, c);
                        let d = diff(&want, &got, flags);
                        if !d.is_empty() {
                            failures.push(format!("{src} seed {seed} {arm}:\n{d}"));
                        }
                    }
                }
                n += 1;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}

/// The same forms as i386 code (bits32 for the state and the translator), flags dead (a CMP
/// after), live at the end and read by SETcc/ADC.
#[test]
fn i386_partial_register_forms_match_the_interpreter() {
    if testkit::skip_i386() {
        return;
    }
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let mut failures = Vec::new();
    let mut n = 0u64;
    let pre32 = [
        "",
        "mov $0x5a5affff,%eax\nmov $0xa5a5ff01,%ecx\nmov $0x00ff80ff,%edx\nmov $0xffff7f80,%ebx",
    ];
    let tails = [
        ("cmp %esi,%ebp", 0x8d5u64),
        ("", 0x8d5),
        ("setc %dl\nsetz %dh\nadc $0,%edi", 0x8d5),
    ];
    for form in forms() {
        for pre in pre32 {
            for (tail, flags) in tails {
                let src = format!(".code32\n_p:\n{pre}\n{form}\n{tail}\n_e:\n");
                let code = testkit::assemble(&src)
                    .expect("assemble")
                    .func("p")
                    .to_vec();
                for seed in 0..3u64 {
                    let mut rng = Rng(0x8a27_3200 ^ (n << 8) ^ seed);
                    let w = testkit::window32();
                    let mut snap = Snap::default();
                    for r in &mut snap.gpr {
                        *r = rng.u64() & 0xffff_ffff;
                    }
                    snap.gpr[4] = w.data + 0x8000;
                    snap.rflags = 0x202 | (rng.u64() & 0x8d5);
                    snap.mxcsr = 0x1f80;
                    let data: Vec<u8> = (0..0x1000).map(|_| rng.u64() as u8).collect();
                    let case = Case {
                        name: form,
                        code: &code,
                        data: &data,
                        snap,
                        flag_mask: flags,
                    };
                    let want = testkit::run_emulated32(&case, Mode::Interp, Config::default());
                    for (arm, c) in [("default", Config::default()), ("engine", engine())] {
                        let got = testkit::run_emulated32(&case, Mode::Jit, c);
                        let d = diff(&want, &got, flags);
                        if !d.is_empty() {
                            failures.push(format!("{src} seed {seed} {arm}:\n{d}"));
                        }
                    }
                }
                n += 1;
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(4)].join("\n")
    );
}
