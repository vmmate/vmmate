//! Decoder tests against reference streams produced by an independent encoder (liblzma via
//! `tests/data/gen_vectors.py`), plus deterministic hostile-input fuzzing of every decoder.

use std::io::Read;

use crate::bcj2::Bcj2Reader;
use crate::crc32::crc32;
use crate::filters::{BcjX86, Delta, FilterReader};
use crate::lzma::{Lzma2Reader, LzmaReader};

const TEXT: &[u8] = include_bytes!("../tests/data/text.bin");
const TEXT_LZMA: [(&[u8], u8); 3] = [
    (
        include_bytes!("../tests/data/text_lc3lp0pb2.lzma"),
        3 + 45 * 2,
    ),
    (include_bytes!("../tests/data/text_lc0lp2pb0.lzma"), 9 * 2),
    (
        include_bytes!("../tests/data/text_lc4lp0pb4.lzma"),
        4 + 45 * 4,
    ),
];
const BIG_LZMA2: &[u8] = include_bytes!("../tests/data/big.lzma2");
const X86_LZMA2: &[u8] = include_bytes!("../tests/data/x86.bcj.lzma2");
const DELTA_LZMA2: &[u8] = include_bytes!("../tests/data/delta4.lzma2");
const MAX_DICT: u64 = 1 << 30;

fn lzma_props(pb_byte: u8, dict: u32) -> Vec<u8> {
    let mut p = vec![pb_byte];
    p.extend_from_slice(&dict.to_le_bytes());
    p
}

/// Read everything with an awkward buffer size to exercise resumable decoding.
fn drain(mut r: impl Read, chunk: usize) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; chunk];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

#[test]
fn lzma_decodes_reference_streams() {
    for (stream, pbyte) in TEXT_LZMA {
        for chunk in [1usize, 7, 4096, 1 << 20] {
            let r = LzmaReader::new(
                stream,
                &lzma_props(pbyte, 1 << 16),
                TEXT.len() as u64,
                MAX_DICT,
            )
            .unwrap();
            assert_eq!(
                drain(r, chunk).unwrap(),
                TEXT,
                "props {pbyte} chunk {chunk}"
            );
        }
    }
}

#[test]
fn lzma_window_smaller_than_data_still_decodes() {
    // dict 4 KiB (the minimum window) < 8978 bytes of text: exercises window wrap-around.
    // The encoder used a 64 KiB dictionary, so distances beyond 4 KiB must be rejected —
    // or, if the stream never uses them, decode exactly. Either way: no panic, no garbage.
    let (stream, pbyte) = TEXT_LZMA[0];
    let r = LzmaReader::new(
        stream,
        &lzma_props(pbyte, 4096),
        TEXT.len() as u64,
        MAX_DICT,
    )
    .unwrap();
    match drain(r, 1000) {
        Ok(v) => assert_eq!(v, TEXT),
        Err(e) => assert!(e.to_string().contains("distance"), "{e}"),
    }
}

#[test]
fn lzma_end_marker_before_declared_size_is_an_error() {
    let (stream, pbyte) = TEXT_LZMA[0];
    let r = LzmaReader::new(
        stream,
        &lzma_props(pbyte, 1 << 16),
        TEXT.len() as u64 + 10,
        MAX_DICT,
    )
    .unwrap();
    let e = drain(r, 4096).unwrap_err();
    assert!(e.to_string().contains("end marker"), "{e}");
}

#[test]
fn lzma_truncated_input_is_an_error() {
    let (stream, pbyte) = TEXT_LZMA[0];
    for cut in [0usize, 1, 5, 100, stream.len() / 2, stream.len() - 8] {
        let r = LzmaReader::new(
            &stream[..cut],
            &lzma_props(pbyte, 1 << 16),
            TEXT.len() as u64,
            MAX_DICT,
        )
        .unwrap();
        assert!(drain(r, 4096).is_err(), "cut {cut}");
    }
}

#[test]
fn lzma_dictionary_limit_enforced() {
    let (stream, pbyte) = TEXT_LZMA[0];
    let r = LzmaReader::new(stream, &lzma_props(pbyte, 1 << 30), 1 << 30, 1 << 20);
    assert!(r.is_err());
    // Window is capped by the unpack size, so a huge dict for a small stream is fine.
    assert!(
        LzmaReader::new(
            stream,
            &lzma_props(pbyte, 1 << 30),
            TEXT.len() as u64,
            1 << 20
        )
        .is_ok()
    );
    assert!(
        LzmaReader::new(stream, &[225, 0, 0, 1, 0], 10, MAX_DICT).is_err(),
        "bad lc/lp/pb"
    );
}

