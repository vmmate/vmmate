//! STAGE-MISS (jit/stage.rs): a miss is translated outside the translation
//! lock in a staging translator and published through the persistent cache's load path. The
//! staged blocks run with the results a translation gives; a block whose bytes change between
//! the staging and the publish is refused and translated again from the new bytes; threads
//! that stage the same blocks while another drops them always run current code; with the
//! switch off nothing is staged. Its own test binary: the cache is process-wide.

#[path = "xt1/common.rs"]
mod common;

use common::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use vmmate_x86::jit::{Config, JitThread, PUBLISH_HOOK, SharedJit, stage};
use vmmate_x86::{CpuState, Emulator, Exit, Mode};

const G: usize = 8;

fn staged_emulator(base: u64, cfg: Config, mode: u8) -> Emulator {
    let mut e = Emulator::with_config(Mode::Jit, cfg);
    e.add_exit(base + EXIT as u64);
    e.set_stage_miss(mode, true);
    e
}

fn counts() -> [u64; 9] {
    stage::test_counts()
}

#[test]
fn staged_misses_run_with_their_results() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    let base = image(0x5eed_0401, &corpus(64, G), &[], 0);
    let mut emu = staged_emulator(base, Config::default(), stage::CANON);
    for h in (0..64).step_by(G) {
        assert_eq!(
            call(&mut emu, base, head_rva(h), 1),
            expect(h, G),
            "chain {h}"
        );
        assert_eq!(
            call(&mut emu, base, head_rva(h), 0),
            expect(h, G) - (G as u64 - 1),
            "chain {h}, ecx 0"
        );
    }
    let c = counts();
    assert!(c[stage::PUBLISHED] >= 64, "{}", stage::summary());
    assert_eq!(
        compiled(&emu),
        c[stage::NOREC] + c[stage::REFUSED],
        "a block compiled under the lock that was staged: {}",
        stage::summary()
    );
}

#[test]
fn the_live_config_stages_the_blocks_it_can_record() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    let base = image(0x5eed_0402, &corpus(64, G), &[], 0);
    let cfg = Config {
        statemap: true,
        flags2: true,
        ..Config::default()
    };
    let mut emu = staged_emulator(base, cfg, stage::LIVE);
    for h in (0..64).step_by(G) {
        assert_eq!(
            call(&mut emu, base, head_rva(h), 1),
            expect(h, G),
            "chain {h}"
        );
    }
    let c = counts();
    assert!(
        c[stage::PUBLISHED] + c[stage::NOREC] > 0,
        "nothing staged: {}",
        stage::summary()
    );
    assert_eq!(compiled(&emu), c[stage::NOREC] + c[stage::REFUSED]);
}

#[test]
fn off_stages_nothing() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    let base = image(0x5eed_0403, &corpus(16, G), &[], 0);
    let mut emu = staged_emulator(base, Config::default(), stage::OFF);
    for h in (0..16).step_by(G) {
        assert_eq!(call(&mut emu, base, head_rva(h), 1), expect(h, G));
    }
    // (under VMMATE_X86_LEVERS_FORCE's stage_jit, STAGE-JIT's misses are taken and counted as
    // no record for image code; still none is staged or published)
    if std::env::var("VMMATE_X86_LEVERS_FORCE")
        .is_ok_and(|v| v.split(',').any(|l| l.trim() == "stage_jit"))
    {
        let c = counts();
        assert_eq!((c[stage::STAGED], c[stage::PUBLISHED]), (0, 0), "{c:?}");
        return;
    }
    assert_eq!(counts(), [0; 9]);
}

/// The leaf's address, and whether its first publish has rewritten it.
static LEAF: AtomicU64 = AtomicU64::new(0);
static REWRITTEN: AtomicBool = AtomicBool::new(false);

/// At the leaf's first publish (under the lock, after it was staged from mov eax, 7): its
/// bytes become mov eax, 9.
extern "C" fn rewrite(rip: u64) {
    if rip == LEAF.load(Ordering::SeqCst) && !REWRITTEN.swap(true, Ordering::SeqCst) {
        write_code(rip, &[0xb8, 9, 0, 0, 0, 0xc3]);
    }
}

