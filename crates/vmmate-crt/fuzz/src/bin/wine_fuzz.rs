// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The fuzz targets without libFuzzer, for builds where it cannot run (i686-pc-windows-gnu under
//! 32-bit Wine, where usize is 4 bytes and the va_list is 4-byte slots): replays a corpus (the
//! x86_64 libFuzzer corpus), then mutates it (bit flips, byte inserts and deletes, splices,
//! interesting values) until a deadline. Build with debug assertions and overflow checks.
//!   wine_fuzz seeds <target> <dir>              write the target's seed inputs
//!   wine_fuzz run <target> <corpus> <out> <secs> [--no-replay] [--seed N]
//!   wine_fuzz one <target> <file>...            run single inputs (reproduction)
//! A panic, an access violation or an input running longer than 10 s saves the input as
//! <out>/{crash,hang}-<target>-<hash>.bin, prints "FOUND <kind> <file>" and aborts; the
//! driver script restarts it with --no-replay for the rest of the time.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static CUR: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static OUT: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
/// Milliseconds since EPOCH when the current input started, 0 when idle.
static STARTED: AtomicU64 = AtomicU64::new(0);
static EPOCH: Mutex<Option<Instant>> = Mutex::new(None);

const HANG_MS: u64 = 10_000;

fn now_ms() -> u64 {
    let e = EPOCH
        .lock()
        .unwrap()
        .get_or_insert_with(Instant::now)
        .elapsed();
    e.as_millis() as u64 + 1
}

fn fnv(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// Saves the current input (without taking a lock that may be held: try_lock).
fn save(kind: &str) {
    let input = match CUR.try_lock() {
        Ok(g) => g.clone(),
        Err(_) => return,
    };
    let Ok(out) = OUT.try_lock() else { return };
    let Some((dir, target)) = out.as_ref() else {
        return;
    };
    let f = dir.join(format!("{kind}-{target}-{:016x}.bin", fnv(&input)));
    let _ = std::fs::write(&f, &input);
    println!("FOUND {kind} {} ({} bytes)", f.display(), input.len());
    let _ = std::io::stdout().flush();
}

#[cfg(windows)]
mod seh {
    use core::ffi::c_void;
    type Filter = unsafe extern "system" fn(*mut c_void) -> i32;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetUnhandledExceptionFilter(f: Option<Filter>) -> Option<Filter>;
    }
    unsafe extern "system" fn filter(p: *mut c_void) -> i32 {
        // SAFETY: EXCEPTION_POINTERS: its first field is the EXCEPTION_RECORD, whose first is the
        // code.
        let code = unsafe { **(p as *const *const u32) };
        println!("exception {code:#010x}");
        super::save("crash");
        1
    }
    pub fn install() {
        // SAFETY: a valid filter function for the process.
        unsafe { SetUnhandledExceptionFilter(Some(filter)) };
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

const INTERESTING: &[u32] = &[
    0,
    1,
    0x7f,
    0x80,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
];
const TOKENS: &[&[u8]] = &[
    b"%",
    b"%%",
    b"*",
    b".",
    b"-",
    b"+",
    b"#",
    b" ",
    b"0",
    b"9",
    b"[",
    b"]",
    b"^",
    b"l",
    b"ll",
    b"h",
    b"hh",
    b"I64",
    b"I32",
    b"I",
    b"z",
    b"w",
    b"L",
    b"s",
    b"S",
    b"c",
    b"C",
    b"d",
    b"x",
    b"n",
    b"p",
    b"f",
    b"e",
    b"g",
    b"a",
    b"E",
    b"0x",
    b"inf",
    b"nan",
    b"e+",
    b"\xfe\x00\x30",
];

fn mutate(rng: &mut Rng, d: &mut Vec<u8>, pool: &[Vec<u8>], max_len: usize) {
    for _ in 0..1 + rng.below(4) {
        let len = d.len();
        match rng.below(9) {
            0 if len > 0 => {
                let i = rng.below(len);
                d[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                d[i] = rng.next() as u8;
            }
            2 => {
                let i = rng.below(len + 1);
                let n = 1 + rng.below(4);
                for _ in 0..n {
                    d.insert(i, rng.next() as u8);
                }
            }
            3 if len > 0 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(16));
                d.drain(i..i + n);
            }
            4 if !pool.is_empty() => {
                let o = &pool[rng.below(pool.len())];
                if !o.is_empty() {
                    let a = rng.below(len + 1);
                    let b = rng.below(o.len());
                    let n = 1 + rng.below(o.len() - b);
                    if rng.below(2) == 0 {
                        d.truncate(a);
                    }
                    let tail: Vec<u8> = d.split_off(a.min(d.len()));
                    d.extend_from_slice(&o[b..b + n]);
                    d.extend_from_slice(&tail);
                }
            }
            5 | 6 => {
                let v = INTERESTING[rng.below(INTERESTING.len())];
                let w = [1usize, 2, 4][rng.below(3)];
                let bytes = &v.to_le_bytes()[..w];
                if len >= w && rng.below(2) == 0 {
                    let i = rng.below(len - w + 1);
                    d[i..i + w].copy_from_slice(bytes);
                } else {
                    let i = rng.below(len + 1);
                    d.splice(i..i, bytes.iter().copied());
                }
            }
            7 => {
                let t = TOKENS[rng.below(TOKENS.len())];
                let i = rng.below(len + 1);
                d.splice(i..i, t.iter().copied());
            }
            _ if len > 1 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(32));
                let chunk = d[i..i + n].to_vec();
                let j = rng.below(d.len() + 1);
                d.splice(j..j, chunk);
            }
            _ => d.push(rng.next() as u8),
        }
    }
    d.truncate(max_len);
}

