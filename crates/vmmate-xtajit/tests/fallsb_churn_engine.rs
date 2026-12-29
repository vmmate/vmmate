//! FALLSB on JIT-written code that is rewritten in a loop, under the
//! engine's own configuration (x64_config). HotSpot-shaped functions (deopt checks to far
//! stubs, if-then skips, an if/else diamond, a small loop) are written into anonymous read-write
//! pages: a driver page, page A (functions never rewritten), page B (half its functions
//! rewritten in place with new constants every round, as a JIT's code cache reuses freed space
//! and patches live code), then the deopt stubs. FALLSB_CHURN stands superblocks down on B and
//! keeps them on A; the cache-fill signal stands them down on JIT pages and keeps them on image
//! pages; every arm computes what FALLSB off computes; host bytes with FALLSB on stay within
//! 15 % of FALLSB off. Its own test binary: smc, the fault handler and the counters are
//! process-wide.

use std::sync::Arc;
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use vmmate_x86::jit::{
    self, Config, JitThread, SharedJit, fallsb_quiet_now, fault, set_fallsb_fill_min, smc, stage,
    test_block_code,
};
use vmmate_x86::testkit;
use vmmate_x86::{CpuState, Exit};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    smc::enable();
    fault::install_guest_faults();
    stage::test_reset();
    stage::JIT_HOOK.store(0, SeqCst);
    g
}

/// The engine's configuration with FALLSB and FALLSB_CHURN as given, without tier 2's profile
/// budget: that counts wall time process-wide, so arms run later in the binary would tier up
/// less than earlier ones.
fn engine(fallsb: bool, churn: bool) -> Config {
    let cfg = vmmate_xtajit::x64_config();
    assert!(
        !cfg.fallsb && cfg.fallsb_churn && cfg.stage_jit && cfg.jitapp && cfg.nzcv_into_jcc,
        "the engine's defaults: {cfg:?}"
    );
    Config {
        fallsb,
        fallsb_churn: churn,
        tier2_budget: 0,
        ..cfg
    }
}

/// Functions in the workload: the first half in page A, the rest in page B.
const FUNCS: usize = 32;
/// Rounds after the first.
const ROUNDS: usize = 12;
/// The host page (16 KiB on Apple silicon; the layout's alignment).
const PAGE: usize = 0x4000;

/// One function's constant N (each a 32-bit immediate, so a rewrite keeps the layout).
fn k(seed: u64, i: usize, n: u64) -> u32 {
    let mut x = seed ^ (i as u64) << 20 ^ n << 40;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    0x1000 + (x as u32 & 0x0fff_ffff)
}

/// The workload's source: the driver at _p (each function called with two arguments, the exit
/// at _x), page A's functions, page B's (f<i>, .p2align 9), then their deopt stubs.
/// seeds[i]: function i's constants.
fn source(seeds: &[u64]) -> String {
    let mut s = String::from(".globl _p\n_p:\n");
    for i in 0..FUNCS {
        for v in [3 + i, 0x101 + 7 * i] {
            s += &format!("mov \x24{v},%ecx\ncall f{i}\n");
        }
    }
    s += ".globl _x\n_x:\nnop\n";
    for (i, &seed) in seeds.iter().enumerate() {
        if i % (FUNCS / 2) == 0 {
            s += ".p2align 14\n";
        }
        let c = |n| k(seed, i, n);
        s += &format!(
            ".p2align 9\n.globl f{i}\nf{i}:\n\
             mov %ecx,%eax\n\
             cmp \x24{},%ecx\nje Ld{i}a\n\
             add \x24{},%eax\n\
             test \x241,%al\njz 1f\n\
             lea 3(%rax),%eax\nxor \x24{},%eax\n\
             1: cmp \x24{},%eax\nje Ld{i}b\n\
             mov \x245,%edx\n\
             2: add %edx,%eax\nrol \x243,%eax\ndec %edx\njg 2b\n\
             test \x242,%al\njnz 3f\nsub \x24{},%eax\njmp 4f\n\
             3: add \x24{},%eax\n\
             4: cmp \x24{},%ecx\nje Ld{i}c\n\
             imul \x2413,%eax,%eax\n\
             test \x244,%al\njz 5f\nor \x240x10,%eax\n\
             5: add %eax,(%rbx)\n\
             ret\n",
            c(1),
            c(2),
            c(3),
            c(4),
            c(5),
            c(6),
            c(7),
        );
    }
    s += ".p2align 14\n";
    for i in 0..FUNCS {
        for l in ["a", "b", "c"] {
            s += &format!("Ld{i}{l}: mov \x24-1,%eax\nret\n");
        }
    }
    s += ".globl _e\n_e:\n";
    s
}

/// The workload's bytes for SEEDS and its symbols' offsets: (bytes, f<i> offsets, _x).
fn assemble(seeds: &[u64]) -> (Vec<u8>, Vec<usize>, usize) {
    let o = testkit::assemble(&source(seeds)).expect("assemble");
    let p = o.sym("p");
    assert_eq!(p % PAGE, 0, "the driver starts a page");
    let code = o.text[p..o.sym("e")].to_vec();
    let fs: Vec<usize> = (0..FUNCS).map(|i| o.sym(&format!("f{i}")) - p).collect();
    assert_eq!(
        fs[0] / PAGE + 1,
        fs[FUNCS / 2] / PAGE,
        "page A, then page B"
    );
    assert_eq!(fs[FUNCS / 2 - 1] / PAGE, fs[0] / PAGE);
    assert_eq!(fs[FUNCS - 1] / PAGE, fs[FUNCS / 2] / PAGE);
    (code, fs, o.sym("x") - p)
}

/// A fresh anonymous read-write mapping of LEN bytes (code a JIT writes), page aligned.
fn map(len: usize) -> u64 {
    // SAFETY: a fresh anonymous mapping of our own.
    let m = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(m, libc::MAP_FAILED);
    m as u64
}

fn put(at: u64, code: &[u8]) {
    for (i, &b) in code.iter().enumerate() {
        // SAFETY: inside a mapping of ours; a write-protected page faults to the smc handler,
        // which makes it writable again.
        unsafe { std::ptr::write_volatile((at + i as u64) as *mut u8, b) };
    }
}

/// How to start a fresh cache generation before the last round.
#[derive(Clone, Copy, Debug)]
enum Reset {
    Replace,
    Flush,
}

