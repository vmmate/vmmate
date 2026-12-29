//! The fuzz bodies (the code cargo-fuzz runs from ../../fuzz/fuzz_targets) on fixed seeds, so the
//! host tests keep them compiling and catch a regression of their invariants without libFuzzer.

mod uianim_engine {
    include!("uianim_engine.rs");
}

fn xorshift(seed: &mut u64) -> u8 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed as u8
}

/// Call sequences: op bytes (op % 24) with their arguments; doubles are a table index (< 0xf0)
/// or 0xf0 and eight raw bytes.
fn sequences() -> Vec<Vec<u8>> {
    // ops: 0 new_var, 5 new_board, 6 library transition, 8 interpolator transition,
    // 9 key offset, 11 repeat, 12 hold, 14 schedule, 15 update, 18 abandon, 20 pause/resume
    vec![
        // a variable, a storyboard, a linear transition to 100 over 1 s, schedule, updates
        vec![
            0, 0, 0, 5, 0, 0, 6, 0, 0, 3, 2, 8, 0, 14, 0, 0, 0, 15, 0, 0, 4, 15, 0, 0, 2, 15, 0, 0,
            2,
        ],
        // two storyboards on one variable: the second conflicts (decisions follow)
        vec![
            0, 0, 0, 5, 0, 0, 5, 0, 0, 6, 0, 0, 9, 2, 8, 0, 6, 1, 0, 3, 2, 3, 0, 14, 0, 0, 0, 14,
            1, 0, 0, 2, 15, 0, 0, 2, 14, 1, 0, 0, 1, 15, 0, 0, 23, 15, 0, 0, 23,
        ],
        // key frames and an endless loop, then finish and abandon
        vec![
            0, 0, 0, 5, 0, 0, 9, 0, 0, 0, 2, 6, 0, 0, 5, 2, 8, 0, 4, 0, 0, 11, 0, 0, 0, 1, 0, 14,
            0, 0, 0, 15, 0, 0, 4, 17, 0, 0, 2, 15, 0, 0, 3, 18, 0, 0,
        ],
        // an interpolator transition with an odd duration, hold, pause and resume
        vec![
            0, 0, 1, 5, 0, 0, 8, 0, 0, 0xf0, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f, 2, 4, 3, 0, 12, 0, 0,
            14, 0, 0, 0, 20, 0, 0, 15, 0, 0, 8, 20, 0, 0, 15, 0, 0, 8,
        ],
        // bounds, rounding, smooth stop, shutdown
        vec![
            0, 0, 4, 2, 0, 0, 1, 3, 0, 0, 8, 4, 0, 0, 1, 5, 0, 0, 6, 0, 0, 10, 0, 8, 0, 14, 0, 0,
            0, 15, 0, 0, 4, 21, 0, 0, 23, 0, 0, 0, 15, 0, 0, 2,
        ],
    ]
}

#[test]
fn uianim_engine_seeds() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for s in sequences() {
        uianim_engine::run(&s);
        for n in 0..s.len() {
            uianim_engine::run(&s[..n]);
        }
        for _ in 0..500 {
            let mut x = s.clone();
            for _ in 0..1 + xorshift(&mut seed) % 3 {
                let i = usize::from(xorshift(&mut seed)) % x.len();
                x[i] = xorshift(&mut seed);
            }
            uianim_engine::run(&x);
        }
    }
}

/// The seed corpus for cargo-fuzz: VMMATE_FUZZ_SEEDS=<dir> writes <dir>/<target>/<n>.
#[test]
fn write_seeds() {
    let Some(dir) = std::env::var_os("VMMATE_FUZZ_SEEDS") else {
        return;
    };
    let d = std::path::Path::new(&dir).join("uianim_engine");
    std::fs::create_dir_all(&d).unwrap();
    for (i, s) in sequences().iter().enumerate() {
        std::fs::write(d.join(format!("seed-{i}")), s).unwrap();
    }
}