fn max_len(target: &str) -> usize {
    match target {
        "sort" => 4096,
        "num" | "time" => 256,
        _ => 512,
    }
}

fn exec(f: fn(&[u8]), d: &[u8]) {
    {
        let mut c = CUR.lock().unwrap();
        c.clear();
        c.extend_from_slice(d);
    }
    STARTED.store(now_ms(), Ordering::SeqCst);
    f(d);
    STARTED.store(0, Ordering::SeqCst);
}

fn load(dir: &Path) -> Vec<Vec<u8>> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    names.sort();
    names.iter().filter_map(|p| std::fs::read(p).ok()).collect()
}

fn usage() -> ! {
    eprintln!(
        "usage: wine_fuzz seeds <target> <dir> | run <target> <corpus> <out> <secs> [--no-replay] [--seed N] | one <target> <file>..."
    );
    std::process::exit(2);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 3 {
        usage();
    }
    let Some(f) = vmmate_crt_fuzz::target(&a[2]) else {
        usage()
    };
    match a[1].as_str() {
        "seeds" if a.len() == 4 => {
            let dir = Path::new(&a[3]);
            std::fs::create_dir_all(dir).unwrap();
            let s = vmmate_crt_fuzz::seeds(&a[2]);
            for d in &s {
                std::fs::write(dir.join(format!("seed-{:016x}", fnv(d))), d).unwrap();
            }
            println!("{} seeds", s.len());
        }
        "one" => {
            for p in &a[3..] {
                let d = std::fs::read(p).unwrap();
                println!("running {p} ({} bytes)", d.len());
                f(&d);
                println!("ok {p}");
            }
        }
        "run" if a.len() >= 6 => run(
            f,
            &a[2],
            Path::new(&a[3]),
            Path::new(&a[4]),
            a[5].parse().unwrap_or_else(|_| usage()),
            &a[6..],
        ),
        _ => usage(),
    }
}

fn run(f: fn(&[u8]), target: &str, corpus: &Path, out: &Path, secs: u64, rest: &[String]) {
    std::fs::create_dir_all(out).unwrap();
    *OUT.lock().unwrap() = Some((out.to_path_buf(), target.to_string()));
    #[cfg(windows)]
    seh::install();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev(info);
        save("crash");
        std::process::abort();
    }));
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let s = STARTED.load(Ordering::SeqCst);
            if s != 0 && now_ms().saturating_sub(s) > HANG_MS {
                save("hang");
                std::process::abort();
            }
        }
    });
    let replay = !rest.iter().any(|s| s == "--no-replay");
    let seed = rest
        .iter()
        .position(|s| s == "--seed")
        .and_then(|i| rest.get(i + 1))
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| now_ms() ^ u64::from(std::process::id()) << 20 | 1);
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs(secs);
    let mut pool = load(corpus);
    if pool.is_empty() {
        pool = vmmate_crt_fuzz::seeds(target);
    }
    let base_len = pool.len();
    let mut execs = 0u64;
    if replay {
        for d in &pool {
            exec(f, d);
            execs += 1;
        }
        println!(
            "REPLAY {target} {} inputs ok in {:.1}s",
            pool.len(),
            t0.elapsed().as_secs_f64()
        );
    }
    let mut rng = Rng(seed | 1);
    let ml = max_len(target);
    let mut last = Instant::now();
    while Instant::now() < deadline {
        for _ in 0..256 {
            let mut d = pool[rng.below(pool.len())].clone();
            mutate(&mut rng, &mut d, &pool, ml);
            exec(f, &d);
            execs += 1;
            // keep some mutants as further seeds (no coverage feedback here)
            if rng.below(256) == 0 {
                if pool.len() < base_len + 4096 {
                    pool.push(d);
                } else {
                    let i = base_len + rng.below(4096);
                    pool[i] = d;
                }
            }
        }
        if last.elapsed() > Duration::from_secs(60) {
            last = Instant::now();
            println!(
                "#{execs} {target} {:.0}s pool {}",
                t0.elapsed().as_secs_f64(),
                pool.len()
            );
            let _ = std::io::stdout().flush();
        }
    }
    println!(
        "DONE {target} execs {execs} secs {:.0} corpus {base_len} seed {seed}",
        t0.elapsed().as_secs_f64()
    );
}