/// How an arm runs.
#[derive(Clone, Copy)]
struct Arm {
    cfg: Config,
    /// its pages count as a mapped PE image
    image: bool,
    /// every miss staged (STAGE-JIT's translators, outside the lock)
    staged: bool,
    /// [set_fallsb_fill_min] (None: the default)
    fill_min: Option<u64>,
    /// drop page A before the last round so it translates again under the live fill verdict
    retranslate_a: bool,
    /// replace or flush the cache before the last round (skipping that round's rewrites)
    reset_last: Option<Reset>,
}

/// What one arm translated.
#[derive(Debug, Default, Clone)]
struct Measure {
    /// Translations made, guest instructions and host bytes translated (every round).
    compiled: u64,
    guest_insts: u64,
    host_bytes: u64,
    /// The cache's bytes used at the end, and the average growth per rewrite round.
    cache_used: u64,
    per_round: u64,
    /// Live translations at the end: host bytes, guest bytes covered (with repeats) and once.
    live_host: u64,
    live_guest: u64,
    unique_guest: u64,
    /// Live host bytes by entry kind: a function's entry, an address another live translation
    /// holds past its entry (a mid entry), the rest (labels no one holds, stubs, the driver).
    by_kind: [u64; 3],
    /// Live host bytes in page A and in page B.
    by_page: [u64; 2],
    /// FALLSB counters over the run: superblocks, side exits, guest instructions in them,
    /// churn stand-downs; and superblocks made in the last round.
    fallsb: [u64; 4],
    last_round_sb: u64,
    /// Whether a superblock may form at the end in page A and in page B, and right before
    /// `reset_last` when set.
    quiet: [bool; 2],
    pre_reset_quiet: Option<[bool; 2]>,
    /// What the driver added up (the arms must agree).
    sum: u32,
}

fn fallsb_counts() -> [u64; 4] {
    [
        jit::FALLSB_BLOCKS.load(Relaxed),
        jit::FALLSB_EXITS.load(Relaxed),
        jit::FALLSB_INSTS.load(Relaxed),
        jit::FALLSB_CHURN.load(Relaxed),
    ]
}

/// Run the workload as ARM says: the first round, then ROUNDS rounds that each rewrite half of
/// page B's functions first.
fn workload(arm: Arm) -> Measure {
    let mut seeds: Vec<u64> = (0..FUNCS as u64).collect();
    let (code, fs, x) = assemble(&seeds);
    let m = map(code.len().next_multiple_of(PAGE));
    if arm.image {
        jit::test_image(m, code.len() as u64);
    }
    put(m, &code);
    let data = map(PAGE);
    let s: Arc<SharedJit> = SharedJit::new(arm.cfg);
    {
        let mut j = s.lock();
        j.add_exit(m + x as u64);
        j.set_stage_always(arm.staged);
        if let Some(n) = arm.fill_min {
            set_fallsb_fill_min(&mut j, n);
        }
    }
    let f0 = fallsb_counts();
    let mut th = JitThread::new(s.clone());
    let mut stack = vec![0u64; 4096];
    let mut run = |th: &mut JitThread| {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = m;
        cpu.gpr[3] = data;
        cpu.gpr[4] = &mut stack[4000] as *mut u64 as u64;
        // SAFETY: code, data and stack are ours; guest faults are caught.
        let e = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut *cpu);
        assert_eq!(e, Exit::Boundary(m + x as u64));
    };
    run(&mut th);
    let used0 = s.lock().stats().cache_used;
    let mut sb = 0;
    let mut pre_reset_quiet = None;
    for r in 0..ROUNDS {
        if let Some(reset) = arm.reset_last
            && r + 1 == ROUNDS
        {
            let mut j = s.lock();
            pre_reset_quiet = Some([
                fallsb_quiet_now(&mut j, m + fs[0] as u64),
                fallsb_quiet_now(&mut j, m + fs[FUNCS / 2] as u64),
            ]);
            match reset {
                Reset::Replace => jit::replace_cache_now(&mut j),
                Reset::Flush => j.flush(),
            }
        } else {
            let rewritten: Vec<usize> = (FUNCS / 2..FUNCS).filter(|i| (i + r) % 2 == 0).collect();
            for &i in &rewritten {
                seeds[i] = seeds[i].wrapping_add(0x9e37_79b9) ^ r as u64;
            }
            let (fresh, _, _) = assemble(&seeds);
            for &i in &rewritten {
                let end = fs.get(i + 1).copied().unwrap_or(fs[i] + 0x200);
                put(m + fs[i] as u64, &fresh[fs[i]..end]);
            }
            if arm.retranslate_a && r + 1 == ROUNDS {
                assert!(
                    s.lock().invalidate(m + fs[0] as u64, PAGE as u64),
                    "page A had no translations to drop"
                );
            }
        }
        sb = jit::FALLSB_BLOCKS.load(Relaxed);
        run(&mut th);
    }
    let mut j = s.lock();
    let st = j.stats();
    let blocks = test_block_code(&j);
    let quiet = [
        fallsb_quiet_now(&mut j, m + fs[0] as u64),
        fallsb_quiet_now(&mut j, m + fs[FUNCS / 2] as u64),
    ];
    drop(j);
    let entries: std::collections::HashSet<u64> = fs.iter().map(|&f| m + f as u64).collect();
    let (a, b) = (m + fs[0] as u64, m + fs[FUNCS / 2] as u64);
    let f1 = fallsb_counts();
    let mut me = Measure {
        compiled: st.compiled,
        guest_insts: st.guest_insts,
        host_bytes: st.host_bytes,
        cache_used: st.cache_used,
        per_round: st.cache_used.saturating_sub(used0) / ROUNDS as u64,
        fallsb: std::array::from_fn(|n| f1[n] - f0[n]),
        last_round_sb: jit::FALLSB_BLOCKS.load(Relaxed) - sb,
        quiet,
        pre_reset_quiet,
        // SAFETY: our data mapping.
        sum: unsafe { std::ptr::read_volatile(data as *const u32) },
        ..Measure::default()
    };
    let mut covered = std::collections::BTreeSet::new();
    for &(rip, end, ref w) in &blocks {
        let host = 4 * w.len() as u64;
        me.live_host += host;
        me.live_guest += end.saturating_sub(rip);
        covered.extend(rip..end);
        let kind = if entries.contains(&rip) {
            0
        } else if blocks
            .iter()
            .any(|&(r2, e2, _)| r2 != rip && (r2..e2).contains(&rip))
        {
            1
        } else {
            2
        };
        me.by_kind[kind] += host;
        if (a..a + PAGE as u64).contains(&rip) {
            me.by_page[0] += host;
        } else if (b..b + PAGE as u64).contains(&rip) {
            me.by_page[1] += host;
        }
    }
    me.unique_guest = covered.len() as u64;
    drop((th, s));
    me
}