#[test]
fn lzma2_decodes_multi_chunk_reference_stream() {
    for chunk in [997usize, 1 << 16, 1 << 22] {
        let r = Lzma2Reader::new(BIG_LZMA2, &[16], 2_658_800, MAX_DICT).unwrap();
        let out = drain(r, chunk).unwrap();
        assert_eq!(
            (out.len(), crc32(&out)),
            (2_658_800, 0x13db_7b32),
            "chunk {chunk}"
        );
    }
}

#[test]
fn lzma2_truncation_and_overlong_declared_size() {
    let r = Lzma2Reader::new(
        &BIG_LZMA2[..BIG_LZMA2.len() / 2],
        &[16],
        2_658_800,
        MAX_DICT,
    )
    .unwrap();
    assert!(drain(r, 1 << 16).is_err());
    let r = Lzma2Reader::new(BIG_LZMA2, &[16], 2_658_801, MAX_DICT).unwrap();
    assert!(drain(r, 1 << 16).is_err());
    assert!(Lzma2Reader::new(BIG_LZMA2, &[41], 10, MAX_DICT).is_err());
}

#[test]
fn bcj_x86_matches_liblzma() {
    let lz = Lzma2Reader::new(X86_LZMA2, &[16], 30_000, MAX_DICT).unwrap();
    let out = drain(FilterReader::new(lz, BcjX86::new(false, 0)), 333).unwrap();
    assert_eq!((out.len(), crc32(&out)), (30_000, 0xdf48_a835));
}

#[test]
fn delta_matches_liblzma() {
    let lz = Lzma2Reader::new(DELTA_LZMA2, &[16], 32_000, MAX_DICT).unwrap();
    let out = drain(FilterReader::new(lz, Delta::new(false, 4)), 1000).unwrap();
    assert_eq!((out.len(), crc32(&out)), (32_000, 0x061d_6d41));
}

/// A tiny BCJ2 range encoder, used only to build test streams.
struct RcEnc {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl RcEnc {
    fn new() -> Self {
        RcEnc {
            low: 0,
            range: 0xFFFF_FFFF,
            cache: 0,
            cache_size: 1,
            out: Vec::new(),
        }
    }
    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let carry = (self.low >> 32) as u8;
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add(carry));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low >> 24) & 0xFF) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }
    fn bit(&mut self, p: &mut u16, bit: u32) {
        let bound = (self.range >> 11) * (*p as u32);
        if bit == 0 {
            self.range = bound;
            *p += (2048 - *p) >> 5;
        } else {
            self.low += bound as u64;
            self.range -= bound;
            *p -= *p >> 5;
        }
        while self.range < (1 << 24) {
            self.range <<= 8;
            self.shift_low();
        }
    }
    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        self.out
    }
}

/// Encode x86 code into the four BCJ2 streams, converting every E8/E9/Jcc whose target
/// is "plausible" (here: every one whose 4 bytes are fully present), like 7-Zip does.
fn bcj2_encode(data: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
    let (mut main, mut call, mut jump) = (Vec::new(), Vec::new(), Vec::new());
    let mut rc = RcEnc::new();
    let mut probs = [1024u16; 258];
    let mut prev = 0u8;
    let mut i = 0usize;
    while i < data.len() {
        let b = data[i];
        main.push(b);
        i += 1;
        let is_j = (b & 0xFE) == 0xE8 || (prev == 0x0F && (b & 0xF0) == 0x80);
        if !is_j || i == data.len() {
            prev = b;
            continue;
        }
        let p = match b {
            0xE8 => &mut probs[prev as usize],
            0xE9 => &mut probs[256],
            _ => &mut probs[257],
        };
        // Convert when 4 bytes follow and the (made-up) policy says so.
        if i + 4 <= data.len() && data[i + 3] == 0 {
            rc.bit(p, 1);
            let rel = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
            let abs = rel.wrapping_add(i as u32 + 4);
            if b == 0xE8 { &mut call } else { &mut jump }.extend_from_slice(&abs.to_be_bytes());
            prev = (abs >> 24) as u8;
            i += 4;
        } else {
            rc.bit(p, 0);
            prev = b;
        }
    }
    (main, call, jump, rc.finish())
}

fn x86ish(n: usize, seed: u32) -> Vec<u8> {
    let mut s = seed | 1;
    let mut v = Vec::with_capacity(n);
    while v.len() < n {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        match s % 9 {
            0 => v.extend_from_slice(&[0xE8, (s >> 8) as u8, (s >> 16) as u8, 0, 0]),
            1 => v.extend_from_slice(&[0xE9, (s >> 8) as u8, 1, 0, 0]),
            2 => v.extend_from_slice(&[0x0F, 0x85, (s >> 8) as u8, 0, 0, 0]),
            3 => v.extend_from_slice(&[0xE8, 1, 2, 3, 4]), // not converted (data[i+3] != 0)
            _ => v.push((s >> 24) as u8),
        }
    }
    v.truncate(n);
    v
}

