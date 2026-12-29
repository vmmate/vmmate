//! Seeded mutation test of the DXBC to AIR front end. translate runs on
//! untrusted bytecode in the executor, whose release build aborts on panic, so damaged
//! bytecode must give Ok or Fallback: never a panic, an out-of-bounds index or a hang.
//!
//! Seeds are compute shaders covering every instruction the front end emits (this file's
//! builders) and, with VMMATE_AIR_DXBC_CORPUS set, every compute shader in it. Mutations
//! flip bits, write boundary, random and spliced words, retarget opcodes and truncate, then fix
//! the container checksum so the damage reaches the decoder, the MSL pre-pass and this front
//! end. Each input runs with the default MSL options and with append/consume on.
//!
//! VMMATE_AIR_MUTATIONS sets the count (default 20 000 with the corpus, 2 000 without);
//! VMMATE_AIR_MUTATION_THREADS the workers (default 3). Run it with debug assertions (the dev
//! profile, or release with CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true and
//! CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true) so overflows panic instead of wrapping.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vmmate_air::air::AirTarget;
use vmmate_air::dxbc::{self, Fallback};
use vmmate_air::metallib;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::msl::Options;
use vmmate_dxbc::opcodes::reg;
use vmmate_dxbc::{Container, ShaderKind};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn cs(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Compute, 5, 0);
    a.full("dcl_temps", 0, &[], &[], &[4]);
    a.full("dcl_thread_group", 0, &[], &[], &[8, 1, 1]);
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 3], "xyzw")],
    );
    a.ins(
        "dcl_unordered_access_view_raw",
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[0])],
    );
    a.full(
        "dcl_unordered_access_view_structured",
        0,
        &[],
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[1])],
        &[8],
    );
    a.full(
        "dcl_thread_group_shared_memory_raw",
        0,
        &[],
        &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[0])],
        &[64],
    );
    a.full("dcl_indexable_temp", 0, &[], &[], &[0, 4, 4]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn imm(v: u32) -> Opnd {
    Opnd::imm1(v)
}

fn c(swz: &str) -> Opnd {
    cb(0, 0, swz)
}

fn tid() -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], "xxxx")
}

fn xrow(rel: Opnd, sel: (u32, u32)) -> Opnd {
    Opnd::new(
        reg::INDEXABLE_TEMP,
        4,
        sel,
        &[Idx::Imm(0), Idx::Rel(1, rel)],
    )
}