fn show(what: &str, me: &Measure) {
    eprintln!(
        "{what}: compiled {} guest_insts {} host_bytes {} ({:.1} B/inst) cache_used {} \
         per_round {} live_host {} live_guest {} unique_guest {} dup {:.2} \
         by_kind entry/mid/other {:?} by_page A/B {:?} fallsb blocks/exits/insts/churn {:?} \
         last_round_sb {} quiet A/B {:?}",
        me.compiled,
        me.guest_insts,
        me.host_bytes,
        me.host_bytes as f64 / me.guest_insts.max(1) as f64,
        me.cache_used,
        me.per_round,
        me.live_host,
        me.live_guest,
        me.unique_guest,
        me.live_guest as f64 / me.unique_guest.max(1) as f64,
        me.by_kind,
        me.by_page,
        me.fallsb,
        me.last_round_sb,
        me.quiet,
    );
}

fn arm(fallsb: bool, churn: bool) -> Arm {
    Arm {
        cfg: engine(fallsb, churn),
        image: false,
        staged: false,
        fill_min: None,
        retranslate_a: false,
        reset_last: None,
    }
}

/// The breakdown in docs/designs/x86-fallsb.md §7 (FALLSB off, on without FALLSB_CHURN, on with
/// it), and host bytes with FALLSB on within 15 % of off, every arm computing the same.
#[test]
fn fallsb_on_a_rewritten_jit_workload_stays_near_fallsb_off() {
    let _g = serial();
    let off = workload(arm(false, true));
    let raw = workload(arm(true, false));
    let on = workload(arm(true, true));
    show("fallsb=0", &off);
    show("fallsb=1 churn=0", &raw);
    show("fallsb=1 churn=1", &on);
    assert_eq!(
        raw.sum, off.sum,
        "FALLSB without FALLSB_CHURN computed another result"
    );
    assert_eq!(on.sum, off.sum, "FALLSB computed another result");
    assert!(
        raw.fallsb[0] > 0 && on.fallsb[0] > 0,
        "no superblock formed"
    );
    assert!(
        on.host_bytes * 100 <= off.host_bytes * 115,
        "host bytes translated: {} with FALLSB, {} without",
        on.host_bytes,
        off.host_bytes
    );
    assert!(
        on.per_round * 100 <= off.per_round * 115,
        "cache bytes per rewrite round: {} with FALLSB, {} without",
        on.per_round,
        off.per_round
    );
}

/// Page B, rewritten every round, stands FALLSB down (no superblock in the last round, its
/// page not quiet); page A, never rewritten, keeps it; staged misses follow the live verdict;
/// without FALLSB_CHURN page B keeps making superblocks.
#[test]
fn the_churn_heuristic_stands_fallsb_down_on_a_rewritten_page() {
    let _g = serial();
    let off = workload(arm(false, true));
    let raw = workload(arm(true, false));
    assert_eq!(raw.quiet, [true, true], "FALLSB_CHURN off decides nothing");
    assert!(
        raw.last_round_sb > 0,
        "page B made no superblock without the heuristic"
    );
    for staged in [false, true] {
        let m0 = stage::test_counts()[stage::MIRRORS];
        let p0 = stage::test_jit_counts()[stage::J_PUBLISHED];
        let on = workload(Arm {
            staged,
            ..arm(true, true)
        });
        show(&format!("staged={staged}"), &on);
        assert_eq!(on.sum, off.sum, "staged={staged}: another result");
        assert_eq!(on.quiet, [true, false], "staged={staged}: page verdicts");
        assert!(
            on.fallsb[3] > 0,
            "staged={staged}: no churn stand-down counted"
        );
        assert_eq!(
            on.last_round_sb, 0,
            "staged={staged}: a superblock formed on the rewritten page"
        );
        assert!(on.by_page[0] > 0 && on.fallsb[0] > 0);
        if staged {
            let mirrors = stage::test_counts()[stage::MIRRORS] - m0;
            let published = stage::test_jit_counts()[stage::J_PUBLISHED] - p0;
            assert!(
                mirrors > 0,
                "staged misses never mirrored: {}",
                stage::summary()
            );
            assert!(
                published > 0,
                "staged misses never published: {}",
                stage::summary()
            );
        }
    }
}

/// The cache-fill signal (translations made again after writes past a quarter of the cache;
/// its floor lowered to 0 here): JIT code stands down on page A too, image code keeps its
/// superblocks there; page B is rewritten often in both.
#[test]
fn the_fill_signal_stands_jit_code_down_and_keeps_image_code() {
    let _g = serial();
    let off = workload(arm(false, true));
    let jit = workload(Arm {
        fill_min: Some(0),
        retranslate_a: true,
        ..arm(true, true)
    });
    let image = workload(Arm {
        fill_min: Some(0),
        image: true,
        retranslate_a: true,
        ..arm(true, true)
    });
    show("fill jit", &jit);
    show("fill image", &image);
    assert_eq!(jit.sum, off.sum);
    assert_eq!(image.sum, off.sum);
    assert_eq!(jit.quiet, [false, false], "JIT code under a churning cache");
    assert_eq!(
        image.quiet,
        [true, false],
        "image code under a churning cache"
    );
    assert_eq!(
        jit.last_round_sb, 0,
        "JIT page A formed a superblock under a churning cache"
    );
    assert!(
        image.last_round_sb > 0,
        "image page A formed no superblock under a churning cache"
    );
}

