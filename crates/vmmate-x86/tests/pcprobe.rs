//! A VMMATE_X86_PROBE hit on a translated guest block logs the state at the probed
//! instruction and changes nothing else. Probes are process-wide and decided before the first
//! translation, so every test here runs its own part of one listing (`program`), placed once in
//! the window with all its probes installed.

use std::sync::OnceLock;

use vmmate_x86::jit::{Config, SharedJit, probe};
use vmmate_x86::state::fl;
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

const LISTING: &str = "
_p:
_a0: mov $0x1234,%eax
    lea 0x40(%rsp),%rcx
_a1: add $1,%rax
_a2: add %rcx,%rdx
    dec %r8
    jnz _a2
_a9: int3
_b0: mov $1,%eax
    sub $1,%eax
_b1: jnz _b2
    mov $7,%ebx
_b2: mov $2,%eax
    sub $1,%eax
_b3: jnz _b4
    mov $9,%esi
_b4: nop
_b9: int3
_c0: dec %ecx
    jnz _c0
_c9: int3
_d0: call _d1
    jmp _d9
_d1: call *(%rsi)
_d2: ret
_d5: nop
    ret
_d9: int3
_e0: add $1,%rax
_e1: nop
_e9: int3
_f0: mov $5,%eax
    cmp $5,%eax
    call _f1
    jmp _f9
_f1: nop
    ret
_f9: int3
_z:
";

/// The listing's guest address of label `_<name>`.
fn at(name: &str) -> u64 {
    let (w, obj) = program();
    w + (obj.sym(name) - obj.sym("p")) as u64
}

/// The listing in the window (code at its start) with every test's probes installed.
fn program() -> &'static (u64, testkit::Object) {
    static P: OnceLock<(u64, testkit::Object)> = OnceLock::new();
    P.get_or_init(|| {
        let obj = testkit::assemble(LISTING).expect("assemble");
        let code = &obj.text[obj.sym("p")..obj.sym("z")];
        let w = testkit::window();
        let _g = testkit::lock();
        // SAFETY: the window is ours while the testkit lock is held; nothing else in this
        // binary writes its code region.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let off = |n: &str| w.code + (obj.sym(n) - obj.sym("p")) as u64;
        let spec = format!(
            "{:#x}:rcx:8:8:ret=2;{:#x}:hits=2;{:#x};{:#x};{:#x}:hits=50;{:#x}:ret=2;{:#x};{:#x}",
            off("a1"),
            off("a2"),
            off("b1"),
            off("b3"),
            off("c0"),
            off("d5"),
            off("e0"),
            off("f1"),
        );
        assert!(
            probe::install(probe::parse(&spec).unwrap()),
            "probes decided before this binary's first test"
        );
        (w.code, obj)
    })
}

/// Run from label `from` to label `to` in a fresh emulator.
fn run(from: &str, to: &str, setup: impl FnOnce(&mut CpuState)) -> (CpuState, Exit) {
    let mut emu = Emulator::with_config(Mode::Jit, Config::default());
    emu.add_exit(at(to));
    let mut cpu = CpuState::new();
    cpu.rip = at(from);
    cpu.gpr[4] = testkit::window().data + 0x8000;
    setup(&mut cpu);
    // SAFETY: code and stack live in the window.
    let exit = unsafe { emu.run(&mut cpu) };
    (cpu, exit)
}

/// The hits logged for `pc` since the last call (other probes' hits are dropped).
fn hits(pc: u64) -> Vec<String> {
    let pre = format!("probe {pc:#x} hit");
    probe::take_captured()
        .into_iter()
        .filter(|s| s.contains(&pre))
        .collect()
}

fn rflags(hit: &str) -> u64 {
    let v = hit.split(" rflags=0x").nth(1).expect("rflags logged");
    let v = v.split_whitespace().next().unwrap();
    u64::from_str_radix(v, 16).unwrap()
}

#[test]
fn a_probe_logs_the_state_at_its_instruction() {
    program();
    let _g = testkit::lock();
    let w = testkit::window();
    // SAFETY: the window is ours while the testkit lock is held.
    unsafe {
        for k in 0..0x100u64 {
            *((w.data + 0x8000 + k) as *mut u8) = k as u8;
        }
    }
    probe::take_captured();
    // the loop body at _a2 runs 3 times, logged twice
    let (cpu, exit) = run("a0", "a9", |c| c.gpr[8] = 3);
    assert_eq!(exit, Exit::Boundary(at("a9")));
    // the probed program's own results are unchanged
    assert_eq!(cpu.gpr[0], 0x1235);
    assert_eq!(cpu.gpr[2], 3 * (w.data + 0x8040));
    let log = probe::take_captured();
    assert_eq!(log.len(), 3, "{log:#?}");
    let first = &log[0];
    assert!(
        first.contains(&format!("probe {:#x} hit 1/64", at("a1"))),
        "{first}"
    );
    assert!(first.contains(" rax=0x1234 "), "{first}");
    assert!(
        first.contains(&format!(" rcx={:#x} ", w.data + 0x8040)),
        "{first}"
    );
    // rcx - 8 .. rcx + 8: bytes 0x38..0x47 of the data window
    assert!(
        first.contains(" 38 39 3a 3b 3c 3d 3e 3f 40 41 42 43 44 45 46 47"),
        "{first}"
    );
    assert!(
        log[1].contains("hit 1/2") && log[2].contains("hit 2/2"),
        "{log:#?}"
    );
    assert!(
        log[1].contains(" r8=0x3 ") && log[2].contains(" r8=0x2 "),
        "{log:#?}"
    );
}

