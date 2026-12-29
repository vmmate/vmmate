//! XPERF-DISPATCH (\`Config::dispatch2\`, docs/designs/x86-dispatch2.md): cheaper block edges.
//! Without the switch the code is main's (the CALL/RET words below are those of the Mac dev
//! engine's x264 hot-block dump); with it the return ring wraps and clamps
//! without masking and stays exact through calls that never return, returns that were never
//! called, and suspension requests. The i386 tests run where the window below 4 GiB can be
//! mapped, on macOS in the signed runner.

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config, Jit, fault};
use vmmate_x86::testkit::{self, Case, Snap};

fn d2() -> Config {
    Config {
        dispatch2: true,
        ..Config::default()
    }
}

fn levers(names: &str) -> Config {
    Config::default()
        .with_levers(names)
        .unwrap_or_else(|| panic!("unknown lever in {names}"))
}

fn x64(src: &str) -> Vec<u8> {
    testkit::assemble(&format!("_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec()
}

/// The first block of \`src\` (x64) translated without and with the switch.
fn both(src: &str) -> (Vec<u32>, Vec<u32>) {
    let code = x64(src);
    let mut off = Jit::new(Config::default());
    let mut on = Jit::new(d2());
    let mut w = jit::codegen_words(&mut [&mut off, &mut on], &code).into_iter();
    let off = w.next().flatten().expect("translates without the switch");
    let on = w.next().flatten().expect("translates with the switch");
    (off, on)
}

/// Whether \`words\` holds \`seq\` contiguously (\`None\`: any word).
fn has(words: &[u32], seq: &[Option<u32>]) -> bool {
    words
        .windows(seq.len())
        .any(|w| w.iter().zip(seq).all(|(x, s)| s.is_none_or(|s| *x == s)))
}

// RET (x64): ldur x16, [x15]; add x15, x15, #8; ldp x9, x10, [x24]; add x17, x24, #16;
// bfxil x24, x17, #0, #16; cmp x9, x16; b.ne; ret x10
const MAIN_RET: &[Option<u32>] = &[
    Some(0xf840_01f0),
    Some(0x9100_21ef),
    Some(0xa940_2b09),
    Some(0x9100_4311),
    Some(0xb340_3e38),
    Some(0xeb10_013f),
    None,
    Some(0xd65f_0140),
];
// ldr x16, [x15], #8; ldp x9, x10, [x24], #16; cmp x9, x16; b.ne; ret x10
const D2_RET: &[Option<u32>] = &[
    Some(0xf840_85f0),
    Some(0xa8c1_2b09),
    Some(0xeb10_013f),
    None,
    Some(0xd65f_0140),
];
// CALL (x64): stur x9, [x15, #-8]; sub x15, x15, #8; adr x10, cont; sub x17, x24, #16;
// bfxil x24, x17, #0, #16; stp x9, x10, [x24]
const MAIN_CALL: &[Option<u32>] = &[
    Some(0xf81f_81e9),
    Some(0xd100_21ef),
    None,
    Some(0xd100_4311),
    Some(0xb340_3e38),
    Some(0xa900_2b09),
];
// str x9, [x15, #-8]!; adr x10, cont; stp x9, x10, [x24, #-16]!; orr x24, x24, #0x10000
const D2_CALL: &[Option<u32>] = &[
    Some(0xf81f_8de9),
    None,
    Some(0xa9bf_2b09),
    Some(0xb270_0318),
];

/// Without the switch a CALL and a RET translate to main's words; with it to the shorter ones.
#[test]
fn call_and_ret_words() {
    let (off, on) = both("ret");
    assert!(has(&off, MAIN_RET), "{off:08x?}");
    assert!(has(&on, D2_RET) && !has(&on, MAIN_RET), "{on:08x?}");
    let (off, on) = both("call 2f; nop; 2: ret");
    assert!(has(&off, MAIN_CALL), "{off:08x?}");
    assert!(has(&on, D2_CALL) && !has(&on, MAIN_CALL), "{on:08x?}");
    let (off, on) = both("mov (%rbx),%rax; call *%rax");
    assert!(
        has(&off, &MAIN_CALL[..2]) && has(&off, &MAIN_CALL[3..]),
        "{off:08x?}"
    );
    assert!(
        has(&on, &D2_CALL[..1]) && has(&on, &D2_CALL[2..]),
        "{on:08x?}"
    );
    // RET imm16 at or above 256 bytes keeps the ldur/add pair
    let (_, on) = both("ret $0x200");
    assert!(on.contains(&0xf840_01f0), "{on:08x?}");
}

/// Blocks with no CALL, RET or ZF/SF condition on a known ADC/SBB translate to the same words
/// with the switch on and off.
#[test]
fn other_blocks_do_not_change() {
    for src in [
        "add %rax,%rbx; sub $3,%rcx; jne 1f; nop; 1: nop",
        "1: sub $1,%rcx; jnz 1b",
        "1: dec %rcx; jnz 1b",
        "mov 8(%rsp),%rax; mov %rax,(%rbx); lea 4(%rax,%rcx,8),%rdx; jmp *%rdx",
        "cmp %eax,%ebx; setb %cl; cmovne %edx,%eax; jl 1f; nop; 1: nop",
        "push %rbp; mov %rsp,%rbp; pop %rbp; jmp *(%rbx)",
        "shl $3,%eax; adc $1,%ecx; jc 1f; nop; 1: nop",
        "movups (%rbx),%xmm0; addps %xmm1,%xmm0; movups %xmm0,(%rbx); jmp 1f; 1: nop",
    ] {
        let (off, on) = both(src);
        assert_eq!(off, on, "{src}");
    }
}

/// ZF of a known SBB byte (Octane's \`cond cc=5 kind=10 size=1\`) needs no flags helper with the
/// switch: fewer words.
#[test]
fn sbb_zf_is_inline() {
    let (off, on) = both("cmp $2,%eax; sbb %al,%al; jne 1f; nop; 1: nop");
    assert!(on.len() < off.len(), "{} vs {} words", on.len(), off.len());
}

fn snap(iters: u64, bits32: bool) -> Snap {
    let w = if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    };
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[1] = iters;
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    s
}

/// A loop of \`iters\` rounds of \`body\` (\`1:\` the head, ECX the count, EDX the sum), \`funcs\`
/// after it.
fn kernel(pro: &str, body: &str, funcs: &str, bits32: bool) -> Vec<u8> {
    let (dec, code32) = if bits32 {
        ("dec %ecx", ".code32\n")
    } else {
        ("dec %rcx", "")
    };
    let src =
        format!("{pro}xor %edx,%edx; 1: {body}; {dec}; jnz 1b; jmp 7f; {funcs}; 7: xor %eax,%eax");
    testkit::assemble(&format!("{code32}_p:\n{}\n_e:\n", src.replace("; ", "\n")))
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn run(code: &[u8], iters: u64, bits32: bool, mode: Mode, cfg: Config) -> (Snap, Vec<u8>) {
    let data = vec![0u8; 0x1000];
    let case = Case {
        name: "dispatch2",
        code,
        data: &data,
        snap: snap(iters, bits32),
        flag_mask: 0,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    r.unwrap_or_else(|f| panic!("{f:?}"))
}

/// The ring's edges: calls that never return (each round leaves one entry: the cursor wraps
/// from the ring's bottom to its top every 4096 rounds) and returns that were never called
/// (each round pops one: the cursor runs past the top, reads the sentinel and is clamped back),
/// with a predicted call and return in every round, for 10000 rounds; the JIT ends where the
/// interpreter does, with the switch and without it. Without the wrap or the clamp the cursor
/// would leave the ring's mapping within a few hundred rounds.
fn ring_edges(bits32: bool) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let (sp, ax, dx, si) = if bits32 {
        ("%esp", "%eax", "%edx", "%esi")
    } else {
        ("%rsp", "%rax", "%rdx", "%rsi")
    };
    let lf = format!("Lf: lea 1({dx}),{dx}; ret");
    let after = if bits32 {
        "call 9f; 9: pop %edi; lea (8f-9b)(%edi),%esi; ".to_string()
    } else {
        "lea 8f(%rip),%rsi; ".to_string()
    };
    let cases = [
        // a call whose callee drops its return address (not \`call $+5\`: a ring entry)
        (
            "deep",
            String::new(),
            format!("call 5f; nop; 5: pop {ax}; call Lf"),
        ),
        // a return to an address pushed by hand
        (
            "retmiss",
            after,
            format!("push {si}; ret; 8: call Lf; add $0,{sp}"),
        ),
    ];
    for (name, pro, body) in cases {
        let code = kernel(&pro, &body, &lf, bits32);
        let want = run(&code, 10_000, bits32, Mode::Interp, Config::default());
        assert_eq!(want.0.gpr[2], 10_000, "{name}: the kernel did nothing");
        for names in ["", "dispatch2", "every,ic,dispatch2", "every,ic"] {
            let got = run(&code, 10_000, bits32, Mode::Jit, levers(names));
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "{name} [{names}] bits32 {bits32}: {d}");
        }
    }
}

#[test]
fn ring_edges_x64() {
    ring_edges(false);
}

#[test]
fn ring_edges_i386() {
    if testkit::skip_i386() {
        return;
    }
    ring_edges(true);
}

/// The first CALL and RET of a run hit the ring. One call and its
/// return in a fresh run make no indirect-stub entry (`Config::count_ind`), with the switch and
/// without it, under `Config::call_cont` (the engine default, which keeps the cursor across
/// the exit that translates the callee). Before the fix a run started the cursor at the ring's
/// bottom, so under the switch the first push wrote the spare slot and its return missed.
fn first_return_hits(bits32: bool) {
    use jit::ic::STUB_PROBES;
    use std::sync::atomic::Ordering::SeqCst;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let dx = if bits32 { "%edx" } else { "%rdx" };
    let code = kernel("", "call Lf", &format!("Lf: lea 1({dx}),{dx}; ret"), bits32);
    let mut got = Vec::new();
    for names in ["call_cont", "call_cont,dispatch2", "every,ic,dispatch2"] {
        let cfg = Config {
            count_ind: true,
            ..levers(names)
        };
        let p0 = STUB_PROBES.load(SeqCst);
        let (s, _) = run(&code, 1, bits32, Mode::Jit, cfg);
        assert_eq!(s.gpr[2], 1, "[{names}] the kernel did nothing");
        got.push((names, STUB_PROBES.load(SeqCst) - p0));
    }
    assert!(
        got.iter().all(|g| g.1 == 0),
        "bits32 {bits32}: indirect-stub entries {got:?}"
    );
}

#[test]
fn first_return_hits_x64() {
    first_return_hits(false);
}

#[test]
fn first_return_hits_i386() {
    if testkit::skip_i386() {
        return;
    }
    first_return_hits(true);
}

static SAFE_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SAFE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// SAFE_POINT: take the request, note the loop's count (the guest stores it at data+0x400),
/// go on.
extern "C" fn safe_point(cpu: *mut vmmate_x86::CpuState) -> u64 {
    SAFE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: the running thread's own state; the data window is mapped for the process.
    unsafe {
        let n = std::ptr::read_volatile((testkit::window().data + 0x400) as *const u32);
        SAFE_AT.store(n as u64, std::sync::atomic::Ordering::SeqCst);
        (*cpu).set_pending_byte(0, 0);
    }
    0
}

/// A tight loop of calls and returns (every edge but the back edge linked past its check, the
/// returns through the ring) still reaches a safe point: a suspension requested from another
/// thread while it runs is taken mid-loop, and the run ends as one without it.
#[test]
fn call_loop_takes_a_suspension() {
    use std::sync::atomic::Ordering::SeqCst;
    fault::install_guest_faults();
    let _g = testkit::lock();
    let iters = 3_000_000u64;
    let code = kernel(
        "",
        "mov %rcx,%r8; mov %ecx,0x400(%rbx); call Lf",
        "Lf: add %r8,%rdx; ret",
        false,
    );
    let counter = testkit::window().data + 0x400;
    for names in ["dispatch2", "every,ic,dispatch2"] {
        let cfg = levers(names);
        let data = vec![0u8; 0x1000];
        let case = Case {
            name: "d2_suspend",
            code: &code,
            data: &data,
            snap: snap(iters, false),
            flag_mask: 0,
        };
        let want = testkit::run_emulated(&case, Mode::Jit, cfg).expect("run");
        SAFE_CALLS.store(0, SeqCst);
        SAFE_AT.store(0, SeqCst);
        jit::SAFE_POINT.store(safe_point as *const () as usize, SeqCst);
        let mut kicker = None;
        let mut emu = vmmate_x86::Emulator::with_config(Mode::Jit, cfg);
        let got = testkit::run_emulated_on(&mut emu, true, &case, Mode::Jit, cfg, |cpu| {
            let cpu = cpu as *mut vmmate_x86::CpuState as usize;
            kicker = Some(std::thread::spawn(move || {
                // (once the loop has run a thousand rounds: the guest counts down at
                // data+0x400)
                let t0 = std::time::Instant::now();
                let count = || {
                    // SAFETY: the data window, mapped for the life of the process; read only.
                    unsafe { std::ptr::read_volatile(counter as *const u32) as u64 }
                };
                while !(1..=iters - 1000).contains(&count()) {
                    assert!(t0.elapsed().as_secs() < 60, "the loop never started");
                    std::thread::yield_now();
                }
                // SAFETY: as above; byte 0 of pending takes single-byte stores from other
                // threads (CpuState::kick).
                unsafe { (*(cpu as *mut vmmate_x86::CpuState)).set_pending_byte(0, 1) };
            }));
        });
        jit::SAFE_POINT.store(0, SeqCst);
        kicker.expect("kicker").join().expect("kicker");
        let got = got.expect("run");
        let d = testkit::diff(&want, &got, 0);
        assert!(d.is_empty(), "[{names}] {d}");
        assert_eq!(SAFE_CALLS.load(SeqCst), 1, "[{names}]");
        let at = SAFE_AT.load(SeqCst);
        assert!(
            (1..=iters - 1000).contains(&at),
            "[{names}] suspension taken at count {at}"
        );
    }
}
