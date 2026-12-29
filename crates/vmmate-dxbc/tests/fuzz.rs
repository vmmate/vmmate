//! The translator runs on untrusted bytecode inside the executor (panic = abort), so
//! it must return Ok or Err for any input, never panic. Deterministic fuzzing: seeds
//! are the catalog, the opcode probes and the (optional) real corpus; mutations flip
//! bits, overwrite tokens with random / boundary values, truncate and splice, then fix
//! the container checksum so the input reaches the decoder and translator.
//!
//! `VMMATE_FUZZ_ITERS` raises the iteration count for longer local runs.

mod shaders;

use vmmate_dxbc::Container;
use vmmate_dxbc::msl::{Options, tess, translate, translate_with};

/// xorshift64*: deterministic, dependency-free.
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

fn seeds() -> Vec<Vec<u8>> {
    let mut s: Vec<Vec<u8>> = shaders::all().into_iter().map(|(_, b)| b).collect();
    for op in vmmate_dxbc::opcodes::OPCODES.iter() {
        if let shaders::probe::Probe::Shader(b) = shaders::probe::probe(op) {
            s.push(b);
        }
    }
    // the VMMATE_DXBC_NEXT classes: append / consume counters, isoline stages
    s.push(shaders::cs::append_consume());
    s.extend([
        shaders::iso::vs(),
        shaders::iso::hs(1, 2, 3, 16.0),
        shaders::iso::hs(1, 2, 4, 64.0),
        shaders::iso::ds(1),
    ]);
    s.extend(
        vmmate_dxbc::tests_support::corpus()
            .into_iter()
            .map(|(_, b)| b),
    );
    s
}

/// Recompute the DXBC checksum and total size (so mutations reach the translator).
fn fix_container(b: &mut [u8]) {
    if b.len() < 32 {
        return;
    }
    let len = b.len() as u32;
    b[24..28].copy_from_slice(&len.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&b[20..]);
    b[4..20].copy_from_slice(&sum);
}

/// Byte range of the program chunk payload, if any.
fn program_range(b: &[u8]) -> Option<(usize, usize)> {
    let c = Container::parse(b).ok()?;
    let p = c.program()?;
    let start = p.as_ptr() as usize - b.as_ptr() as usize;
    Some((start, start + p.len()))
}

const BOUNDARY: [u32; 10] = [
    0,
    1,
    3,
    4,
    0x7f,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
];

fn mutate(rng: &mut Rng, seed: &[u8], all: &[Vec<u8>]) -> Vec<u8> {
    let mut b = seed.to_vec();
    // mostly target the program chunk; sometimes the whole container (signatures)
    let (lo, hi) = match program_range(&b) {
        Some(r) if rng.below(4) != 0 => r,
        _ => (32.min(b.len()), b.len()),
    };
    if hi <= lo + 4 {
        return b;
    }
    for _ in 0..1 + rng.below(4) {
        let word = lo + (rng.below((hi - lo) / 4)) * 4;
        match rng.below(7) {
            0 => {
                let bit = rng.below(32);
                let w = u32::from_le_bytes(b[word..word + 4].try_into().unwrap()) ^ (1 << bit);
                b[word..word + 4].copy_from_slice(&w.to_le_bytes());
            }
            1 => {
                let v = BOUNDARY[rng.below(BOUNDARY.len())];
                b[word..word + 4].copy_from_slice(&v.to_le_bytes());
            }
            2 => {
                let v = rng.next() as u32;
                b[word..word + 4].copy_from_slice(&v.to_le_bytes());
            }
            3 => {
                // small token-ish values: lengths, register numbers, operand types
                let v = rng.below(64) as u32;
                b[word] = v as u8;
            }
            4 => {
                // splice a word from another seed's program
                let other = &all[rng.below(all.len())];
                if other.len() >= 4 {
                    let at = rng.below(other.len() / 4) * 4;
                    let w: [u8; 4] = other[at..at + 4].try_into().unwrap();
                    b[word..word + 4].copy_from_slice(&w);
                }
            }
            5 => {
                // opcode byte of a random token
                b[word] = rng.below(256) as u8;
                b[word + 1] = (b[word + 1] & 0xf8) | rng.below(8) as u8;
            }
            _ => {
                // truncate the program (keeping the header-declared length)
                let cut = word.max(lo + 8);
                b.truncate(cut);
                break;
            }
        }
    }
    fix_container(&mut b);
    b
}

#[test]
fn translate_never_panics_on_mutated_bytecode() {
    let seeds = seeds();
    let iters: usize = std::env::var("VMMATE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut ok, mut err) = (0usize, 0usize);
    // record the location instead of printing: a panic is reported with its input below
    static WHERE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    std::panic::set_hook(Box::new(|info| {
        if let (Some(l), Ok(mut w)) = (info.location(), WHERE.lock()) {
            *w = l.to_string();
        }
    }));
    for i in 0..iters {
        let seed = &seeds[rng.below(seeds.len())];
        let input = mutate(&mut rng, seed, &seeds);
        let next = Options {
            append_consume: true,
            ..Default::default()
        };
        let run = || {
            let r = translate(&input);
            let _ = translate_with(&input, next);
            let _ = tess::describe_with(&input, true);
            r
        };
        match std::panic::catch_unwind(run) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(_)) => err += 1,
            Err(p) => {
                let _ = std::panic::take_hook();
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                let words: Vec<String> = input
                    .chunks(4)
                    .map(|c| {
                        format!(
                            "{:#010x}",
                            u32::from_le_bytes([
                                c[0],
                                c[1],
                                c.get(2).copied().unwrap_or(0),
                                c.get(3).copied().unwrap_or(0)
                            ])
                        )
                    })
                    .collect();
                let at = WHERE.lock().map(|w| w.clone()).unwrap_or_default();
                panic!(
                    "iteration {i}: translate panicked at {at}: {msg}\ninput words: {}",
                    words.join(" ")
                );
            }
        }
    }
    let _ = std::panic::take_hook();
    eprintln!("{iters} mutated inputs: {ok} translated, {err} rejected, 0 panics");
}

/// Writes the seeds to `VMMATE_FUZZ_SEED_DIR` (a cargo-fuzz corpus for fuzz/ dxbc_msl:
/// `cargo test -p vmmate-dxbc --test fuzz -- --ignored write_seeds`).
#[test]
#[ignore = "writes files; run by hand to seed a cargo-fuzz corpus"]
fn write_seeds() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("VMMATE_FUZZ_SEED_DIR").expect("VMMATE_FUZZ_SEED_DIR"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    for (i, s) in seeds().iter().enumerate() {
        std::fs::write(dir.join(format!("seed-{i:04}.dxbc")), s).unwrap();
    }
}

#[test]
fn translate_never_panics_on_random_containers() {
    let mut rng = Rng(42);
    for _ in 0..2_000 {
        let n = 32 + rng.below(512);
        let mut b: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        b[0..4].copy_from_slice(b"DXBC");
        fix_container(&mut b);
        let _ = translate(&b);
    }
}
