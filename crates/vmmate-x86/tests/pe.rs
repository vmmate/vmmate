//! Phase-1 milestone: real compiler output end to end through the emulator API.
//! - leaf.bin: a statically linked x86-64 Windows-ABI leaf function (raw .text blob, no OS);
//!   checked against a Rust model and against Rosetta running the same bytes.
//! - compute.dll: a tiny x86-64 PE (mingw, no CRT, no imports) mapped and relocated by
//!   `vmmate_x86::pe`, its exports called with the Windows x64 convention.
//!
//! Both run in the interpreter and the JIT (every TSO strategy).

use vmmate_x86::jit::{Config, Tso};
use vmmate_x86::pe::Image;
use vmmate_x86::testkit::{self, Oracle, Snap};
use vmmate_x86::{Arg, CpuState, Emulator, Mode};

const LEAF: &[u8] = include_bytes!("../fixtures/leaf.bin");
const COMPUTE: &[u8] = include_bytes!("../fixtures/compute.dll");

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        (
            "jit-acqrel",
            Mode::Jit,
            Config {
                tso: Tso::AcqRel,
                ..Config::default()
            },
        ),
        (
            "jit-nolink",
            Mode::Jit,
            Config {
                link: false,
                thread_jumps: false,
                ..Config::default()
            },
        ),
    ]
}