/// A probe on a Jcc right after its flag producer: the producer's flags reach
/// both the log and the branch, though the probe's helper call sits between them.
#[test]
fn a_probed_jcc_sees_its_producers_flags() {
    program();
    let _g = testkit::lock();
    probe::take_captured();
    // entered with ZF clear: `sub` sets it, so the jnz at _b1 falls through
    let (cpu, exit) = run("b0", "b9", |c| c.set_rflags(0x202));
    assert_eq!(exit, Exit::Boundary(at("b9")));
    let b1 = hits(at("b1"));
    assert_eq!(b1.len(), 1, "{b1:#?}");
    assert_ne!(rflags(&b1[0]) & fl::ZF, 0, "ZF at _b1: {}", b1[0]);
    assert_eq!(
        (cpu.gpr[3], cpu.gpr[6]),
        (7, 0),
        "jnz at _b1 or _b3 went the wrong way"
    );
    // entered with ZF set: `sub` clears it, so the jnz at _b3 is taken
    let (cpu, exit) = run("b2", "b9", |c| c.set_rflags(0x246));
    assert_eq!(exit, Exit::Boundary(at("b9")));
    let b3 = hits(at("b3"));
    assert_eq!(b3.len(), 1, "{b3:#?}");
    assert_eq!(rflags(&b3[0]) & fl::ZF, 0, "ZF at _b3: {}", b3[0]);
    assert_eq!(cpu.gpr[6], 0, "jnz at _b3 fell through");
}

/// Two threads on one translator through one probe: its hit limit holds across them, each hit
/// numbered once.
#[test]
fn the_hit_limit_holds_across_threads() {
    program();
    let _g = testkit::lock();
    probe::take_captured();
    let shared = SharedJit::new(Config::default());
    let (from, to) = (at("c0"), at("c9"));
    let data = testkit::window().data;
    let hs: Vec<_> = (0..2u64)
        .map(|k| {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut emu = Emulator::with_shared(shared);
                emu.add_exit(to);
                let mut cpu = CpuState::new();
                cpu.rip = from;
                cpu.gpr[4] = data + 0x4000 * (k + 1);
                cpu.gpr[1] = 200;
                // SAFETY: code and stack live in the window.
                let exit = unsafe { emu.run(&mut cpu) };
                (exit, cpu.gpr[1])
            })
        })
        .collect();
    for h in hs {
        assert_eq!(h.join().expect("thread"), (Exit::Boundary(to), 0));
    }
    let log = hits(from);
    assert_eq!(log.len(), 50, "{log:#?}");
    for n in 1..=50 {
        let tag = format!("hit {n}/50 ");
        assert_eq!(
            log.iter().filter(|s| s.contains(&tag)).count(),
            1,
            "{tag}: {log:#?}"
        );
    }
}

/// The return-address scan on a known frame: `call _d1` then `call *(%rsi)` (FF /2 with a
/// register-indirect operand) into the probed _d5.
#[test]
fn the_stack_scan_finds_the_frames_return_addresses() {
    program();
    let _g = testkit::lock();
    let cell = testkit::window().data + 0x100;
    // SAFETY: the data window is ours while the testkit lock is held.
    unsafe { *(cell as *mut u64) = at("d5") };
    probe::take_captured();
    let (_, exit) = run("d0", "d9", |c| c.gpr[6] = cell);
    assert_eq!(exit, Exit::Boundary(at("d9")));
    let log = hits(at("d5"));
    assert_eq!(log.len(), 1, "{log:#?}");
    let after_d0 = at("d0") + 5;
    let want = format!(" ret: {:#x}@sp+0x0 {after_d0:#x}@sp+0x8\n", at("d2"));
    assert!(log[0].contains(&want), "want{want}in {}", log[0]);
}

/// Under the trap flag the stepped instruction runs once and the probe stays silent (a single
/// step's helper slot is the instruction's own).
#[test]
fn a_single_step_runs_the_probed_instruction_once() {
    program();
    let _g = testkit::lock();
    probe::take_captured();
    let (cpu, exit) = run("e0", "e9", |c| {
        c.gpr[0] = 41;
        c.set_rflags(0x202 | fl::TF);
    });
    assert_eq!(exit, Exit::Fault(Fault::SingleStep));
    assert_eq!((cpu.rip, cpu.gpr[0]), (at("e1"), 42));
    assert!(hits(at("e0")).is_empty());
}

/// A probe at a function entry: the caller's flags reach the log, though x64 code
/// takes them as dead across the call.
#[test]
fn a_probe_at_a_callee_logs_the_callers_flags() {
    program();
    let _g = testkit::lock();
    probe::take_captured();
    let (_, exit) = run("f0", "f9", |c| c.set_rflags(0x202));
    assert_eq!(exit, Exit::Boundary(at("f9")));
    let f1 = hits(at("f1"));
    assert_eq!(f1.len(), 1, "{f1:#?}");
    assert_ne!(rflags(&f1[0]) & fl::ZF, 0, "ZF at _f1: {}", f1[0]);
}