#[test]
fn bcj2_roundtrip_with_reference_encoder() {
    for (n, seed) in [(1usize, 1u32), (5, 2), (64, 3), (100_000, 4)] {
        let data = x86ish(n, seed);
        let (m, c, j, r) = bcj2_encode(&data);
        for chunk in [1usize, 3, 4096] {
            let dec = Bcj2Reader::new(&m[..], &c[..], &j[..], &r[..], data.len() as u64);
            assert_eq!(drain(dec, chunk).unwrap(), data, "n {n} chunk {chunk}");
        }
    }
}

#[test]
fn bcj2_short_streams_are_errors() {
    let data = x86ish(10_000, 9);
    let (m, c, j, r) = bcj2_encode(&data);
    let short = |v: &Vec<u8>| v[..v.len() / 2].to_vec();
    for case in 0..4 {
        let (mm, cc, jj, rr) = match case {
            0 => (short(&m), c.clone(), j.clone(), r.clone()),
            1 => (m.clone(), short(&c), j.clone(), r.clone()),
            2 => (m.clone(), c.clone(), short(&j), r.clone()),
            _ => (m.clone(), c.clone(), j.clone(), Vec::new()),
        };
        let dec = Bcj2Reader::new(&mm[..], &cc[..], &jj[..], &rr[..], data.len() as u64);
        assert!(drain(dec, 4096).is_err(), "case {case}");
    }
}

/// xorshift64* — deterministic PRNG for fuzzing (no external crates).
pub(crate) struct Prng(u64);

impl Prng {
    pub(crate) fn new(seed: u64) -> Self {
        Prng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

pub(crate) fn mutate(rng: &mut Prng, data: &[u8]) -> Vec<u8> {
    let mut v = data.to_vec();
    let edits = 1 + rng.below(8);
    for _ in 0..edits {
        match rng.below(5) {
            0 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            1 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = rng.next() as u8;
            }
            2 => {
                let cut = rng.below(v.len() + 1);
                v.truncate(cut);
            }
            3 => {
                let i = rng.below(v.len() + 1);
                v.insert(i, rng.next() as u8);
            }
            _ if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = [0x00, 0xFF, 0x7F, 0x80][rng.below(4)];
            }
            _ => {}
        }
    }
    v
}

#[test]
fn fuzz_decoders_never_panic() {
    let mut rng = Prng::new(0x7a7a);
    for iter in 0..3000 {
        let declared = [0u64, 1, 100, 8978, 50_000][rng.below(5)];
        let max_dict = [4096u64, 1 << 20][rng.below(2)];
        let (stream, pbyte) = TEXT_LZMA[rng.below(3)];
        let s = mutate(&mut rng, stream);
        let props = if rng.below(10) == 0 {
            mutate(&mut rng, &lzma_props(pbyte, 1 << 16))
        } else {
            lzma_props(pbyte, 1 << 16)
        };
        if let Ok(r) = LzmaReader::new(&s[..], &props, declared, max_dict) {
            let _ = drain(r, 1 + rng.below(5000));
        }
        let cut = BIG_LZMA2.len().min(4000 + rng.below(4000));
        let s = mutate(&mut rng, &BIG_LZMA2[..cut]);
        let p = [rng.next() as u8 % 42];
        if let Ok(r) = Lzma2Reader::new(&s[..], &p, declared * 3, max_dict) {
            let _ = drain(
                FilterReader::new(r, BcjX86::new(false, 0)),
                1 + rng.below(5000),
            );
        }
        let data = x86ish(500, iter);
        let (m, c, j, r) = bcj2_encode(&data);
        let (m, c, j, r) = (
            mutate(&mut rng, &m),
            mutate(&mut rng, &c),
            mutate(&mut rng, &j),
            mutate(&mut rng, &r),
        );
        let _ = drain(
            Bcj2Reader::new(&m[..], &c[..], &j[..], &r[..], declared),
            1 + rng.below(700),
        );
    }
}

#[test]
fn random_garbage_never_panics() {
    let mut rng = Prng::new(42);
    for _ in 0..2000 {
        let n = rng.below(2000);
        let g: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        let mut g0 = g.clone();
        if let Some(b) = g0.first_mut() {
            *b = 0; // pass the "first byte zero" check so the decoder actually runs
        }
        if let Ok(r) = LzmaReader::new(&g0[..], &[93, 0, 0, 1, 0], 10_000, 1 << 20) {
            let _ = drain(r, 4096);
        }
        if let Ok(r) = Lzma2Reader::new(&g[..], &[18], 10_000, 1 << 20) {
            let _ = drain(r, 4096);
        }
    }
}
