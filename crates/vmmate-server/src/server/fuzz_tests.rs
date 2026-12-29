// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Fuzzing the hive parser (`.reg` text, guest-writable files: docs/designs/registry.md,
//! "Security") under an allocation cap. Structure-aware random hives (every value syntax Wine
//! writes: strings with escapes, hex(n) with continuation lines, dword, str(2)/str(7), #time,
//! #class, #link, #arch, @, deep paths, long names) plus byte-level mutations of them. For each
//! input: no panic; the parse's peak heap stays under 64 bytes per input byte + 4 MiB (a guest
//! cannot make the server, which loads the hives before anything runs, balloon); and saving
//! what was parsed, parsing that and saving again gives the same text (save is a fixed point).
//!
//! `VMMATE_HIVE_FUZZ_ITERS` sets the number of inputs (default 2000; the lane ran 40000).

use super::reg::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Heap accounting for the arming thread only (other tests run on other threads).
struct Capped;

thread_local! {
    /// (armed, live bytes, peak live bytes)
    static TRACK: Cell<(bool, isize, isize)> = const { Cell::new((false, 0, 0)) };
}

fn note(delta: isize) {
    let _ = TRACK.try_with(|t| {
        let (armed, live, peak) = t.get();
        if armed {
            let l = live + delta;
            t.set((true, l, peak.max(l)));
        }
    });
}

// SAFETY: forwards to the system allocator; the bookkeeping allocates nothing.
unsafe impl GlobalAlloc for Capped {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        // SAFETY: per GlobalAlloc's contract.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        note(-(l.size() as isize));
        // SAFETY: per GlobalAlloc's contract.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size() as isize);
        // SAFETY: per GlobalAlloc's contract.
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n as isize - l.size() as isize);
        // SAFETY: per GlobalAlloc's contract.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static GLOBAL: Capped = Capped;

fn arm() {
    TRACK.with(|t| t.set((true, 0, 0)));
}

/// Peak live bytes since `arm`.
fn disarm() -> isize {
    TRACK.with(|t| {
        let (_, _, peak) = t.get();
        t.set((false, 0, 0));
        peak
    })
}

const T0: i64 = 133_000_000_000_000_000;