/// A game-like steady loop (HL2DM-shaped: per-entity checks, an if-then, an if/else diamond,
/// a rarely taken check, the loop's back edge), its code never written.
const STEADY: &str = ".globl _p\n_p:\nmov \x24200,%ecx\n\
    1: mov (%rbx),%eax\ntest \x241,%cl\njz 2f\nadd \x243,%eax\n\
    2: cmp \x2450,%ecx\njb 3f\nimul \x245,%eax,%eax\njmp 4f\n\
    3: sub \x247,%eax\n\
    4: test %eax,%eax\njs 5f\nmov %eax,(%rbx)\n\
    5: dec %ecx\njnz 1b\n\
    .globl _x\n_x:\nnop\n.globl _e\n_e:\n";

/// Run STEADY at M (its exit at M + X) three times under CFG: the superblocks it made, its
/// translations (entry, guest end, host bytes) and each one's words translated again with the
/// address-dependent ones zeroed, and what it computed.
#[allow(
    clippy::type_complexity,
    reason = "one test's tuple, read field by field"
)]
fn steady(
    cfg: Config,
    m: u64,
    x: u64,
) -> (u64, Vec<(u64, u64, usize)>, Vec<Option<Vec<u32>>>, u32) {
    let data = map(PAGE);
    let s = SharedJit::new(cfg);
    s.lock().add_exit(m + x);
    let sb = jit::FALLSB_BLOCKS.load(Relaxed);
    let mut th = JitThread::new(s.clone());
    let mut stack = vec![0u64; 1024];
    for _ in 0..3 {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = m;
        cpu.gpr[3] = data;
        cpu.gpr[4] = &mut stack[1000] as *mut u64 as u64;
        // SAFETY: code, data and stack are ours; guest faults are caught.
        let e = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut *cpu);
        assert_eq!(e, Exit::Boundary(m + x));
    }
    let sb = jit::FALLSB_BLOCKS.load(Relaxed) - sb;
    let mut j = s.lock();
    let blocks: Vec<(u64, u64, usize)> = test_block_code(&j)
        .into_iter()
        .map(|(r, e, w)| (r, e, 4 * w.len()))
        .collect();
    let words = blocks
        .iter()
        .map(|&(r, _, _)| jit::test_translate_words(&mut j, r))
        .collect();
    drop(j);
    drop((th, s));
    // SAFETY: our data mapping.
    (sb, blocks, words, unsafe {
        std::ptr::read_volatile(data as *const u32)
    })
}

/// Stable code keeps its superblocks (HL2DM 78.6 vs 46.1 FPS with FALLSB on one run):
/// on an image page, FALLSB_CHURN changes nothing, superblock count, translations and host words
/// alike; on a JIT page that is never rewritten,
/// superblocks still form; and a JIT page rewritten every round stands down (B in the workload).
#[test]
fn stable_code_keeps_its_superblocks_and_a_rewritten_jit_page_stands_down() {
    let _g = serial();
    let o = testkit::assemble(STEADY).expect("assemble");
    let p = o.sym("p");
    let code = o.text[p..o.sym("e")].to_vec();
    let x = (o.sym("x") - p) as u64;
    let image = map(PAGE);
    put(image, &code);
    jit::test_image(image, code.len() as u64);
    let off = steady(engine(true, false), image, x);
    let on = steady(engine(true, true), image, x);
    assert!(off.0 > 0, "no superblock on the image page");
    assert!(
        off.2.iter().any(Option::is_some),
        "nothing translated again"
    );
    assert_eq!(on.0, off.0, "superblocks on the image page");
    assert_eq!(on.1, off.1, "translations on the image page");
    assert_eq!(on.2, off.2, "host words on the image page");
    assert_eq!(on.3, off.3);
    let plain = steady(engine(false, true), image, x);
    assert_eq!(on.3, plain.3, "another result than FALLSB off");
    let anon = map(PAGE);
    put(anon, &code);
    let jit_on = steady(engine(true, true), anon, x);
    assert!(
        jit_on.0 > 0,
        "no superblock on a JIT page that is never written"
    );
    assert_eq!(jit_on.3, plain.3);
    let rewritten = workload(arm(true, true));
    assert_eq!(rewritten.quiet, [true, false], "page verdicts");
    assert_eq!(
        rewritten.last_round_sb, 0,
        "a superblock on the rewritten JIT page"
    );
}

/// Once the cache-fill signal has tripped, replacing or flushing the cache
/// carries the fill verdict into the new generation while its fresh used bytes stay under
/// `4 * fill_min`: non-image
/// (JIT) code forms no new superblocks after the reset (under the lock or staged), while image
/// code still forms them.
#[test]
fn the_fill_latch_survives_cache_replacement_and_flush() {
    let _g = serial();
    // 64 KiB floor: 11 rewrite rounds retranslate ~198 KiB (trips fill), while one fresh round
    // in the new cache uses ~50 KiB (< 4 * 64 KiB = 256 KiB, so the latch stays held).
    let fill_min = 64 << 10;
    for reset in [Reset::Replace, Reset::Flush] {
        let off = workload(Arm {
            reset_last: Some(reset),
            ..arm(false, true)
        });
        let jit = workload(Arm {
            fill_min: Some(fill_min),
            reset_last: Some(reset),
            ..arm(true, true)
        });
        let jit_staged = workload(Arm {
            fill_min: Some(fill_min),
            staged: true,
            reset_last: Some(reset),
            ..arm(true, true)
        });
        let image = workload(Arm {
            fill_min: Some(fill_min),
            image: true,
            reset_last: Some(reset),
            ..arm(true, true)
        });
        show(&format!("latch {reset:?} jit"), &jit);
        show(&format!("latch {reset:?} jit staged"), &jit_staged);
        show(&format!("latch {reset:?} image"), &image);
        assert_eq!(jit.sum, off.sum, "{reset:?}: jit computed another result");
        assert_eq!(
            jit_staged.sum, off.sum,
            "{reset:?}: staged jit computed another result"
        );
        assert_eq!(
            image.sum, off.sum,
            "{reset:?}: image computed another result"
        );
        assert_eq!(
            jit.pre_reset_quiet,
            Some([false, false]),
            "{reset:?}: fill had not tripped before reset"
        );
        assert!(
            jit.cache_used < 4 * fill_min,
            "{reset:?}: new cache {} already reached latch threshold {}",
            jit.cache_used,
            4 * fill_min
        );
        assert_eq!(
            jit.quiet,
            [false, false],
            "{reset:?}: JIT fill latch dropped after reset"
        );
        assert_eq!(
            jit.last_round_sb, 0,
            "{reset:?}: non-image code formed superblocks after reset"
        );
        assert_eq!(
            jit_staged.quiet,
            [false, false],
            "{reset:?}: staged JIT fill latch dropped after reset"
        );
        assert_eq!(
            jit_staged.last_round_sb, 0,
            "{reset:?}: staged non-image code formed superblocks after reset"
        );
        assert_eq!(
            image.quiet,
            [true, false],
            "{reset:?}: image code verdicts after reset"
        );
        assert!(
            image.last_round_sb > 0,
            "{reset:?}: image code formed no superblocks after reset"
        );
    }
}

