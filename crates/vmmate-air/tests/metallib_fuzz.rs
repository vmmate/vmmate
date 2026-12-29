//! The metallib parser on hostile input: every pinned golden metallib, then seeded mutations of
//! them (bit flips, byte overwrites with boundary values, truncations, splices) through the
//! shared fuzz body. Debug builds run with overflow checks, so an arithmetic overflow panics here.

mod common;

#[path = "fuzz_bodies/metallib.rs"]
mod body;

use common::Rng;

fn seeds() -> Vec<Vec<u8>> {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let mut v: Vec<Vec<u8>> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "metallib"))
        .map(|e| std::fs::read(e.path()).unwrap())
        .collect();
    v.sort();
    assert!(v.len() >= 4, "golden metallibs missing");
    v
}

#[test]
fn seeds_parse() {
    for s in seeds() {
        assert!(vmmate_air::metallib::parse(&s).is_ok());
        body::run(&s);
    }
}

#[test]
fn mutations_never_panic() {
    let seeds = seeds();
    let mut r = Rng(0x5eed_a170 ^ 0x0123_4567_89ab_cdef);
    let specials: [u64; 8] = [0, 1, 0x7f, 0x80, 0xff, 0xffff, 0xffff_ffff, u64::MAX];
    for _ in 0..20_000 {
        let mut d = seeds[r.below(seeds.len() as u64) as usize].clone();
        for _ in 0..1 + r.below(4) {
            if d.is_empty() {
                break;
            }
            let at = r.below(d.len() as u64) as usize;
            match r.below(5) {
                0 => d[at] ^= 1 << r.below(8),
                1 => {
                    // overwrite a header-sized field with a boundary value
                    let v = specials[r.below(8) as usize].to_le_bytes();
                    let n = [1usize, 2, 4, 8][r.below(4) as usize];
                    for (k, b) in v.iter().take(n).enumerate() {
                        if let Some(x) = d.get_mut(at + k) {
                            *x = *b;
                        }
                    }
                }
                2 => d.truncate(at),
                3 => {
                    let other = &seeds[r.below(seeds.len() as u64) as usize];
                    let from = r.below(other.len() as u64) as usize;
                    let len = r.below(64) as usize;
                    let chunk: Vec<u8> = other.iter().skip(from).take(len).copied().collect();
                    d.splice(at..at, chunk);
                }
                _ => d[at] = r.next() as u8,
            }
        }
        body::run(&d);
    }
}
