//! XLAT-LINK (docs/designs/x86-xlink.md): tier 2's loop safe points (Config::t2_poll) and RETs forwarded
//! across joins (Config::t2_ret_fwd) on loop-shaped kernels, x64 and i386: nested loops with a break, a
//! while loop with a JMP latch, a callee whose loop stores through a pointer (its return slot
//! is not known at the join: the region is compiled again without the switch), and a callee
//! that rewrites its own return address after a loop. Every kernel ends as the interpreter
//! does under each switch, both together, with hardware TSO and over the levers; the switches
//! did what they say (counters); and a suspension requested while a region runs the loop is
//! taken (the checks that moved or went still bound the loop). i386 runs where the
//! window below 4 GiB can be mapped, on macOS in the signed runner. Its own test binary (the
//! guest-fault handlers are process-wide).
//! - `search`: a call to a function that searches a small table and stops early where it finds a
//!   match (KERNELS).

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use vmmate_x86::jit::{self, Config, Tso, fault, tier2_log, tier2_stats};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{CpuState, Emulator, Mode};

const ARITH_FLAGS: u64 = 0x8d5;

/// The kernel's source for bits32 or x64: \`{pic}\` loads the label base (i386: EBP = label 9),
/// \`{bx}\` etc. are pointer-sized registers, \`{alt}\` the address of Lalt in AX.
fn source(body: &str, funcs: &str, bits32: bool) -> String {
    let r = |s: &str| {
        if bits32 {
            format!("%e{s}")
        } else {
            format!("%r{s}")
        }
    };
    let s = format!(
        "{{pic}}; xor %esi,%esi; xor %edx,%edx; 1: mov %ecx,0x400({{bx}}); {body}; dec %ecx; jnz 1b; jmp 7f; \
         {funcs}; 7: mov %esi,0xf00({{bx}}); mov %edx,0xf04({{bx}}); xor %eax,%eax"
    );
    s.replace(
        "{pic}",
        if bits32 {
            "call 9f; 9: pop %ebp"
        } else {
            "nop"
        },
    )
    .replace(
        "{alt}",
        if bits32 {
            "lea (Lalt-9b)(%ebp),%eax"
        } else {
            "lea Lalt(%rip),%rax"
        },
    )
    .replace("{bx}", &r("bx"))
    .replace("{ax}", &r("ax"))
    .replace("{di}", &r("di"))
    .replace("{dx}", &r("dx"))
    .replace("{sp}", &r("sp"))
    .replace("; ", "\n")
}

/// (name, body, funcs)
const KERNELS: [(&str, &str, &str); 5] = [
    // the last eight counts, and a callee that searches them for a multiple of 16: its loop ends
    // at the one it finds (its place is added up) or after all eight (100 is)
    (
        "search",
        "mov %ecx,%eax; and $7,%eax; mov %ecx,0x340({bx},{ax},4); call Lf; add %eax,%esi",
        "Lf: xor %eax,%eax; 2: testl $15,0x340({bx},{ax},4); jz 3f; inc %eax; cmp $8,%eax; \
         jne 2b; mov $100,%eax; 3: ret",
    ),
    // nested counted loops, the inner one with a break
    (
        "nested",
        "mov $5,%eax; 2: mov $7,%edx; 3: add %edx,%esi; test $3,%esi; jz 4f; dec %edx; jnz 3b; 4: \
         dec %eax; jnz 2b",
        "",
    ),
    // a while loop whose latch is a JMP
    (
        "whilejmp",
        "xor %eax,%eax; 2: cmp $6,%eax; jge 3f; add %eax,%esi; inc %eax; jmp 2b; 3: nop",
        "",
    ),
    // a callee whose loop stores through a pointer: its return slot is not known after it
    (
        "calleestore",
        "call Ls; add %eax,%esi; add 0x30c({bx}),%esi",
        "Ls: xor %edx,%edx; 2: mov %edx,0x300({bx},{dx},4); inc %edx; cmp $5,%edx; jl 2b; \
         mov %edx,%eax; ret",
    ),
    // a callee that rewrites its own return address (every 16th call) after a loop
    (
        "retaddr",
        "call Lr; add $1,%esi; jmp 5f; Lalt: add $100,%esi; 5: nop",
        "Lr: xor %edx,%edx; 2: inc %edx; cmp $3,%edx; jl 2b; test $15,%ecx; jnz 4f; {alt}; \
         mov {ax},({sp}); 4: ret",
    ),
];