/// RCFALLSB2 regression — when `4 * fill_min` is smaller than the retired
/// cache's live set (DBeaver: 16 MiB carry window inside a 48-61 MiB post-replacement
/// retranslation wave), retranslating the retired live set must not clear the fill latch.
///
/// Fails on 7d58c39a62: `fallsb_fill_check` drops `carried` as soon as `cache.used >= 4 * fill_min`
/// (24 KiB here), mid-way through retranslating the ~45 KiB retired live set (those drops come
/// from replacement/flush, not `smc_dropped`, so `again` stays 0). The remaining functions on
/// quiet page A then form superblocks (`last_round_sb > 0`) and `fallsb_quiet_now(page A)` turns
/// true.
#[test]
fn the_fill_latch_holds_through_the_live_set_retranslation() {
    let _g = serial();
    // 4 * 6 KiB = 24 KiB: smaller than one ~45 KiB round of retranslating the retired live set.
    let fill_min = 6 << 10;
    for reset in [Reset::Replace, Reset::Flush] {
        let off = workload(Arm {
            reset_last: Some(reset),
            ..arm(false, true)
        });
        let jit = workload(Arm {
            fill_min: Some(fill_min),
            reset_last: Some(reset),
            ..arm(true, true)
        });
        let jit_staged = workload(Arm {
            fill_min: Some(fill_min),
            staged: true,
            reset_last: Some(reset),
            ..arm(true, true)
        });
        show(&format!("retranslate {reset:?} jit"), &jit);
        show(&format!("retranslate {reset:?} jit staged"), &jit_staged);
        assert_eq!(jit.sum, off.sum, "{reset:?}: jit computed another result");
        assert_eq!(
            jit_staged.sum, off.sum,
            "{reset:?}: staged jit computed another result"
        );
        assert_eq!(
            jit.pre_reset_quiet,
            Some([false, false]),
            "{reset:?}: fill had not tripped before reset"
        );
        assert_eq!(
            jit_staged.pre_reset_quiet,
            Some([false, false]),
            "{reset:?}: staged fill had not tripped before reset"
        );
        assert!(
            jit.cache_used >= 4 * fill_min,
            "{reset:?}: retranslation round used {} < old threshold {} (must exceed 4 * fill_min)",
            jit.cache_used,
            4 * fill_min
        );
        assert_eq!(
            jit.last_round_sb, 0,
            "{reset:?}: non-image code formed superblocks during live-set retranslation"
        );
        assert_eq!(
            jit.quiet,
            [false, false],
            "{reset:?}: fill latch dropped during live-set retranslation (page A quiet)"
        );
        assert!(
            jit_staged.cache_used >= 4 * fill_min,
            "{reset:?}: staged retranslation round used {} < old threshold {}",
            jit_staged.cache_used,
            4 * fill_min
        );
        assert_eq!(
            jit_staged.last_round_sb, 0,
            "{reset:?}: staged non-image code formed superblocks during live-set retranslation"
        );
        assert_eq!(
            jit_staged.quiet,
            [false, false],
            "{reset:?}: staged fill latch dropped during live-set retranslation"
        );
    }
}