#[test]
fn bytes_written_between_stage_and_publish_are_translated_again() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    // f: call leaf; ret (the leaf in a page of its own)
    let leaf = TEXT + 0x8000;
    let rel = (leaf as i64 - (TEXT as i64 + 5)) as i32;
    let mut f = vec![0xe8];
    f.extend(rel.to_le_bytes());
    f.push(0xc3);
    let funs = [
        Fun {
            rva: TEXT,
            code: f,
            unwind: Unwind::Primary,
        },
        Fun {
            rva: leaf,
            code: vec![0xb8, 7, 0, 0, 0, 0xc3],
            unwind: Unwind::Primary,
        },
    ];
    let base = image(0x5eed_0404, &funs, &[], 0);
    let mut emu = staged_emulator(base, Config::default(), stage::CANON);
    LEAF.store(base + leaf as u64, Ordering::SeqCst);
    REWRITTEN.store(false, Ordering::SeqCst);
    PUBLISH_HOOK.store(rewrite as extern "C" fn(u64) as usize, Ordering::SeqCst);
    let r = call(&mut emu, base, TEXT, 0);
    PUBLISH_HOOK.store(0, Ordering::SeqCst);
    assert!(
        REWRITTEN.load(Ordering::SeqCst),
        "the leaf was never published"
    );
    assert_eq!(
        r,
        9,
        "the staged leaf ran its old bytes: {}",
        stage::summary()
    );
    assert!(counts()[stage::REFUSED] >= 1, "{}", stage::summary());
}

/// Run chain `h` on a thread of `shared`: its eax.
fn run_chain(th: &mut JitThread, base: u64, h: usize, stack: &mut [u64]) -> u64 {
    let sp = stack.len() - 8;
    stack[sp] = base + EXIT as u64;
    let mut cpu = Box::new(CpuState::new());
    cpu.rip = base + head_rva(h) as u64;
    cpu.gpr[1] = 1;
    cpu.gpr[4] = &stack[sp] as *const u64 as u64;
    // SAFETY: code and stack are ours.
    let e = unsafe { th.run(&mut cpu) };
    assert_eq!(e, Exit::Boundary(base + EXIT as u64));
    cpu.gpr[0] & 0xffff_ffff
}

#[test]
fn threads_staging_while_blocks_are_dropped_run_current_code() {
    let _s = serial();
    setup("1");
    fresh(false, false);
    stage::test_reset();
    let n = 128;
    let base = image(0x5eed_0405, &corpus(n, G), &[], 0);
    let shared = SharedJit::new(Config::default());
    {
        let mut j = shared.lock();
        j.add_exit(base + EXIT as u64);
        j.set_stage_miss(stage::CANON);
        j.set_stage_always(true);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        for t in 0..4 {
            let shared = shared.clone();
            sc.spawn(move || {
                let mut th = JitThread::new(shared);
                let mut stack = vec![0u64; 1024];
                for round in 0..200 {
                    let h = ((round * 5 + t * 3) % (n / G)) * G;
                    assert_eq!(
                        run_chain(&mut th, base, h, &mut stack),
                        expect(h, G),
                        "thread {t} round {round} chain {h}"
                    );
                }
            });
        }
        let shared = shared.clone();
        let stop = &stop;
        sc.spawn(move || {
            let mut k = 0u64;
            while !stop.load(Ordering::Relaxed) && k < 400 {
                let at = base + TEXT as u64 + (k * 0x400) % (n as u64 * SLOT as u64);
                shared.lock().invalidate(at, 0x400);
                k += 1;
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        });
    });
    stop.store(true, Ordering::Relaxed);
    let c = counts();
    assert!(c[stage::PUBLISHED] > 0, "{}", stage::summary());
    eprintln!("stage stress: {}", stage::summary());
}