/// Compute shaders that together use every instruction the AIR front end emits.
fn builtin_seeds() -> Vec<Vec<u8>> {
    let mut s = Vec::new();
    for op in [
        "countbits",
        "bfrev",
        "firstbit_hi",
        "firstbit_lo",
        "firstbit_shi",
        "f32tof16",
        "f16tof32",
        "ftoi",
        "ftou",
        "itof",
        "utof",
        "frc",
        "sqrt",
        "rsq",
        "exp",
        "log",
        "rcp",
        "round_ne",
        "round_ni",
        "round_pi",
        "round_z",
        "not",
        "ineg",
        "mov",
    ] {
        s.push(cs(|a| {
            a.ins(op, &[r(0, "xyzw"), c("xyzw")])
                .ins("store_raw", &[u(0, "xyzw"), imm(0), rs(0, "xyzw")]);
        }));
    }
    for (op, n) in [
        ("ubfe", 3),
        ("ibfe", 3),
        ("bfi", 4),
        ("mad", 3),
        ("imad", 3),
        ("movc", 3),
        ("iadd", 2),
        ("ishl", 2),
        ("ushr", 2),
        ("ishr", 2),
        ("imax", 2),
        ("umin", 2),
        ("dp4", 2),
        ("ieq", 2),
        ("ult", 2),
        ("lt", 2),
        ("div", 2),
    ] {
        s.push(cs(|a| {
            let mut ops = vec![r(0, "xyzw")];
            ops.extend((0..n).map(|k| cb(0, k as u32, "xyzw")));
            a.ins(op, &ops)
                .ins("store_raw", &[u(0, "xyzw"), imm(0), rs(0, "xyzw")]);
        }));
    }
    s.push(cs(|a| {
        a.ins("sincos", &[r(0, "xy"), r(1, "xy"), c("xyxx")])
            .ins(
                "swapc",
                &[
                    r(2, "xy"),
                    r(3, "xy"),
                    c("zwxx"),
                    rs(0, "xyxx"),
                    rs(1, "xyxx"),
                ],
            )
            .ins("udiv", &[r(0, "x"), r(1, "x"), x(2), x(3)])
            .ins("imul", &[r(0, "y"), r(1, "y"), x(2), x(3)])
            .ins("store_raw", &[u(0, "xyzw"), imm(0), rs(0, "xyzw")]);
    }));
    s.push(cs(|a| {
        a.ins("mov", &[r(1, "x"), imm(0)])
            .ins("loop", &[])
            .ins("uge", &[r(2, "x"), x(1), imm(6)])
            .insc("breakc", 0x80, &[x(2)])
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("switch", &[x(1)])
            .ins("case", &[imm(1)])
            .ins("mov", &[xrow(x(1), (0, 0xf)), c("xyzw")])
            .ins("break", &[])
            .ins("case", &[imm(2)])
            .ins("case", &[imm(3)])
            .ins("continue", &[])
            .ins("default", &[])
            .ins("iadd", &[r(0, "x"), x(0), xrow(x(1), (2, 1))])
            .ins("endswitch", &[])
            .ins("and", &[r(2, "x"), x(1), imm(1)])
            .insc("if", 0x80, &[x(2)])
            .ins("iadd", &[r(0, "y"), x(0), imm(3)])
            .ins("else", &[])
            .insc("retc", 0, &[x(0)])
            .ins("endif", &[])
            .ins("endloop", &[])
            .ins("store_raw", &[u(0, "xy"), imm(0), rs(0, "xyxx")]);
    }));
    s.push(cs(|a| {
        a.ins("ishl", &[r(0, "x"), tid(), imm(2)])
            .ins("store_raw", &[g(0, "x"), x(0), tid()])
            .insc("sync", 3, &[])
            .insc("sync", 10, &[])
            .ins(
                "ld_raw",
                &[
                    r(1, "x"),
                    x(0),
                    Opnd::src(reg::THREAD_GROUP_SHARED_MEMORY, &[0], "xxxx"),
                ],
            )
            .ins("imm_atomic_iadd", &[r(2, "x"), u(0, "x"), x(0), x(1)])
            .ins(
                "imm_atomic_cmp_exch",
                &[r(2, "y"), u(1, "x"), rs(0, "xyxx"), x(1), imm(7)],
            )
            .ins("atomic_cmp_store", &[g(0, "x"), x(0), imm(0), imm(1)])
            .ins("imm_atomic_umax", &[r(2, "z"), g(0, "x"), x(0), x(1)])
            .ins(
                "ld_structured",
                &[
                    r(3, "xy"),
                    x(1),
                    imm(4),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[1], "xyxx"),
                ],
            )
            .ins(
                "store_structured",
                &[u(1, "xy"), x(1), imm(0), rs(3, "yxxx")],
            )
            .ins("imm_atomic_alloc", &[r(3, "z"), u(1, "x")])
            .ins("imm_atomic_consume", &[r(3, "w"), u(1, "x")])
            .ins("store_raw", &[u(0, "xyzw"), x(0), rs(2, "xyzw")]);
    }));
    s.push(cs(|a| {
        a.icb(&[1, 2, 3, 4, 5, 6, 7, 8]).ins(
            "mov",
            &[
                r(0, "xyzw"),
                Opnd::new(
                    reg::IMMEDIATE_CONSTANT_BUFFER,
                    4,
                    (1, 0xe4),
                    &[Idx::Rel(0, c("x"))],
                ),
            ],
        );
        a.ins("store_raw", &[u(0, "xyzw"), imm(0), rs(0, "xyzw")]);
    }));
    s
}

fn corpus_seeds() -> Vec<Vec<u8>> {
    let Some(root) = std::env::var_os("VMMATE_AIR_DXBC_CORPUS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from(root)];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "dxbc") {
                let b = std::fs::read(&p).unwrap();
                let is_cs = Container::parse(&b)
                    .ok()
                    .and_then(|c| c.program())
                    .and_then(vmmate_dxbc::program_header)
                    .is_some_and(|h| h.kind == ShaderKind::Compute);
                if is_cs {
                    out.push(b);
                }
            }
        }
    }
    out.sort();
    out
}

fn fix_container(b: &mut [u8]) {
    if b.len() < 32 {
        return;
    }
    let len = b.len() as u32;
    b[24..28].copy_from_slice(&len.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&b[20..]);
    b[4..20].copy_from_slice(&sum);
}

fn program_range(b: &[u8]) -> Option<(usize, usize)> {
    let c = Container::parse(b).ok()?;
    let p = c.program()?;
    let start = p.as_ptr() as usize - b.as_ptr() as usize;
    Some((start, start + p.len()))
}

const BOUNDARY: [u32; 12] = [
    0,
    1,
    2,
    3,
    4,
    31,
    32,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
];

