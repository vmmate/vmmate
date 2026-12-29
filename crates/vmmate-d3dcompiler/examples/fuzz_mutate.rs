//! A coverage-free mutation fuzzer for targets libFuzzer cannot build for: the i686 Windows DLL
//! build under wine32, where `usize` is 32 bits (wrap-around bugs hide on x86_64).
//! It mutates a seed corpus (the x86_64 libFuzzer corpus) and runs one target until the time
//! is up. Build with overflow checks and debug assertions on, e.g.
//! `CARGO_PROFILE_RELEASE_OVERFLOW_CHECKS=true CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true
//! cargo build --release --example fuzz_mutate --target i686-pc-windows-gnu`, then
//! `wine fuzz_mutate.exe <reflect|blob|preprocess|cache|disasm> <seconds> <out-dir> <corpus-dir>...`.
//! A panic or a hang (one input running over 10 s) writes the input to `<out-dir>/crash-*` or
//! `<out-dir>/hang-*` and exits non-zero.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vmmate_d3dcompiler::container::{self, Chunk};
use vmmate_d3dcompiler::preprocess::{Includer, preprocess};
use vmmate_d3dcompiler::{api, compress, parts, reflect};

static CURRENT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static DONE: AtomicU64 = AtomicU64::new(0);

struct Pieces<'a>(Vec<&'a [u8]>);

impl Includer for Pieces<'_> {
    fn open(&mut self, _: bool, name: &[u8], _: usize) -> Option<(Vec<u8>, usize)> {
        let k = name
            .first()
            .map_or(0, |&c| usize::from(c) % (self.0.len() + 1));
        self.0.get(k).map(|p| (p.to_vec(), k + 1))
    }
    fn close(&mut self, _: usize) {}
}

