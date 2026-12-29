//! The fuzz bodies (the code cargo-fuzz runs from ../../fuzz/fuzz_targets) on fixed seeds, so the
//! host tests keep them compiling and catch a regression of their invariants without libFuzzer.

mod coremsg_logic {
    include!("coremsg_logic.rs");
}

fn xorshift(seed: &mut u64) -> u8 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as u8
}

fn sequences() -> Vec<Vec<u8>> {
    let mut opts = vec![11u8];
    opts.extend_from_slice(&12i32.to_le_bytes());
    opts.extend_from_slice(&1i32.to_le_bytes());
    opts.extend_from_slice(&2i32.to_le_bytes());
    opts.extend_from_slice(&160_001i64.to_le_bytes());
    opts.push(30);
    opts.extend(std::iter::repeat_n(0u8, 30));
    vec![
        // enqueue at each priority, run, fail a post, shut down with work left
        vec![0, 0, 0, 1, 1, 2, 0, 3, 2, 3, 0, 0, 4, 5, 6, 0, 0, 4],
        // an odd priority value, handlers added and removed
        vec![
            0, 3, 5, 0, 0, 0, 7, 7, 7, 8, 1, 8, 0xff, 1, 0, 0, 0, 0, 0, 0, 0, 9, 0, 9, 1,
        ],
        // the thread map
        vec![
            10, 7, 0, 10, 7, 0, 10, 7, 2, 10, 7, 1, 10, 7, 0, 10, 3, 0, 10, 3, 1,
        ],
        opts,
    ]
}

#[test]
fn coremsg_logic_seeds() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for s in sequences() {
        coremsg_logic::run(&s);
        for n in 0..s.len() {
            coremsg_logic::run(&s[..n]);
        }
        for _ in 0..500 {
            let mut x = s.clone();
            let i = usize::from(xorshift(&mut seed)) % x.len();
            x[i] = xorshift(&mut seed);
            coremsg_logic::run(&x);
        }
    }
}

/// The seed corpus for cargo-fuzz: VMMATE_FUZZ_SEEDS=<dir> writes <dir>/<target>/<n>.
#[test]
fn write_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_FUZZ_SEEDS") else {
        return;
    };
    let d = std::path::Path::new(&dir).join("coremsg_logic");
    std::fs::create_dir_all(&d).unwrap();
    for (i, s) in sequences().iter().enumerate() {
        std::fs::write(d.join(format!("seed-{i}")), s).unwrap();
    }
}