/// No "never again" — (1) replacing or flushing a cache that was NOT tripped
/// leaves JIT code unlatched so it still forms superblocks; (2) a tripped cache followed by a new
/// cache with no further rewrites clears the latch once genuinely new code pushes `cache.used`
/// past `prev_live + 4 * fill_min`, and JIT code (both under the lock and staged) forms
/// superblocks again.
#[test]
fn the_fill_latch_never_blocks_clean_caches_and_clears_after_threshold() {
    let _g = serial();
    // Part 1: untripped cache replaced or flushed -> JIT code still forms superblocks.
    let o = testkit::assemble(STEADY).expect("assemble");
    let p = o.sym("p");
    let code = o.text[p..o.sym("e")].to_vec();
    let x = (o.sym("x") - p) as u64;
    let anon = map(PAGE);
    put(anon, &code);
    let plain = steady(engine(false, true), anon, x);
    for reset in [Reset::Replace, Reset::Flush] {
        let data = map(PAGE);
        let s = SharedJit::new(engine(true, true));
        s.lock().add_exit(anon + x);
        let mut th = JitThread::new(s.clone());
        let mut stack = vec![0u64; 1024];
        let mut run_steady = |th: &mut JitThread| {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = anon;
            cpu.gpr[3] = data;
            cpu.gpr[4] = &mut stack[1000] as *mut u64 as u64;
            // SAFETY: code, data and stack are ours; guest faults are caught.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            assert_eq!(e, Exit::Boundary(anon + x));
        };
        let sb0 = jit::FALLSB_BLOCKS.load(Relaxed);
        run_steady(&mut th);
        assert!(
            jit::FALLSB_BLOCKS.load(Relaxed) > sb0,
            "{reset:?}: untripped JIT page formed no superblock before reset"
        );
        {
            let mut j = s.lock();
            assert!(
                fallsb_quiet_now(&mut j, anon),
                "{reset:?}: untripped cache should be quiet"
            );
            match reset {
                Reset::Replace => jit::replace_cache_now(&mut j),
                Reset::Flush => j.flush(),
            }
        }
        // Zero data and run 3 times (matching `steady`) in the new cache.
        // SAFETY: our data mapping.
        unsafe { std::ptr::write_volatile(data as *mut u32, 0) };
        let sb1 = jit::FALLSB_BLOCKS.load(Relaxed);
        for _ in 0..3 {
            run_steady(&mut th);
        }
        let after = jit::FALLSB_BLOCKS.load(Relaxed) - sb1;
        assert!(
            after > 0,
            "{reset:?}: untripped JIT page formed no superblocks after reset"
        );
        assert!(
            fallsb_quiet_now(&mut s.lock(), anon),
            "{reset:?}: untripped JIT page became latched after reset"
        );
        // SAFETY: our data mapping.
        let sum = unsafe { std::ptr::read_volatile(data as *const u32) };
        assert_eq!(
            sum, plain.3,
            "{reset:?}: untripped JIT page computed another result after reset"
        );
        drop((th, s));
    }

    // Part 2: tripped cache replaced -> retranslating the retired live set holds the latch, then
    // translating genuinely new code (a second, distinct mapping) with no further rewrites pushes
    // `cache.used` past `prev_live + 4 * fill_min`, clearing the latch so JIT code forms
    // superblocks again.
    let fill_min = 6 << 10; // threshold 24 KiB: above stub_bytes, below one round (~45 KiB)
    for staged in [false, true] {
        let mut seeds: Vec<u64> = (0..FUNCS as u64).collect();
        let (code, fs, x) = assemble(&seeds);
        let m = map(code.len().next_multiple_of(PAGE));
        put(m, &code);
        let m2 = map(code.len().next_multiple_of(PAGE));
        put(m2, &code);
        let data = map(PAGE);
        let s = SharedJit::new(engine(true, true));
        {
            let mut j = s.lock();
            j.add_exit(m + x as u64);
            j.add_exit(m2 + x as u64);
            j.set_stage_always(staged);
            set_fallsb_fill_min(&mut j, fill_min);
        }
        let mut th = JitThread::new(s.clone());
        let mut stack = vec![0u64; 4096];
        let mut run = |th: &mut JitThread, base: u64| {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = base;
            cpu.gpr[3] = data;
            cpu.gpr[4] = &mut stack[4000] as *mut u64 as u64;
            // SAFETY: code, data and stack are ours; guest faults are caught.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            assert_eq!(e, Exit::Boundary(base + x as u64));
        };
        let page_a = m + fs[0] as u64;
        run(&mut th, m);
        for r in 0..ROUNDS {
            let rewritten: Vec<usize> = (FUNCS / 2..FUNCS).filter(|i| (i + r) % 2 == 0).collect();
            for &i in &rewritten {
                seeds[i] = seeds[i].wrapping_add(0x9e37_79b9) ^ r as u64;
            }
            let (fresh, _, _) = assemble(&seeds);
            for &i in &rewritten {
                let end = fs.get(i + 1).copied().unwrap_or(fs[i] + 0x200);
                put(m + fs[i] as u64, &fresh[fs[i]..end]);
            }
            run(&mut th, m);
        }
        let prev_live = {
            let mut j = s.lock();
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: fill had not tripped before replace"
            );
            let live: u64 = test_block_code(&j)
                .iter()
                .map(|(_, _, w)| 4 * w.len() as u64)
                .sum();
            jit::replace_cache_now(&mut j);
            assert!(
                j.stats().cache_used < 4 * fill_min,
                "staged={staged}: empty cache {} already >= threshold {}",
                j.stats().cache_used,
                4 * fill_min
            );
            live
        };
        // First round with no rewrites: retranslates the retired live set (`m`), crossing
        // `4 * fill_min` while staying below `prev_live + 4 * fill_min` so the latch holds.
        run(&mut th, m);
        {
            let mut j = s.lock();
            let used = j.stats().cache_used;
            assert!(
                used >= 4 * fill_min && used < prev_live + 4 * fill_min,
                "staged={staged}: live-set round used {used}, expected in [{}, {})",
                4 * fill_min,
                prev_live + 4 * fill_min
            );
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: latch cleared prematurely during live-set retranslation"
            );
        }
        // Second round on genuinely new code (`m2`, distinct mapping, no rewrites): pushes
        // `cache.used` past `prev_live + 4 * fill_min`, clearing the latch.
        run(&mut th, m2);
        {
            let mut j = s.lock();
            assert!(
                j.stats().cache_used >= prev_live + 4 * fill_min,
                "staged={staged}: fresh code round used {} < prev_live + threshold {}",
                j.stats().cache_used,
                prev_live + 4 * fill_min
            );
            assert!(
                fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: latch did not clear after passing prev_live + 4 * fill_min without rewrites"
            );
            assert!(
                j.invalidate(page_a, PAGE as u64),
                "staged={staged}: page A had no translations to drop"
            );
        }
        let sb = jit::FALLSB_BLOCKS.load(Relaxed);
        run(&mut th, m);
        let formed = jit::FALLSB_BLOCKS.load(Relaxed) - sb;
        assert!(
            formed > 0,
            "staged={staged}: JIT page A formed no superblocks after latch cleared"
        );
        drop((th, s));
    }
}