fn run(target: &str, data: &[u8]) {
    match target {
        "reflect" => {
            let _ = reflect::parse(data);
            for ver in [43, 47] {
                if let Ok(r) = api::reflect(
                    ver,
                    Some(data),
                    Some(vmmate_d3dcompiler::com::IID_ID3D11SHADERREFLECTION),
                ) {
                    // SAFETY: the object api::reflect just made, never shared.
                    drop(unsafe { Box::from_raw(r) });
                }
            }
        }
        "blob" => {
            let Some((&sel, data)) = data.split_first() else {
                return;
            };
            let (part, flags) = (u32::from(sel & 0x0f), u32::from(sel >> 4));
            for ver in [43, 47] {
                let _ = parts::get_part(ver, Some(data), part, flags);
                let _ = parts::strip(ver, Some(data), flags);
                let _ =
                    parts::set_part(ver, Some(data), part, flags, Some(&data[..data.len() / 2]));
            }
            let _ = compress::decompress(data);
            let shaders: Vec<&[u8]> = data.split(|&b| b == 0xff).collect();
            let set =
                compress::compress(&shaders, compress::KEEP_ALL_PARTS).expect("within limits");
            assert_eq!(
                compress::decompress(&set).expect("round trip").len(),
                shaders.len()
            );
        }
        "cache" => vmmate_d3dcompiler::cache::fuzz::cache(data),
        "disasm" => vmmate_d3dcompiler::cache::fuzz::disasm(data),
        _ => {
            let mut p = data.split(|&b| b == 0);
            let main = p.next().unwrap_or_default();
            let mut inc = Pieces(p.collect());
            let _ = preprocess(
                main,
                b"fuzz.hlsl",
                &[(b"A".to_vec(), b"1".to_vec())],
                &mut inc,
            );
        }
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

const WORDS: [u32; 10] = [
    0,
    1,
    0x7f,
    0x80,
    0xff,
    0xffff,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_fffe,
    0xffff_ffff,
];
const TEXT: [&[u8]; 12] = [
    b"#define ",
    b"#include \"a\"\n",
    b"#if ",
    b"#endif\n",
    b"##",
    b"#line ",
    b"(",
    b")",
    b",",
    b"__VA_ARGS__",
    b"defined(",
    b"\n",
];

fn mutate(rng: &mut Rng, v: &mut Vec<u8>, corpus: &[Vec<u8>]) {
    for _ in 0..1 + rng.below(4) {
        let len = v.len();
        match rng.below(9) {
            // a CUSTOMDATA (opcode 0x35) length word set to a wrapping value
            8 if len >= 8 => {
                let at: Vec<usize> = (0..len / 4 - 1)
                    .map(|w| w * 4)
                    .filter(|&o| v[o] == 0x35 && v[o + 1] & 0x07 == 0)
                    .collect();
                if !at.is_empty() {
                    let o = at[rng.below(at.len())] + 4;
                    let w: [u32; 5] = [
                        0xffff_ffff,
                        0xffff_fffe,
                        0xffff_fffd,
                        0x8000_0000,
                        0x7fff_ffff,
                    ];
                    v[o..o + 4].copy_from_slice(&w[rng.below(w.len())].to_le_bytes());
                }
            }
            0 if len > 0 => {
                let i = rng.below(len);
                v[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                v[i] = [0, 0xff, 0x7f, 0x80, 1][rng.below(5)];
            }
            2 if len >= 4 => {
                let i = rng.below(len - 3) & !3;
                v[i..i + 4].copy_from_slice(&WORDS[rng.below(WORDS.len())].to_le_bytes());
            }
            3 if len > 0 => {
                let i = rng.below(len);
                let n = rng.below((len - i).min(64)) + 1;
                v.drain(i..i + n);
            }
            4 if len > 0 => {
                let i = rng.below(len);
                let n = rng.below((len - i).min(64)) + 1;
                let piece = v[i..i + n].to_vec();
                let at = rng.below(len + 1);
                v.splice(at..at, piece);
            }
            5 => {
                let other = &corpus[rng.below(corpus.len())];
                if !other.is_empty() {
                    let i = rng.below(other.len());
                    let n = rng.below((other.len() - i).min(256)) + 1;
                    let at = rng.below(len + 1);
                    v.splice(at..at, other[i..i + n].iter().copied());
                }
            }
            6 => {
                let at = rng.below(len + 1);
                v.splice(at..at, TEXT[rng.below(TEXT.len())].iter().copied());
            }
            _ => {
                let at = rng.below(len + 1);
                v.splice(at..at, WORDS[rng.below(WORDS.len())].to_le_bytes());
            }
        }
    }
    v.truncate(1 << 16);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let target = args[1].clone();
    let secs: u64 = args[2].parse().expect("seconds");
    let out = std::path::PathBuf::from(&args[3]);
    let mut corpus: Vec<Vec<u8>> = Vec::new();
    for dir in &args[4..] {
        for e in std::fs::read_dir(dir).expect("corpus dir").flatten() {
            if let Ok(b) = std::fs::read(e.path()) {
                corpus.push(b);
            }
        }
    }
    if target == "reflect" {
        // i686 hang regression: a 1-word instruction, then CUSTOMDATA of length 0xFFFFFFFF
        let words: [u32; 7] = [
            0x0005_0050,
            7,
            0x0100_003e,
            0x35,
            0xffff_ffff,
            0x0100_003e,
            0,
        ];
        let shex: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        corpus.push(container::build(&[Chunk {
            tag: *b"SHEX",
            data: &shex,
        }]));
    }
    if corpus.is_empty() {
        corpus.push(Vec::new());
    }
    let dump = {
        let out = out.clone();
        move |kind: &str| {
            let data = CURRENT.lock().map(|g| g.clone()).unwrap_or_default();
            let p = out.join(format!("{kind}-{}", DONE.load(Ordering::Relaxed)));
            let _ = std::fs::write(&p, data);
            eprintln!("{kind}: input written to {}", p.display());
        }
    };
    let on_panic = dump.clone();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        on_panic("crash");
        prev(info);
    }));
    std::thread::spawn(move || {
        let mut last = u64::MAX;
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let now = DONE.load(Ordering::Relaxed);
            if now == last {
                dump("hang");
                std::process::exit(3);
            }
            last = now;
        }
    });
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(std::process::id()));
    let start = Instant::now();
    let deadline = Duration::from_secs(secs);
    for c in &corpus {
        *CURRENT.lock().expect("lock") = c.clone();
        run(&target, c);
        DONE.fetch_add(1, Ordering::Relaxed);
    }
    while start.elapsed() < deadline {
        let mut v = corpus[rng.below(corpus.len())].clone();
        mutate(&mut rng, &mut v, &corpus);
        CURRENT.lock().expect("lock").clone_from(&v);
        run(&target, &v);
        DONE.fetch_add(1, Ordering::Relaxed);
    }
    println!(
        "{target}: {} runs in {} s over {} seeds, usize {} bits, no crash, no hang",
        DONE.load(Ordering::Relaxed),
        start.elapsed().as_secs(),
        corpus.len(),
        usize::BITS
    );
}