fn casemap() -> Vec<u16> {
    let mut m = vec![0u16; 256];
    let zero_l2 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    let l2_0 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    let zero_l3 = m.len();
    m.extend(std::iter::repeat_n(0u16, 16));
    for e in m.iter_mut().take(256) {
        *e = zero_l2 as u16;
    }
    m[0] = l2_0 as u16;
    for i in 0..16 {
        m[zero_l2 + i] = zero_l3 as u16;
        m[l2_0 + i] = zero_l3 as u16;
    }
    for hi in [4usize, 5] {
        let l3 = m.len();
        m.extend(std::iter::repeat_n(0u16, 16));
        for lo in 0..16 {
            let c = (hi << 4) | lo;
            if (b'A' as usize..=b'Z' as usize).contains(&c) {
                m[l3 + lo] = 32;
            }
        }
        m[l2_0 + hi] = l3 as u16;
    }
    m
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

const NAME_CHARS: &[u8] = b"abcXYZ019 _-.{}\\\"[]=@#:,";

fn name(rng: &mut Rng, max: u64) -> String {
    let n = 1 + rng.below(max);
    let mut s = String::new();
    for _ in 0..n {
        let c = NAME_CHARS[rng.below(NAME_CHARS.len() as u64) as usize];
        match c {
            b'\\' | b'"' => {
                s.push('\\');
                s.push(c as char);
            }
            _ => s.push(c as char),
        }
        if rng.below(40) == 0 {
            s.push_str(["\\x263a", "\\0", "\\n", "\\t", "\\u"][rng.below(5) as usize]);
        }
    }
    s
}

fn hex_bytes(rng: &mut Rng, out: &mut String) {
    let n = rng.below(80);
    let mut col = 10;
    for i in 0..n {
        out.push_str(&format!("{:02x}", rng.below(256)));
        if i + 1 < n {
            out.push(',');
            col += 3;
            if col > 76 {
                out.push_str("\\\n  ");
                col = 2;
            }
        }
    }
}

/// A hive text in Wine's format with random keys and values.
fn hive(rng: &mut Rng, root: &str, links: bool) -> String {
    let mut t = format!("WINE REGISTRY Version 2\n;; All keys relative to {root}\n\n");
    if rng.below(3) == 0 {
        t.push_str(["#arch=win64\n", "#arch=win32\n", "#arch=\n"][rng.below(3) as usize]);
    }
    for _ in 0..1 + rng.below(30) {
        let depth = 1 + rng.below(6);
        let path: Vec<String> = (0..depth)
            .map(|_| name(rng, 12).replace(['\\', '[', ']'], ""))
            .collect();
        t.push_str(&format!(
            "\n[{}] {}\n",
            path.join("\\\\"),
            rng.below(2_000_000_000)
        ));
        if rng.below(2) == 0 {
            t.push_str(&format!("#time={:x}\n", rng.next() >> 8));
        }
        if rng.below(8) == 0 {
            t.push_str(&format!("#class=\"{}\"\n", name(rng, 8)));
        }
        if links && rng.below(12) == 0 {
            t.push_str("#link\n");
        }
        for _ in 0..rng.below(8) {
            let lhs = if rng.below(6) == 0 {
                "@".to_string()
            } else {
                format!("\"{}\"", name(rng, 20))
            };
            let rhs = match rng.below(7) {
                0 => format!("\"{}\"", name(rng, 40)),
                1 => format!("dword:{:08x}", rng.next() as u32),
                2 => format!("str(2):\"{}\"", name(rng, 30)),
                3 => format!("str(7):\"{}\\0{}\\0\"", name(rng, 10), name(rng, 10)),
                4 => {
                    let mut s = "hex:".to_string();
                    hex_bytes(rng, &mut s);
                    s
                }
                5 => {
                    let mut s = format!("hex({:x}):", rng.below(0x1_0000_0000));
                    hex_bytes(rng, &mut s);
                    s
                }
                _ => "hex(6):5c,00,52,00".to_string(),
            };
            t.push_str(&format!("{lhs}={rhs}\n"));
        }
    }
    t
}

const TOKENS: &[&[u8]] = &[
    b"[",
    b"]",
    b"\\",
    b"\"",
    b"@=",
    b"=",
    b"#time=",
    b"#class=",
    b"#link",
    b"#arch=win32",
    b"\n",
    b"\r\n",
    b"\0",
    b",",
    b"hex(",
    b"):",
    b"dword:",
    b"str(7):",
    b"\\\n  ",
    b"\\x",
    b"ffffffff",
    b"\\\\\\\\",
    b"[\\\\]",
    b";",
    b" ",
];

fn mutate(rng: &mut Rng, b: &mut Vec<u8>) {
    for _ in 0..1 + rng.below(6) {
        let i = rng.below(b.len() as u64 + 1) as usize;
        match rng.below(6) {
            0 if i < b.len() => b[i] = rng.next() as u8,
            1 if i < b.len() => {
                let n = (rng.below(64) as usize).min(b.len() - i);
                b.drain(i..i + n);
            }
            2 if i < b.len() => {
                // repeat a slice (long lines, many keys)
                let n = (rng.below(256) as usize).min(b.len() - i);
                let s = b[i..i + n].to_vec();
                for _ in 0..rng.below(8) {
                    b.splice(i..i, s.iter().copied());
                }
            }
            3 => b.truncate(i),
            _ => {
                let tok = TOKENS[rng.below(TOKENS.len() as u64) as usize];
                b.splice(i..i, tok.iter().copied());
            }
        }
    }
}

fn load(texts: [&[u8]; 3]) -> Reg {
    let mut r = Reg::new(casemap(), T0);
    r.init_registry_from(
        &HiveSource::Texts([Some(texts[0]), Some(texts[1]), Some(texts[2])]),
        &w("User\\S-1-5-21-0-0-0-1000"),
        &[0x8664, 0x14c],
        PrefixType::B64,
        None,
        None,
    );
    r
}

fn saved(r: &Reg) -> Vec<Vec<u8>> {
    r.branches
        .iter()
        .map(|b| r.save_all_subkeys(b.key))
        .collect()
}

#[test]
fn hive_parser_fuzz_under_an_allocation_cap() {
    let iters: u64 = std::env::var("VMMATE_HIVE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000);
    let mut rng = Rng(0x5eed_1234_abcd_ef01);
    let (mut worst, mut worst_len, mut keys) = (0f64, 0usize, 0usize);
    for it in 0..iters {
        let mut t = [
            hive(&mut rng, "\\\\Machine", it % 4 != 0).into_bytes(),
            hive(&mut rng, "\\\\User\\\\.Default", it % 4 != 0).into_bytes(),
            hive(&mut rng, "\\\\User\\\\S-1-5-21-0-0-0-1000", it % 4 != 0).into_bytes(),
        ];
        if it % 4 != 0 {
            let f = rng.below(3) as usize;
            mutate(&mut rng, &mut t[f]);
        }
        let len: usize = t.iter().map(|x| x.len()).sum();
        arm();
        let r = load([&t[0], &t[1], &t[2]]);
        let peak = disarm();
        let cap = 64 * len as isize + (4 << 20);
        assert!(
            peak <= cap,
            "input {it}: the parse peaked at {peak} bytes for {len} input bytes (cap {cap})"
        );
        let ratio = peak as f64 / len.max(1) as f64;
        if ratio > worst {
            worst = ratio;
            worst_len = len;
        }
        keys += r.key_count();
        // save is a fixed point: save(parse(save(parse(t)))) == save(parse(t))
        let s1 = saved(&r);
        // (only for well-formed inputs: Wine's parse of garbage is not stable under a save, e.g.
        // a mutated "[]" + "#link" makes the hive's own key a link, which the save keeps and the
        // next load follows; the port reproduces that, the oracle being Wine)
        if s1.len() == 3 && it % 4 == 0 {
            let r2 = load([&s1[0], &s1[1], &s1[2]]);
            let s2 = saved(&r2);
            // (Wine's quirk, kept on purpose: a loaded class keeps the terminator parse_strW
            // counts, so every load and save adds a "\0" to it: #class lines are left out)
            let strip = |t: &[u8]| -> String {
                String::from_utf8_lossy(t)
                    .lines()
                    .filter(|l| !l.starts_with("#class="))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            for (a, b) in s1.iter().zip(&s2) {
                let (a, b) = (strip(a), strip(b));
                if a != b {
                    let d = a
                        .lines()
                        .zip(b.lines())
                        .find(|(x, y)| x != y)
                        .map(|(x, y)| format!("{:.200}\n  vs\n{:.200}", x, y))
                        .unwrap_or_else(|| {
                            let n = a.lines().count().min(b.lines().count());
                            format!(
                                "lengths {} vs {}; first extra line: {:.300} / {:.300}",
                                a.len(),
                                b.len(),
                                a.lines().nth(n).unwrap_or(""),
                                b.lines().nth(n).unwrap_or("")
                            )
                        });
                    if let Some(dir) = std::env::var_os("VMMATE_HIVE_FUZZ_DUMP") {
                        let dir = std::path::PathBuf::from(dir);
                        for (i, x) in t.iter().enumerate() {
                            let _ = std::fs::write(dir.join(format!("in{i}.reg")), x);
                        }
                        let _ = std::fs::write(dir.join("save1.reg"), &a);
                        let _ = std::fs::write(dir.join("save2.reg"), &b);
                    }
                    panic!("input {it}: save -> parse -> save changed the text:\n{d}");
                }
            }
        }
    }
    eprintln!(
        "hive fuzz: {iters} inputs, {keys} keys parsed, peak heap at most {worst:.1} bytes per input byte \
         (an input of {worst_len} bytes)"
    );
}
