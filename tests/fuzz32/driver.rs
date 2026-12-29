// SPDX-License-Identifier: LGPL-2.1-or-later (test code: vmmate-wic, vmmate-media, vmmate-crypto, vmmate-d3d12, vmmate-gdi and vmmate-crt include it)
// The wine-hosted fuzz driver: runs a crate's cargo-fuzz entry points inside
// its own test harness, so they can run as i686 Windows code under wine32 (libFuzzer has no
// windows-gnu runtime). Test builds keep debug assertions and overflow checks, so a usize or
// integer wrap that only happens with 32-bit sizes is a panic here. No coverage feedback: each
// input is a deterministic mutation of a seed file (the x86_64 libFuzzer corpus), chosen from
// (seed, iteration) alone, so any iteration can be replayed on its own.
//
//   VMMATE_FUZZ32_CORPUS  the parent of <target>/, the seed files (required; the test returns at
//                         once without it, and fails when <target>/ holds no file)
//   VMMATE_FUZZ32_SECS    time budget per target (default 60)
//   VMMATE_FUZZ32_SEED    RNG seed (default 1)
//   VMMATE_FUZZ32_FROM    first iteration (default 0); with VMMATE_FUZZ32_ITERS, a fixed range
//   VMMATE_FUZZ32_ITERS   stop after this many iterations instead of the time budget
//   VMMATE_FUZZ32_OUT     directory for crashing and slow inputs (default: the corpus' parent)
//
// Prints one line per target: "fuzz32 <target> seeds=N execs=N secs=S crashes=N slow=N".
// A panic saves the input as <out>/crash-<target>-<iteration> and the test fails at the end;
// an input over 10 s is saved as slow-<target>-<iteration> (the run goes on). A hard crash
// (stack overflow, abort) ends the process without the summary line: replay with FROM/ITERS.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn new(seed: u64, iter: u64) -> Rng {
        let mut r = Rng(seed ^ iter.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        r.next();
        r
    }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

const INTERESTING: [u32; 14] = [
    0,
    1,
    0x7f,
    0x80,
    0xff,
    0x100,
    0x7fff,
    0x8000,
    0xffff,
    0x1_0000,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_fffe,
    0xffff_ffff,
];

fn mutate(seeds: &[Vec<u8>], seed: u64, iter: u64, max_len: usize) -> Vec<u8> {
    let mut r = Rng::new(seed, iter);
    let mut d = seeds[r.below(seeds.len())].clone();
    for _ in 0..1 + r.below(8) {
        let n = d.len();
        match r.below(10) {
            0 | 1 if n > 0 => {
                let at = r.below(n);
                d[at] ^= 1 << r.below(8);
            }
            2 if n > 0 => {
                let at = r.below(n);
                d[at] = r.next() as u8;
            }
            3 if n >= 2 => {
                let v = INTERESTING[r.below(INTERESTING.len())];
                let at = r.below(n - 1);
                let b = if r.below(2) == 0 {
                    (v as u16).to_le_bytes()
                } else {
                    (v as u16).to_be_bytes()
                };
                d[at..at + 2].copy_from_slice(&b);
            }
            4 if n >= 4 => {
                let v = INTERESTING[r.below(INTERESTING.len())];
                let at = r.below(n - 3);
                let b = if r.below(2) == 0 {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                };
                d[at..at + 4].copy_from_slice(&b);
            }
            5 if n > 0 => {
                let at = r.below(n);
                let len = 1 + r.below((n - at).min(64));
                d.drain(at..at + len);
            }
            6 => {
                let at = r.below(n + 1);
                let len = 1 + r.below(64);
                let fill: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
                d.splice(at..at, fill);
            }
            7 if n > 0 => {
                let (a, b) = (r.below(n), r.below(n));
                let len = 1 + r.below((n - a.max(b)).min(256));
                let chunk = d[a..a + len].to_vec();
                d[b..b + len].copy_from_slice(&chunk);
            }
            8 => {
                let o = &seeds[r.below(seeds.len())];
                if !o.is_empty() {
                    let from = r.below(o.len());
                    let at = r.below(n + 1);
                    d.truncate(at);
                    d.extend_from_slice(&o[from..]);
                }
            }
            _ if n > 0 => d.truncate(r.below(n)),
            _ => d.push(r.next() as u8),
        }
    }
    d.truncate(max_len);
    d
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn read_dir(dir: &Path, max_len: usize) -> Vec<Vec<u8>> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .map(|mut d| {
            d.truncate(max_len);
            d
        })
        .collect()
}