/// Rust model of fixtures/leaf.c.
fn leaf_model(p: &[u8], mut k: u32) -> u64 {
    let mut crc = 0xffff_ffffu32;
    for &b in p {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc = !crc;
    let c = crc as u64;
    let m = [c, 1, 2, 3, c >> 8, 5, 6, 7, c >> 16];
    let mut r = [1u64, 0, 0, 0, 1, 0, 0, 0, 1];
    while k > 0 {
        k -= 1;
        let mut t = [0u64; 9];
        for i in 0..3 {
            for j in 0..3 {
                t[3 * i + j] = r[3 * i]
                    .wrapping_mul(m[j])
                    .wrapping_add(r[3 * i + 1].wrapping_mul(m[3 + j]))
                    .wrapping_add(r[3 * i + 2].wrapping_mul(m[6 + j]));
            }
        }
        r = t;
    }
    let mut h = 0u64;
    for x in r {
        h = (h ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    h
}

struct Stack(Vec<u8>);
impl Stack {
    fn new() -> Self {
        Stack(vec![0u8; 1 << 20])
    }
    fn top(&self) -> u64 {
        self.0.as_ptr() as u64 + self.0.len() as u64
    }
}

#[test]
fn leaf_blob_matches_model_and_rosetta() {
    let _g = testkit::lock();
    let w = testkit::window();
    let input: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
    let want = leaf_model(&input, 25);
    // SAFETY: window owned under the lock.
    unsafe {
        std::ptr::copy_nonoverlapping(LEAF.as_ptr(), w.code as *mut u8, LEAF.len());
        std::ptr::copy_nonoverlapping(input.as_ptr(), w.data as *mut u8, input.len());
    }
    for (name, mode, cfg) in modes() {
        let mut emu = Emulator::with_config(mode, cfg);
        let mut cpu = CpuState::new();
        let st = Stack::new();
        // SAFETY: code, input and stack are mapped.
        let got = unsafe {
            emu.call_win64(
                &mut cpu,
                w.code,
                &[w.data, input.len() as u64, 25],
                st.top(),
            )
        };
        assert_eq!(got, Ok(want), "{name}");
    }
    // Rosetta runs the very same bytes (return lands on the oracle's exit stub).
    if let Some(mut o) = Oracle::start() {
        let data_len = 0x4000;
        let mut data = vec![0u8; data_len];
        data[..input.len()].copy_from_slice(&input);
        let rsp = w.data + data_len as u64 - 0x100;
        let ret = w.code + LEAF.len() as u64;
        data[data_len - 0x100..data_len - 0xf8].copy_from_slice(&ret.to_le_bytes());
        let mut s = Snap {
            rflags: 0x202,
            mxcsr: 0x1f80,
            ..Snap::default()
        };
        s.gpr[4] = rsp;
        s.gpr[1] = w.data;
        s.gpr[2] = input.len() as u64;
        s.gpr[8] = 25;
        let (snap, _) = o.run(LEAF, &data, &s).expect("leaf faulted under Rosetta");
        assert_eq!(snap.gpr[0], want, "Rosetta");
    } else {
        eprintln!("SKIP Rosetta half: oracle not available");
    }
}

fn collatz_best(limit: u32) -> u32 {
    let (mut best, mut best_len) = (1, 0);
    for s in 1..limit {
        let (mut v, mut len) = (s as u64, 0u32);
        while v != 1 {
            v = if v & 1 != 0 { 3 * v + 1 } else { v >> 1 };
            len += 1;
        }
        if len > best_len {
            best_len = len;
            best = s;
        }
    }
    best
}

fn dispatch(seed: u64, rounds: u32) -> u64 {
    let mut v = seed;
    for i in 0..rounds {
        let b = (i + 1) as u64;
        v = match (v >> 7) & 3 {
            0 => v.wrapping_add(b),
            1 => v.wrapping_mul(b),
            2 => v ^ b,
            _ => v.rotate_left((b & 63) as u32),
        };
    }
    v
}

#[test]
fn pe_exports_run_end_to_end() {
    let img = Image::load(COMPUTE, |imp| {
        panic!("compute.dll has no imports, got {imp:?}")
    })
    .expect("load compute.dll");
    assert_ne!(img.base, 0x1_8000_0000, "test wants a relocated image");
    let names: Vec<String> = img
        .exports()
        .map(|(n, _)| String::from_utf8_lossy(n).into_owned())
        .collect();
    for n in [
        "fnv1a",
        "dot",
        "series",
        "collatz_best",
        "dispatch",
        "sort_sum",
    ] {
        assert!(
            names.iter().any(|x| x == n),
            "missing export {n}: {names:?}"
        );
    }
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i * 31 + 7) as u8).collect();
    let fnv = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    let a: Vec<i32> = (0..1000).map(|i| i * 3 - 1500).collect();
    let b: Vec<i32> = (0..1000).map(|i| 7 - i * 5).collect();
    let dotv: i64 = a.iter().zip(&b).map(|(x, y)| *x as i64 * *y as i64).sum();
    let series = |x: f64, n: i32| {
        (0..n)
            .rev()
            .fold(0.0f64, |r, k| r * x + 1.0 / (k + 1) as f64)
    };
    for (name, mode, cfg) in modes() {
        let mut emu = Emulator::with_config(mode, cfg);
        let st = Stack::new();
        let call = |emu: &mut Emulator, f: &str, args: &[Arg]| -> CpuState {
            let mut cpu = CpuState::new();
            let fa = img.export(f).unwrap();
            // SAFETY: the image, the arguments' buffers and the stack are mapped.
            unsafe { emu.call(&mut cpu, fa, args, st.top()) }
                .unwrap_or_else(|e| panic!("{name} {f}: {e:?}"));
            cpu
        };
        let c = call(
            &mut emu,
            "fnv1a",
            &[
                Arg::Int(bytes.as_ptr() as u64),
                Arg::Int(bytes.len() as u64),
            ],
        );
        assert_eq!(c.gpr[0], fnv, "{name} fnv1a");
        let c = call(
            &mut emu,
            "dot",
            &[
                Arg::Int(a.as_ptr() as u64),
                Arg::Int(b.as_ptr() as u64),
                Arg::Int(1000),
            ],
        );
        assert_eq!(c.gpr[0] as i64, dotv, "{name} dot");
        let c = call(&mut emu, "series", &[Arg::F64(0.75), Arg::Int(40)]);
        assert_eq!(
            f64::from_bits(c.xmm[0][0]),
            series(0.75, 40),
            "{name} series"
        );
        let c = call(&mut emu, "collatz_best", &[Arg::Int(3000)]);
        assert_eq!(c.gpr[0] as u32, collatz_best(3000), "{name} collatz");
        let c = call(
            &mut emu,
            "dispatch",
            &[Arg::Int(0x1234_5678_9abc_def1), Arg::Int(500)],
        );
        assert_eq!(
            c.gpr[0],
            dispatch(0x1234_5678_9abc_def1, 500),
            "{name} dispatch (relocated table)"
        );
        let mut arr: Vec<i32> = (0..300).map(|i| ((i * 7919) % 1000) - 500).collect();
        let mut sorted = arr.clone();
        sorted.sort();
        let h = sorted.iter().fold(0u64, |h, &x| {
            h.wrapping_mul(31).wrapping_add(x as u32 as u64)
        });
        let c = call(
            &mut emu,
            "sort_sum",
            &[Arg::Int(arr.as_mut_ptr() as u64), Arg::Int(300)],
        );
        assert_eq!(c.gpr[0], h, "{name} sort_sum");
        assert_eq!(arr, sorted, "{name} sorted in place");
        if let Some(stats) = emu.jit_stats() {
            eprintln!("{name}: {stats:?}");
        }
    }
}