/// With `Config::cache_units >= 2`, `replace_cache`
/// delegates to `next_unit`, which sets `fallsb_prev_live = evicted.0` (0 when no older unit was
/// evicted yet, the evicted unit's dropped live host bytes when FIFO eviction fires). After fill
/// trips and two unit advances evict the oldest unit, retranslating the evicted unit's blocks
/// without rewrites crosses `4 * fill_min` without clearing the latch or forming JIT superblocks.
///
/// Catches `next_unit` setting `fallsb_prev_live = 0` instead of `evicted.0`: with `base = 0`,
/// retranslating the evicted unit crosses `window = 4 * fill_min` (24 KiB inside ~50 KiB), drops
/// the carry mid-round, forms superblocks on the rest of page A (`formed > 0`), and leaves
/// `fallsb_quiet_now(page A)` true.
#[test]
fn the_fill_latch_holds_after_unit_eviction() {
    let _g = serial();
    // 4 * 6 KiB = 24 KiB: above stub_bytes, below one ~45 KiB round of retranslating unit 0.
    let fill_min = 6 << 10;
    for staged in [false, true] {
        let mut seeds: Vec<u64> = (0..FUNCS as u64).collect();
        let (code, fs, x) = assemble(&seeds);
        let m = map(code.len().next_multiple_of(PAGE));
        put(m, &code);
        let data = map(PAGE);
        let cfg = Config {
            cache_units: 2,
            ..engine(true, true)
        };
        let s = SharedJit::new(cfg);
        {
            let mut j = s.lock();
            j.add_exit(m + x as u64);
            j.set_stage_always(staged);
            set_fallsb_fill_min(&mut j, fill_min);
        }
        let mut th = JitThread::new(s.clone());
        let mut stack = vec![0u64; 4096];
        let mut run = |th: &mut JitThread| {
            let mut cpu = Box::new(CpuState::new());
            cpu.rip = m;
            cpu.gpr[3] = data;
            cpu.gpr[4] = &mut stack[4000] as *mut u64 as u64;
            // SAFETY: code, data and stack are ours; guest faults are caught.
            let e = unsafe { th.run(&mut cpu) };
            fault::forget_cpu(&mut *cpu);
            assert_eq!(e, Exit::Boundary(m + x as u64));
        };
        let page_a = m + fs[0] as u64;
        run(&mut th);
        for r in 0..ROUNDS {
            let rewritten: Vec<usize> = (FUNCS / 2..FUNCS).filter(|i| (i + r) % 2 == 0).collect();
            for &i in &rewritten {
                seeds[i] = seeds[i].wrapping_add(0x9e37_79b9) ^ r as u64;
            }
            let (fresh, _, _) = assemble(&seeds);
            for &i in &rewritten {
                let end = fs.get(i + 1).copied().unwrap_or(fs[i] + 0x200);
                put(m + fs[i] as u64, &fresh[fs[i]..end]);
            }
            run(&mut th);
        }
        let evicted_live = {
            let mut j = s.lock();
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: fill had not tripped before unit advance"
            );
            let live: u64 = test_block_code(&j)
                .iter()
                .map(|(_, _, w)| 4 * w.len() as u64)
                .sum();
            assert!(
                live >= 4 * fill_min,
                "staged={staged}: unit 0 live set {live} < window {}",
                4 * fill_min
            );
            let ev0 = jit::UNITS_EVICTED.load(Relaxed);
            // First advance: unit 0 moves into the older-units ring (no eviction yet).
            jit::replace_cache_now(&mut j);
            assert_eq!(
                jit::UNITS_EVICTED.load(Relaxed),
                ev0,
                "staged={staged}: first unit advance should not evict"
            );
            assert_eq!(
                jit::units_now(&j).1,
                0,
                "staged={staged}: first unit advance retired a cache"
            );
            assert_eq!(j.stats().cache_replaced, 1);
            // Second advance: FIFO evicts unit 0 (`evicted.0 == live`) while fill stays tripped.
            jit::replace_cache_now(&mut j);
            assert_eq!(
                jit::UNITS_EVICTED.load(Relaxed),
                ev0 + 1,
                "staged={staged}: second unit advance did not evict unit 0"
            );
            assert_eq!(
                jit::units_now(&j).1,
                1,
                "staged={staged}: second unit advance did not retire unit 0"
            );
            assert_eq!(j.stats().cache_replaced, 2);
            assert!(
                test_block_code(&j).is_empty(),
                "staged={staged}: evicted unit 0 left live blocks behind"
            );
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: fill verdict did not stay tripped across unit eviction"
            );
            live
        };
        // One rewrite-free round retranslates the evicted unit's blocks: crosses `4 * fill_min`
        // (~50 KiB >= 24 KiB) while staying below `evicted_live + 4 * fill_min` (~69 KiB).
        let sb0 = jit::FALLSB_BLOCKS.load(Relaxed);
        run(&mut th);
        let formed = jit::FALLSB_BLOCKS.load(Relaxed) - sb0;
        {
            let mut j = s.lock();
            let used = j.stats().cache_used;
            assert!(
                used >= 4 * fill_min && used < evicted_live + 4 * fill_min,
                "staged={staged}: retranslation round used {used}, expected in [{}, {})",
                4 * fill_min,
                evicted_live + 4 * fill_min
            );
            assert_eq!(
                formed, 0,
                "staged={staged}: JIT code formed {formed} superblocks during evicted-unit retranslation"
            );
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "staged={staged}: fill latch cleared during evicted-unit retranslation (page A quiet)"
            );
        }
        drop((th, s));
    }
}