type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// The panic hook is the process's: targets running in parallel (`--ignored` without
/// `--exact`) share one silent hook, installed by the first to start and the previous one put
/// back by the last to finish.
fn quiet_panics(on: bool) {
    static HOOK: Mutex<(usize, Option<Hook>)> = Mutex::new((0, None));
    let mut h = HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if on {
        if h.0 == 0 {
            h.1 = Some(std::panic::take_hook());
            std::panic::set_hook(Box::new(|_| {}));
        }
        h.0 += 1;
    } else {
        h.0 -= 1;
        if h.0 == 0
            && let Some(old) = h.1.take()
        {
            std::panic::set_hook(old);
        }
    }
}

/// Replays every seed in <corpus>/<target>, then mutates them until the time budget runs out.
pub fn run(target: &str, max_len: usize, f: fn(&[u8])) {
    let Some(corpus) = std::env::var_os("VMMATE_FUZZ32_CORPUS").map(PathBuf::from) else {
        eprintln!("fuzz32 {target}: VMMATE_FUZZ32_CORPUS is not set, nothing to do");
        return;
    };
    let dir = corpus.join(target);
    let out = std::env::var_os("VMMATE_FUZZ32_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| corpus.join("..").join("artifacts32"));
    let _ = std::fs::create_dir_all(&out);
    let seeds = read_dir(&dir, max_len);
    let nseeds = seeds.len();
    // a wrong corpus path (VMMATE_FUZZ32_CORPUS is the parent of <target>) would otherwise run the
    // whole budget on one empty input and report 0 crashes
    assert!(
        nseeds > 0,
        "fuzz32 {target}: no seed files in {}",
        dir.display()
    );
    let secs = env_u64("VMMATE_FUZZ32_SECS", 60);
    let seed = env_u64("VMMATE_FUZZ32_SEED", 1);
    let from = env_u64("VMMATE_FUZZ32_FROM", 0);
    let iters = std::env::var("VMMATE_FUZZ32_ITERS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());

    // (iteration, input, start in ms since epoch + 1, 0 when idle): one lock, so the watchdog
    // never pairs one iteration's start with another's input
    let current: Arc<Mutex<(u64, Vec<u8>, u64)>> = Arc::new(Mutex::new((0, Vec::new(), 0)));
    let epoch = Instant::now();
    let slow = Arc::new(AtomicU64::new(0));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchdog = {
        let (current, slow, done, out, target) = (
            current.clone(),
            slow.clone(),
            done.clone(),
            out.clone(),
            target.to_string(),
        );
        std::thread::spawn(move || {
            let mut saved = None;
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(500));
                let c = current.lock().unwrap_or_else(|e| e.into_inner());
                if c.2 == 0 || (epoch.elapsed().as_millis() as u64).saturating_sub(c.2) < 10_000 {
                    continue;
                }
                if saved != Some(c.0) {
                    saved = Some(c.0);
                    slow.fetch_add(1, Ordering::Relaxed);
                    let _ = std::fs::write(out.join(format!("slow-{target}-{}", c.0)), &c.1);
                    eprintln!("fuzz32 {target}: iteration {} runs over 10 s", c.0);
                }
            }
        })
    };

    quiet_panics(true);
    let mut crashes = Vec::new();
    let mut execs = 0u64;
    let exec = |id: u64, input: Vec<u8>, crashes: &mut Vec<u64>| {
        *current.lock().unwrap_or_else(|e| e.into_inner()) =
            (id, input.clone(), epoch.elapsed().as_millis() as u64 + 1);
        let ok = std::panic::catch_unwind(|| f(&input)).is_ok();
        current.lock().unwrap_or_else(|e| e.into_inner()).2 = 0;
        if !ok {
            let _ = std::fs::write(out.join(format!("crash-{target}-{id}")), &input);
            crashes.push(id);
        }
    };
    if from == 0 {
        for (i, s) in seeds.iter().enumerate().take(nseeds) {
            exec(u64::MAX - i as u64, s.clone(), &mut crashes);
            execs += 1;
        }
    }
    let t0 = Instant::now();
    let mut it = from;
    loop {
        match iters {
            Some(n) if it >= from + n => break,
            None if t0.elapsed().as_secs() >= secs => break,
            _ => {}
        }
        exec(it, mutate(&seeds, seed, it, max_len), &mut crashes);
        execs += 1;
        it += 1;
    }
    quiet_panics(false);
    done.store(true, Ordering::Release);
    let _ = watchdog.join();
    println!(
        "fuzz32 {target} seeds={nseeds} execs={execs} iters={from}..{it} secs={} crashes={} slow={}",
        t0.elapsed().as_secs(),
        crashes.len(),
        slow.load(Ordering::Relaxed)
    );
    assert!(
        crashes.is_empty(),
        "fuzz32 {target}: crashing iterations {crashes:?} (inputs in {})",
        out.display()
    );
}
