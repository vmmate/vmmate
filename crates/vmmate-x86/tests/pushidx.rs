//! XLAT-2X PUSHIDX (Config::push_index): PUSH as one pre-index STR and POP r64 as one
//! post-index LDR into the register. Every case runs in the interpreter (the oracle) and in the
//! JIT under the engine's levers with and without the switch:
//! - a hot loop of every PUSH and POP form (registers, R8-R15, immediates, memory, RSP itself,
//!   POP m with an RSP-based address, 16-bit forms): the interpreter's state exactly;
//! - a PUSH and a POP whose access faults (RSP into an unmapped page): the page fault at the
//!   instruction with RSP as it was and every register as tier 1 without the switch has them,
//!   so a handler that resumes runs it again;
//! - the words: each PUSH is one host instruction shorter and each POP r two.
//!
//! x64 only (macOS and Linux); the i386 forms run in difforacle's pushidx tiers on Linux.

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

/// CF PF AF ZF SF OF.
const ARITH_FLAGS: u64 = 0x8d5;
const ENGINE: &str = "every,ic,fault_flags,x87_t1,dispatch2";

fn cfg(levers: &str, on: bool) -> Config {
    let mut c = Config::default()
        .with_levers(levers)
        .unwrap_or_else(|| panic!("unknown lever in {levers}"));
    c.push_index = on;
    c
}

fn assemble(body: &str) -> Vec<u8> {
    let src = format!(".text\n_p:\n{}\n_e:\n", body.replace("; ", "\n"));
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn case<'a>(code: &'a [u8], data: &'a [u8], rsp: u64) -> Case<'a> {
    let w = testkit::window();
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    for (k, v) in s.gpr.iter_mut().enumerate() {
        *v = 0x0101_0101_0101_0101u64.wrapping_mul(k as u64 + 3) ^ 0x8000_0000_0000_0000;
    }
    s.gpr[4] = rsp;
    s.gpr[5] = w.data;
    Case {
        name: "pushidx",
        code,
        data,
        snap: s,
        flag_mask: ARITH_FLAGS,
    }
}

const LOOP: &str = "mov $60,%ecx; \
    1: push %rbx; push %r12; push $-5; push $0x12345678; pushq 0x100(%rbp); push %rsp; \
    pop %r8; pop %r9; popq 0x108(%rbp); pop %r10; pop %r11; pop %rdi; \
    pushw %dx; popw %si; push %r15; popq 8(%rsp); pop %rax; push %rsp; pop %rsp; \
    add %r8,%r13; add %r9,%r13; add %r10,%r14; add %r11,%r14; add %rsi,%r14; add %rdi,%r13; \
    add $3,%rbx; dec %ecx; jnz 1b; \
    mov %r13,0xf00(%rbp); mov %r14,0xf08(%rbp); mov %rsp,0xf10(%rbp)";

#[test]
fn x64_every_push_and_pop_form_matches_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    let code = assemble(LOOP);
    let data: Vec<u8> = (0..0x1000u32).map(|k| (k * 13 + 7) as u8).collect();
    let c = case(&code, &data, w.data + 0x800);
    let want = testkit::run_emulated(&c, Mode::Interp, Config::default()).expect("interp");
    for lv in ["", ENGINE] {
        for on in [false, true] {
            let got = testkit::run_emulated(&c, Mode::Jit, cfg(lv, on)).expect("jit");
            let d = testkit::diff(&want, &got, ARITH_FLAGS);
            assert!(d.is_empty(), "levers {lv:?} push_index {on}: {d}");
        }
    }
}

/// The page fault of a PUSH or POP whose access misses: (rip, registers) at the fault.
fn at_fault(body: &str, rsp: u64, c: Config) -> (u64, [u64; 16]) {
    let code = assemble(body);
    let data = vec![0u8; 0x1000];
    let k = case(&code, &data, rsp);
    let r = testkit::run_emulated(&k, Mode::Jit, c);
    assert_eq!(r.err(), Some(Fault::PageFault), "{body}: no page fault");
    let s = testkit::last_state();
    (s.rip, s.gpr)
}

#[test]
fn x64_faulting_push_and_pop_leave_rsp_as_it_was() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    // (RSP into the unmapped first page: the store or load faults)
    for (body, rsp) in [
        ("mov $7,%eax; push %rbx; mov $9,%eax", 0x1008u64),
        ("mov $7,%eax; push $0x77; mov $9,%eax", 0x1008),
        ("mov $7,%eax; pop %rbx; mov $9,%eax", 0x1000),
        ("mov $7,%eax; pop %r12; mov $9,%eax", 0x1000),
    ] {
        // (the reference is tier 1 without the switch: the interpreter does not take a host
        // fault in a test run)
        let want = at_fault(body, rsp, cfg("", false));
        assert_eq!(want.1[4], rsp, "{body}: RSP moved");
        for lv in ["", ENGINE] {
            for on in [false, true] {
                let got = at_fault(body, rsp, cfg(lv, on));
                assert_eq!(got.0, want.0, "{body} {lv:?} {on}: rip");
                assert_eq!(got.1, want.1, "{body} {lv:?} {on}: registers");
            }
        }
    }
}

#[test]
fn x64_push_is_one_word_and_pop_two_words_shorter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let w = testkit::window();
    // PUSH r, PUSH imm and PUSH RSP (STUR + SUB -> STR pre-index): one word each; POP r
    // (LDUR + ADD + MOV -> LDR post-index): two words each; POP m keeps its form: 3 + 2 * 2
    let code = assemble("push %rbx; push $5; push %rsp; popq 8(%rbp); pop %r12; pop %rbx; ret");
    // SAFETY: the window is mapped read/write for the process; held under testkit::lock.
    let region = unsafe { std::slice::from_raw_parts_mut(w.code as *mut u8, testkit::CODE_REGION) };
    region.fill(0xcc);
    region[..code.len()].copy_from_slice(&code);
    for lv in ["", ENGINE] {
        let off = jit::block_words(cfg(lv, false), w.code)
            .expect("translate")
            .len();
        let on = jit::block_words(cfg(lv, true), w.code)
            .expect("translate")
            .len();
        assert_eq!(off - on, 7, "levers {lv:?}: {off} words off, {on} on");
    }
}