/// `fallsb_fill_check` caps `base` at `size / 2 - window`
/// (`self.fallsb_prev_live.min(half - window)`), so even when the retired live set exceeds
/// `size / 2 - window`, rewrite-free fresh code still clears the carry once `cache.used` reaches
/// `size / 2` (before the cache fills and replaces again), after which JIT code forms superblocks
/// again.
///
/// Catches the old cap `base = prev_live.min(half)`: with `prev_live >= half`, that keeps the
/// carry until `cache.used >= half + window`, so at `half <= cache.used < half + window`
/// `fallsb_quiet_now(page A)` stays false and JIT code forms no superblocks.
#[test]
fn the_fill_latch_carry_base_caps_at_half_the_cache() {
    let _g = serial();
    // Minimum cache_bytes (4 MiB): cache.size = 4 MiB - PATCH_ARENA (1 MiB) = 3 MiB,
    // half = 1.5 MiB (1,536 KiB). With fill_min = 64 KiB, window = 4 * fill_min = 256 KiB and
    // half - window = 1,280 KiB.
    let fill_min = 64 << 10;
    let seeds0: Vec<u64> = (0..FUNCS as u64).collect();
    let mut seeds1 = seeds0.clone();
    for seed in &mut seeds1[FUNCS / 2..FUNCS] {
        *seed += 1000;
    }
    let (code0, fs, x) = assemble(&seeds0);
    let (code1, fs1, x1) = assemble(&seeds1);
    assert_eq!(fs1, fs, "rewrite variant changed function offsets");
    assert_eq!(x1, x, "rewrite variant changed exit offset");
    assert_eq!(code1.len(), code0.len(), "rewrite variant changed length");
    let b_start = fs[FUNCS / 2];
    let b_end = fs[FUNCS - 1] + 0x200;
    assert_eq!(
        b_start / PAGE,
        (b_end - 1) / PAGE,
        "page B functions span more than one page"
    );
    assert!(b_end <= code0.len());
    let code_len = code0.len().next_multiple_of(PAGE);

    let m0 = map(code_len);
    put(m0, &code0);
    let data = map(PAGE);
    let cfg = Config {
        cache_bytes: 4 << 20,
        cache_units: 0,
        ..engine(true, true)
    };
    let s = SharedJit::new(cfg);
    let (half, window) = {
        let mut j = s.lock();
        j.add_exit(m0 + x as u64);
        set_fallsb_fill_min(&mut j, fill_min);
        let size = j.stats().cache_size;
        let half = size / 2;
        let window = (4 * fill_min).min(half);
        assert!(
            window > 0 && window < half,
            "expected 0 < window ({window}) < half ({half})"
        );
        (half, window)
    };
    let mut th = JitThread::new(s.clone());
    let mut stack = vec![0u64; 4096];
    let mut run = |th: &mut JitThread, base: u64| {
        let mut cpu = Box::new(CpuState::new());
        cpu.rip = base;
        cpu.gpr[3] = data;
        cpu.gpr[4] = &mut stack[4000] as *mut u64 as u64;
        // SAFETY: code, data and stack are ours; guest faults are caught.
        let e = unsafe { th.run(&mut cpu) };
        fault::forget_cpu(&mut *cpu);
        assert_eq!(e, Exit::Boundary(base + x as u64));
    };
    let page_a = m0 + fs[0] as u64;

    // 1. Build a live set larger than `half` (plus 32 KiB margin so `m0` page B shrinking on its
    //    first churn stand-down still leaves `prev_live >= half > half - window`), leaving ample
    //    room below `cache.size - 256 KiB` so step 2 trips fill without auto-replacing.
    run(&mut th, m0);
    let mut live_maps = 1usize;
    let mut host_bytes = s.lock().stats().host_bytes;
    while host_bytes < half + (32 << 10) {
        live_maps += 1;
        assert!(
            live_maps <= 128,
            "live set did not reach half {half} (host_bytes {host_bytes})"
        );
        let mk = map(code_len);
        put(mk, &code0);
        s.lock().add_exit(mk + x as u64);
        run(&mut th, mk);
        let st = s.lock().stats();
        assert_eq!(
            st.cache_replaced, 0,
            "cache auto-replaced while building live set (used {}, size {})",
            st.cache_used, st.cache_size
        );
        host_bytes = st.host_bytes;
    }

    // 2. Trip the fill signal by rewriting page B of `m0` (alternating `code1` and `code0` so
    //    every write drops and retranslates page B from different bytes) without auto-replacing.
    let mut rewrites = 0usize;
    while fallsb_quiet_now(&mut s.lock(), page_a) {
        rewrites += 1;
        assert!(
            rewrites <= 96,
            "fill did not trip after {rewrites} rewrites (used {})",
            s.lock().stats().cache_used
        );
        let src = if rewrites % 2 == 1 { &code1 } else { &code0 };
        put(m0 + b_start as u64, &src[b_start..b_end]);
        run(&mut th, m0);
        let st = s.lock().stats();
        assert_eq!(
            st.cache_replaced, 0,
            "cache auto-replaced before fill tripped (rewrites {rewrites}, used {}, size {})",
            st.cache_used, st.cache_size
        );
    }

    // 3. Replace the cache explicitly; verify `prev_live >= half > half - window`.
    let (prev_live, rep_after) = {
        let mut j = s.lock();
        assert_eq!(
            j.stats().cache_replaced,
            0,
            "cache auto-replaced before explicit replace"
        );
        assert!(
            !fallsb_quiet_now(&mut j, page_a),
            "fill had not tripped before replace"
        );
        let live: u64 = test_block_code(&j)
            .iter()
            .map(|(_, _, w)| 4 * w.len() as u64)
            .sum();
        assert!(
            live >= half && live > half - window,
            "retired live set {live} must reach half {half} (and exceed half - window {})",
            half - window
        );
        jit::replace_cache_now(&mut j);
        let st = j.stats();
        assert_eq!(st.cache_replaced, 1);
        assert!(
            st.cache_used < window,
            "fresh cache {} already >= window {window}",
            st.cache_used
        );
        (live, st.cache_replaced)
    };

    // 4. Run rewrite-free fresh code until `cache.used >= half` without triggering another
    //    replacement. While `cache.used < half`, the capped carry (`base = half - window`) holds;
    //    once `cache.used >= half` (while still below `min(prev_live, half) + window`), it clears.
    let mut used = s.lock().stats().cache_used;
    let mut fresh_maps = 0usize;
    while used < half {
        fresh_maps += 1;
        assert!(
            fresh_maps <= 128,
            "fresh code did not reach half {half} (used {used})"
        );
        let fresh_m = map(code_len);
        put(fresh_m, &code0);
        s.lock().add_exit(fresh_m + x as u64);
        run(&mut th, fresh_m);
        let mut j = s.lock();
        let st = j.stats();
        assert_eq!(
            st.cache_replaced, rep_after,
            "cache replaced again while filling to half (used {}, size {})",
            st.cache_used, st.cache_size
        );
        used = st.cache_used;
        if used < half {
            assert!(
                !fallsb_quiet_now(&mut j, page_a),
                "carry cleared before half (used {used} < half {half})"
            );
        }
    }
    let old_cap_clear = prev_live.min(half) + window;
    {
        let mut j = s.lock();
        let st = j.stats();
        assert_eq!(
            st.cache_replaced, rep_after,
            "replacement count moved before carry check"
        );
        assert!(
            used >= half && used < old_cap_clear,
            "fresh code used {used}, expected in [{half}, {old_cap_clear}) to distinguish caps"
        );
        assert!(
            fallsb_quiet_now(&mut j, page_a),
            "carry did not clear at half (used {used}, half {half}, prev_live {prev_live}, window {window})"
        );
    }

    // 5. Translate JIT page A (`m0` was retired at replace, so its blocks miss cleanly) and
    //    verify superblocks form again while still well below `old_cap_clear` and without
    //    triggering another cache replacement.
    let sb0 = jit::FALLSB_BLOCKS.load(Relaxed);
    run(&mut th, m0);
    let formed = jit::FALLSB_BLOCKS.load(Relaxed) - sb0;
    {
        let st = s.lock().stats();
        assert_eq!(
            st.cache_replaced, rep_after,
            "cache replaced during post-clear superblock check (used {}, size {})",
            st.cache_used, st.cache_size
        );
        assert!(
            st.cache_used < old_cap_clear,
            "post-clear check crossed old-cap threshold {old_cap_clear} (used {})",
            st.cache_used
        );
    }
    assert!(
        formed > 0,
        "JIT page A formed no superblocks after capped carry cleared at half"
    );
    drop((th, s));
}