fn mutate(rng: &mut Rng, seed: &[u8], all: &[Vec<u8>]) -> Vec<u8> {
    let mut b = seed.to_vec();
    let (lo, hi) = match program_range(&b) {
        Some(r) if rng.below(8) != 0 => r,
        _ => (32.min(b.len()), b.len()),
    };
    if hi <= lo + 4 {
        return b;
    }
    for _ in 0..1 + rng.below(4) {
        let word = lo + rng.below((hi - lo) / 4) * 4;
        let w = u32::from_le_bytes(b[word..word + 4].try_into().unwrap());
        let v = match rng.below(8) {
            0 => w ^ (1 << rng.below(32)),
            1 => BOUNDARY[rng.below(BOUNDARY.len())],
            2 => rng.next() as u32,
            3 => (w & !0xff) | rng.below(64) as u32,
            4 => {
                let other = &all[rng.below(all.len())];
                let at = rng.below(other.len() / 4) * 4;
                u32::from_le_bytes(other[at..at + 4].try_into().unwrap())
            }
            5 => (w & !0x7ff) | rng.below(0xe0) as u32,
            6 => w.wrapping_add(rng.below(5) as u32).wrapping_sub(2),
            _ => {
                b.truncate(word.max(lo + 8));
                break;
            }
        };
        b[word..word + 4].copy_from_slice(&v.to_le_bytes());
    }
    fix_container(&mut b);
    b
}

/// One input through both option sets: true when it emitted a metallib.
fn run(input: &[u8], internal: &Mutex<Vec<String>>) -> bool {
    let next = Options {
        append_consume: true,
        ..Default::default()
    };
    let mut emitted = false;
    for opts in [Options::default(), next] {
        match dxbc::translate(input, opts, &AirTarget::default()) {
            Ok(s) => {
                assert!(
                    metallib::parse(&s.metallib).is_ok(),
                    "an emitted metallib does not parse"
                );
                emitted = true;
            }
            Err(Fallback::Internal(e)) => internal.lock().unwrap().push(e),
            Err(_) => {}
        }
    }
    emitted
}

fn hex(b: &[u8]) -> String {
    b.chunks(4)
        .map(|c| {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            format!("{:08x}", u32::from_le_bytes(w))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn damaged_bytecode_never_panics_or_hangs() {
    let mut seeds = builtin_seeds();
    let corpus = corpus_seeds();
    let with_corpus = !corpus.is_empty();
    seeds.extend(corpus);
    for s in &seeds {
        assert!(Container::parse(s).is_ok());
    }
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok());
    let total = env("VMMATE_AIR_MUTATIONS").unwrap_or(if with_corpus { 20_000 } else { 2_000 });
    let threads = env("VMMATE_AIR_MUTATION_THREADS").unwrap_or(3).max(1);
    let seeds = Arc::new(seeds);
    let internal = Arc::new(Mutex::new(Vec::new()));
    let emitted = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for t in 0..threads {
        let (seeds, internal, emitted) = (seeds.clone(), internal.clone(), emitted.clone());
        let progress = Arc::new(AtomicUsize::new(0));
        let current = Arc::new(Mutex::new(Vec::new()));
        let (p, cur) = (progress.clone(), current.clone());
        let n = total / threads + usize::from(t < total % threads);
        let h = std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || {
                let mut rng =
                    Rng(0x9e37_79b9_7f4a_7c15 ^ (t as u64 + 1).wrapping_mul(0x1234_5678_9abc));
                for i in 0..n {
                    let seed = &seeds[rng.below(seeds.len())];
                    let input = mutate(&mut rng, seed, &seeds);
                    *cur.lock().unwrap() = input.clone();
                    let r = std::panic::catch_unwind(|| run(&input, &internal));
                    match r {
                        Ok(e) => {
                            if e {
                                emitted.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(p) => {
                            let msg = p
                                .downcast_ref::<String>()
                                .cloned()
                                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                                .unwrap_or_default();
                            return Err(format!(
                                "worker {t} input {i} panicked: {msg}\ninput words: {}",
                                hex(&input)
                            ));
                        }
                    }
                    p.store(i + 1, Ordering::Relaxed);
                }
                Ok(())
            })
            .unwrap();
        workers.push((h, progress, current, n));
    }
    let mut last: Vec<(usize, Instant)> = workers.iter().map(|_| (0, Instant::now())).collect();
    while workers.iter().any(|w| !w.0.is_finished()) {
        std::thread::sleep(Duration::from_millis(500));
        for (k, (h, progress, current, n)) in workers.iter().enumerate() {
            let at = progress.load(Ordering::Relaxed);
            if h.is_finished() || at >= *n {
                continue;
            }
            if at != last[k].0 {
                last[k] = (at, Instant::now());
            } else if last[k].1.elapsed() > Duration::from_secs(60) {
                panic!(
                    "worker {k} hung for 60 s on input {at}\ninput words: {}",
                    hex(&current.lock().unwrap())
                );
            }
        }
    }
    for (h, ..) in workers {
        if let Err(e) = h.join().unwrap() {
            panic!("{e}");
        }
    }
    let internal = internal.lock().unwrap();
    println!(
        "MUTATIONS {total} inputs ({} seeds{}): {} emitted AIR, {} internal fallbacks, 0 panics, 0 hangs",
        seeds.len(),
        if with_corpus { ", corpus" } else { "" },
        emitted.load(Ordering::Relaxed),
        internal.len()
    );
    assert!(
        internal.is_empty(),
        "internal fallbacks: {:#?}",
        &internal[..internal.len().min(5)]
    );
}