fn code(name: &str, bits32: bool) -> Vec<u8> {
    let (_, body, funcs) = KERNELS.iter().find(|k| k.0 == name).unwrap();
    let src = source(body, funcs, bits32);
    let src = if bits32 {
        format!(".code32\n_p:\n{src}\n_e:\n")
    } else {
        format!("_p:\n{src}\n_e:\n")
    };
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn snap(bits32: bool, iters: u64) -> Snap {
    let w = if bits32 {
        window(true)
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

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn run(
    name: &str,
    bits32: bool,
    iters: u64,
    mode: Mode,
    cfg: Config,
    prep: impl FnOnce(&mut CpuState),
) -> (Snap, Vec<u8>) {
    let c = code(name, bits32);
    let d = vec![0u8; 0x1000];
    let case = Case {
        name,
        code: &c,
        data: &d,
        snap: snap(bits32, iters),
        flag_mask: ARITH_FLAGS,
    };
    let r = if bits32 {
        testkit::run_emulated32_with(&case, mode, cfg, |_: &mut Emulator, c| prep(c))
    } else {
        testkit::run_emulated_with(&case, mode, cfg, prep)
    };
    r.unwrap_or_else(|f| {
        panic!(
            "{name} bits32 {bits32} {mode:?}: faulted: {f:?}\n{:#?}",
            tier2_log()
        )
    })
}

/// The configurations compared: tier 2 alone, each switch, both, both with hardware TSO, and
/// both over the levers.
fn configs(n: u32) -> Vec<(&'static str, Config)> {
    let t2 = Config {
        tier2: n,
        tier2_i386: true,
        ..Config::default()
    };
    let both = Config {
        t2_poll: true,
        t2_ret_fwd: true,
        ..t2
    };
    let lev = |l: &str| {
        let mut c = Config::default().with_levers(l).expect("levers");
        c.tier2 = n;
        c.tier2_i386 = true;
        c
    };
    vec![
        ("t2", t2),
        (
            "t2poll",
            Config {
                t2_poll: true,
                ..t2
            },
        ),
        (
            "t2retfwd",
            Config {
                t2_ret_fwd: true,
                ..t2
            },
        ),
        ("both", both),
        (
            "both,tso",
            Config {
                tso: Tso::Hardware,
                ..both
            },
        ),
        (
            "both,levers",
            lev("every,ic,fault_flags,dispatch2,t2poll,t2retfwd"),
        ),
    ]
}

#[test]
fn t2link_kernels_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let c = |k: &AtomicU64| k.load(SeqCst);
    let s0 = (
        c(&jit::T2POLL_LATCH),
        c(&jit::T2POLL_COVERED),
        c(&jit::T2_RET_JOIN),
    );
    for &bits32 in testkit::guest_widths() {
        for (name, _, _) in KERNELS {
            for iters in [37, 300] {
                let i = run(name, bits32, iters, Mode::Interp, Config::default(), |_| {});
                for n in [2, 32] {
                    for (cn, cfg) in configs(n) {
                        let before = tier2_stats().regions;
                        let j = run(name, bits32, iters, Mode::Jit, cfg, |_| {});
                        let diff = testkit::diff(&i, &j, ARITH_FLAGS);
                        assert!(
                            diff.is_empty(),
                            "{name} bits32 {bits32} {iters} iterations, {cn} ({n} profiled): differs from the interpreter:\n{diff}\n{:#?}",
                            tier2_log()
                        );
                        if iters == 300 && n == 2 {
                            assert!(
                                tier2_stats().regions > before,
                                "{name} bits32 {bits32} {cn}: no region\n{:#?}",
                                tier2_log()
                            );
                        }
                    }
                }
            }
        }
    }
    let s = (
        c(&jit::T2POLL_LATCH) - s0.0,
        c(&jit::T2POLL_COVERED) - s0.1,
        c(&jit::T2_RET_JOIN) - s0.2,
    );
    eprintln!("t2link: latch {} covered {} ret_join {}", s.0, s.1, s.2);
    assert!(s.0 > 0 && s.1 > 0 && s.2 > 0, "a switch did nothing: {s:?}");
    assert!(
        tier2_log()
            .iter()
            .any(|l| l.contains("return slots forgotten at joins")),
        "calleestore's region was never compiled again without return slots at joins"
    );
}

/// RINGFAULT (Config::ring_fault) and CALLLIT (Config::call_lit) in tier 1: a recursion 6,000
/// deep (past the ring's 4,096 entries and the page below it: the push faults and wraps) and
/// back, and a loop of calls whose callee drops its return address and jumps back (the ring
/// only grows, wrapping again and again), end as the interpreter does, x64 and i386, with the
/// pushes wrapped by the fault handler at least once each.
#[test]
fn ringfault_deep_calls_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let deep = "mov $6000,%eax; call Ld; add %eax,%esi";
    let deep_f = "Ld: dec %eax; jz 2f; push {ax}; call Ld; pop {dx}; add %edx,%eax; 2: ret";
    let drop = "mov $12000,%eax; 2: call Lj; 3: dec %eax; jnz 2b";
    let drop_f = "Lj: add $DROP,{sp}; inc %esi; jmp 3b";
    for &bits32 in testkit::guest_widths() {
        for (name, body, funcs) in [("deep", deep, deep_f), ("drop", drop, drop_f)] {
            let funcs = funcs.replace("DROP", if bits32 { "4" } else { "8" });
            let src = source(body, &funcs, bits32);
            let src = if bits32 {
                format!(".code32\n_p:\n{src}\n_e:\n")
            } else {
                format!("_p:\n{src}\n_e:\n")
            };
            let c = testkit::assemble(&src)
                .expect("assemble")
                .func("p")
                .to_vec();
            let d = vec![0u8; 0x1000];
            let mut s = snap(bits32, 2);
            s.gpr[4] = window(bits32).data + 0xf_f000;
            let case = Case {
                name,
                code: &c,
                data: &d,
                snap: s,
                flag_mask: ARITH_FLAGS,
            };
            let go = |mode, cfg| {
                let r = if bits32 {
                    testkit::run_emulated32(&case, mode, cfg)
                } else {
                    testkit::run_emulated(&case, mode, cfg)
                };
                r.unwrap_or_else(|f| panic!("{name} bits32 {bits32}: {f:?}"))
            };
            let i = go(Mode::Interp, Config::default());
            for levers in [
                "dispatch2,ringfault",
                "every,ic,fault_flags,dispatch2,calllit,ringfault",
            ] {
                let w0 = jit::RING_WRAPS.load(SeqCst);
                let j = go(
                    Mode::Jit,
                    Config::default().with_levers(levers).expect("levers"),
                );
                let diff = testkit::diff(&i, &j, ARITH_FLAGS);
                assert!(diff.is_empty(), "{name} bits32 {bits32} [{levers}]: {diff}");
                assert!(
                    jit::RING_WRAPS.load(SeqCst) > w0,
                    "{name} bits32 {bits32} [{levers}]: no push wrapped"
                );
            }
            // the stats line's ring counters (Config::count_ind): every CALL pushed, every RET
            // of the recursion popped
            let (p0, q0) = (
                jit::ic::RING_PUSHES.load(SeqCst),
                jit::ic::RING_POPS.load(SeqCst),
            );
            let mut cfg = Config::default()
                .with_levers("dispatch2,ringfault")
                .expect("levers");
            cfg.count_ind = true;
            let j = go(Mode::Jit, cfg);
            assert!(
                testkit::diff(&i, &j, ARITH_FLAGS).is_empty(),
                "{name}: counted run"
            );
            let (calls, rets) = if name == "deep" {
                (5999, 5999)
            } else {
                (12000, 0)
            };
            assert!(
                jit::ic::RING_PUSHES.load(SeqCst) - p0 >= calls
                    && jit::ic::RING_POPS.load(SeqCst) - q0 >= rets,
                "{name} bits32 {bits32}: ring pushes {} pops {}",
                jit::ic::RING_PUSHES.load(SeqCst) - p0,
                jit::ic::RING_POPS.load(SeqCst) - q0
            );
        }
    }
}

static SAFE_CALLS: AtomicU64 = AtomicU64::new(0);
/// The guest's outer count (data+0x400) when the suspension was taken.
static SAFE_AT: AtomicU64 = AtomicU64::new(0);
static SAFE_DATA: AtomicU64 = AtomicU64::new(0);

/// SAFE_POINT: take the request (as the host's suspend would), note the loop's count, go on.
extern "C" fn safe_point(cpu: *mut CpuState) -> u64 {
    SAFE_CALLS.fetch_add(1, SeqCst);
    // SAFETY: the running thread's own state; the data window is mapped for the process.
    unsafe {
        let n = std::ptr::read_volatile((SAFE_DATA.load(SeqCst) + 0x400) as *const u32);
        SAFE_AT.store(n as u64, SeqCst);
        (*cpu).set_pending_byte(0, 0);
    }
    0
}

/// A loop kernel under both switches (and hardware TSO) with a suspension requested from
/// another thread while its region runs: taken once, mid-loop, and the run ends as without it.
/// The loop itself runs at least 50 ms: 200 000 iterations take ~2 ms natively on an M2, so the
/// run had ended before the kicker thread first read the count (it then saw the last count, 1,
/// and requested the suspension after the run), where qemu takes
/// seconds. A run's time includes its translations, so the count grows until the loop's share
/// is what grows the time (four times the iterations, at least twice the time), or a run takes
/// a second (qemu's first).
#[test]
fn t2link_loop_takes_a_suspension() {
    for kernel in ["nested", "search"] {
        takes_a_suspension(kernel);
    }
}

fn takes_a_suspension(kernel: &str) {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let cfg = Config {
        tier2: 32,
        t2_poll: true,
        t2_ret_fwd: true,
        ..Config::default()
    };
    let (mut iters, mut last) = (200_000u64, None);
    loop {
        let t0 = std::time::Instant::now();
        run(kernel, false, iters, Mode::Jit, cfg, |_| {});
        let t = t0.elapsed();
        let grew = last.is_some_and(|l| t >= 2 * l);
        if t >= std::time::Duration::from_secs(1)
            || t >= std::time::Duration::from_millis(100) && grew
            || iters >= 1 << 28
        {
            break;
        }
        last = Some(t);
        iters *= 4;
    }
    for &bits32 in testkit::guest_widths() {
        for tso in [Tso::None, Tso::Hardware] {
            let cfg = Config {
                tier2: 32,
                tier2_i386: true,
                t2_poll: true,
                t2_ret_fwd: true,
                tso,
                ..Config::default()
            };
            let want = run(kernel, bits32, iters, Mode::Jit, cfg, |_| {});
            let data = window(bits32).data;
            SAFE_DATA.store(data, SeqCst);
            SAFE_CALLS.store(0, SeqCst);
            jit::SAFE_POINT.store(safe_point as *const () as usize, SeqCst);
            let before = tier2_stats().regions;
            let mut kicker = None;
            let got = run(kernel, bits32, iters, Mode::Jit, cfg, |cpu| {
                let cpu = cpu as *mut CpuState as usize;
                kicker = Some(std::thread::spawn(move || {
                    let t0 = std::time::Instant::now();
                    // SAFETY: the data window, mapped for the life of the process; read only.
                    let count =
                        || unsafe { std::ptr::read_volatile((data + 0x400) as *const u32) } as u64;
                    while !(1..=iters / 2).contains(&count()) {
                        assert!(t0.elapsed().as_secs() < 120, "the loop never got halfway");
                        std::thread::yield_now();
                    }
                    // SAFETY: the state outlives the run; byte 0 of pending takes single-byte
                    // stores from other threads (CpuState::kick).
                    unsafe { (*(cpu as *mut CpuState)).set_pending_byte(0, 1) };
                }));
            });
            jit::SAFE_POINT.store(0, SeqCst);
            kicker.expect("kicker").join().expect("kicker");
            let d = testkit::diff(&want, &got, 0);
            assert!(d.is_empty(), "{kernel} bits32 {bits32} {tso:?}: {d}");
            assert!(
                tier2_stats().regions > before,
                "{kernel} bits32 {bits32}: no region"
            );
            assert_eq!(
                SAFE_CALLS.load(SeqCst),
                1,
                "{kernel} bits32 {bits32} {tso:?}"
            );
            let at = SAFE_AT.load(SeqCst);
            assert!(
                (1000..=iters / 2).contains(&at),
                "{kernel} bits32 {bits32} {tso:?}: suspension taken at count {at}"
            );
        }
    }
}
