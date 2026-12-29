//! Wrap cases for the parsers that read app-controlled sizes and offsets (the indirect-argument
//! range check and the DXBC container and signatures, which the D3D11 shader paths read), and a
//! random-input driver over both. They matter on the 32-bit DLL: there usize is u32, so an offset
//! near 4 GiB or a count whose product passes 4 GiB wraps where a 64-bit build never does
//! (an i686-only D3DReflect hang). Run them on i686 under wine32 as well as x86_64.
//!
//! The driver runs `WRAP_FUZZ_N` inputs (default 3000), or for `WRAP_FUZZ_SECS` seconds when set
//! (`cargo test --target i686-pc-windows-gnu wrap_fuzz -- --ignored` with WRAP_FUZZ_SECS=600 for
//! the 10-minute pass); `WRAP_FUZZ_SEED` picks the sequence.

use crate::indirect::{self, DISPATCH_LEN, DRAW_INDEXED_LEN, DRAW_LEN, Refused};
use vmmate_dxbc::asm::{Asm, Opnd, Sig, container, shader, signature};
use vmmate_dxbc::opcodes::reg;
use vmmate_dxbc::{Container, DxbcError, ShaderKind, checksum, program, program_header};

const LENS: [u32; 3] = [DRAW_LEN, DRAW_INDEXED_LEN, DISPATCH_LEN];

fn le(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Sets the total size and checksum again after an edit, so the parser reads past them.
fn reseal(b: &mut [u8]) {
    if b.len() < 32 {
        return;
    }
    let total = b.len() as u32;
    b[24..28].copy_from_slice(&total.to_le_bytes());
    let sum = checksum::dxbc(&b[20..]);
    b[4..20].copy_from_slice(&sum);
}

/// A container whose only chunk table entry is `off` and whose first chunk claims `size` bytes.
fn one_chunk(off: u32, size: u32) -> Vec<u8> {
    let mut b = container(&[(b"ISGN", signature(&[Sig::f("TEXCOORD", 0, 0, 0, 0xf)]))]);
    b[32..36].copy_from_slice(&off.to_le_bytes());
    b[40..44].copy_from_slice(&size.to_le_bytes());
    reseal(&mut b);
    b
}

fn seed_shader() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    a.ins("dcl_input", &[Opnd::dst(reg::INPUT, &[0], "xyzw")])
        .ins("dcl_output_siv", &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")])
        .ins(
            "mov",
            &[
                Opnd::dst(reg::OUTPUT, &[0], "xyzw"),
                Opnd::src(reg::INPUT, &[0], "xyzw"),
            ],
        )
        .ins("ret", &[]);
    shader(
        &[Sig::f("POSITION", 0, 0, 0, 0xf)],
        &[Sig::f("SV_Position", 0, 1, 0, 0xf)],
        &a,
    )
}

/// Everything the D3D11 shader paths read from app bytecode.
fn read_all(b: &[u8]) {
    let Ok(c) = Container::parse(b) else {
        return;
    };
    let _ = c.input_signature();
    let _ = c.output_signature();
    let _ = c.patch_constant_signature();
    if let Some(p) = c.program() {
        let _ = program_header(p);
        let _ = program::decode(p);
    }
}

#[test]
fn indirect_ranges_near_4_gib() {
    for len in LENS {
        for off in [0xffff_fffc, u32::MAX - len + 1, u32::MAX - len - 3] {
            let r = indirect::range(off, len, u32::MAX);
            match off.checked_add(len) {
                Some(end) if off.is_multiple_of(4) => {
                    assert_eq!(r, Ok(off as usize..end as usize), "{off:#x}+{len}");
                }
                Some(_) => assert_eq!(r, Err(Refused::Unaligned)),
                None if off.is_multiple_of(4) => assert_eq!(r, Err(Refused::OutOfRange)),
                None => assert_eq!(r, Err(Refused::Unaligned)),
            }
        }
        // the last arguments a 4 GiB - 1 buffer can hold
        let off = (u32::MAX - len) & !3;
        let r = indirect::range(off, len, u32::MAX).expect("inside");
        assert_eq!(r.len(), len as usize);
        assert!(
            [0u8; 64].get(r).is_none(),
            "a short shadow refuses the range"
        );
        assert_eq!(
            indirect::range(off, len, off + len - 1),
            Err(Refused::OutOfRange)
        );
    }
}

#[test]
fn indirect_ranges_hold_for_any_offset_and_width() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let near = |v: u64| match v % 4 {
        0 => u32::MAX - (v >> 32) as u32 % 64,
        1 => (v >> 32) as u32 % 128,
        _ => (v >> 32) as u32,
    };
    let buf = [0u8; 256];
    for _ in 0..200_000 {
        let (off, width) = (near(rnd()), near(rnd()));
        let len = LENS[(rnd() % 3) as usize];
        match indirect::range(off, len, width) {
            Ok(r) => {
                assert!(off.is_multiple_of(4));
                assert_eq!((r.start, r.len()), (off as usize, len as usize));
                assert!(r.end <= width as usize && r.end >= r.start);
                assert_eq!(buf.get(r.clone()).is_some(), r.end <= buf.len());
            }
            Err(Refused::Unaligned) => assert!(!off.is_multiple_of(4)),
            Err(Refused::OutOfRange) => {
                assert!(off.checked_add(len).is_none_or(|e| e > width));
            }
            Err(Refused::NoBuffer) => unreachable!(),
        }
    }
}

#[test]
fn dxbc_chunk_offsets_near_4_gib_are_refused() {
    for off in [
        u32::MAX,
        u32::MAX - 3,
        u32::MAX - 7,
        u32::MAX - 8,
        0xffff_fff0,
        0x8000_0000,
    ] {
        assert!(
            matches!(
                Container::parse(&one_chunk(off, 0)),
                Err(DxbcError::BadChunk(0))
            ),
            "offset {off:#x}"
        );
    }
}

#[test]
fn dxbc_chunk_sizes_whose_end_wraps_are_refused() {
    // start (36 + 8 = 44) + size wraps a 32-bit usize to a small, in-bounds end for these
    for size in [
        u32::MAX,
        u32::MAX - 43,
        u32::MAX - 40,
        0xffff_ffd4,
        0x8000_0000,
    ] {
        assert!(
            matches!(
                Container::parse(&one_chunk(36, size)),
                Err(DxbcError::BadChunk(0))
            ),
            "size {size:#x}"
        );
    }
    assert!(Container::parse(&one_chunk(36, 4)).is_ok());
}

#[test]
fn dxbc_chunk_counts_past_the_table_are_refused() {
    for count in [u32::MAX, 0x4000_0001, 0x4000_0000, 0x3fff_fff8, 4] {
        let mut b = seed_shader();
        b[28..32].copy_from_slice(&count.to_le_bytes());
        reseal(&mut b);
        assert!(Container::parse(&b).is_err(), "count {count:#x}");
    }
}

#[test]
fn dxbc_signature_offsets_and_counts_near_4_gib_are_refused() {
    let elems = |count: u32, name: u32| {
        let mut w = vec![count, 8];
        w.extend([name, 0, 0, 3, 0, 0xf0f]);
        let mut d = le(&w);
        d.extend(b"POSITION\0\0\0\0");
        d
    };
    let parse = |d: Vec<u8>| {
        let b = container(&[(b"ISGN", d)]);
        Container::parse(&b).expect("container").input_signature()
    };
    assert_eq!(parse(elems(1, 32)).expect("valid")[0].semantic, "POSITION");
    for name in [u32::MAX, u32::MAX - 3, 0xffff_fff8, 0x8000_0000, 33 + 12] {
        assert!(parse(elems(1, name)).is_err(), "name offset {name:#x}");
    }
    // counts whose element table (count * 24 or 32 bytes) passes 4 GiB
    for count in [u32::MAX, 0x0aaa_aaab, 0x0800_0000, 1025, 2] {
        assert!(parse(elems(count, 32)).is_err(), "count {count:#x}");
    }
    let mut v1 = le(&[1, 8, 0, u32::MAX - 1, 0, 0, 3, 0, 0xf0f, 0]);
    v1.extend(b"P\0\0\0");
    let b = container(&[(b"ISG1", v1)]);
    assert!(
        Container::parse(&b)
            .expect("container")
            .input_signature()
            .is_err()
    );
}

#[test]
fn dxbc_program_lengths_near_4_gib_stop_at_the_chunk() {
    let mut b = seed_shader();
    let c = Container::parse(&b).expect("seed");
    let p = c.program().expect("program");
    let at = p.as_ptr() as usize - b.as_ptr() as usize + 4;
    for tokens in [u32::MAX, u32::MAX - 1, 0x4000_0000, 0x4000_0001] {
        b[at..at + 4].copy_from_slice(&tokens.to_le_bytes());
        reseal(&mut b);
        let c = Container::parse(&b).expect("container");
        let p = c.program().expect("program");
        assert_eq!(program_header(p).map(|h| h.tokens), Some(tokens));
        let _ = program::decode(p);
    }
}

fn fuzz(n: usize, secs: Option<u64>, seed: u64) -> (usize, usize) {
    let seeds = [
        seed_shader(),
        one_chunk(36, 4),
        container(&[
            (
                b"ISG1",
                le(&[1, 8, 0, 40, 0, 0, 3, 0, 0xf0f, 0, 0x0058_4554]),
            ),
            (b"OSG5", le(&[1, 8, 0, 36, 0, 64, 3, 0, 0xf0f, 0x005f_5653])),
            (b"PCSG", signature(&[Sig::f("SV_TessFactor", 0, 11, 0, 1)])),
        ]),
    ];
    let mut x = seed | 1;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let start = std::time::Instant::now();
    let (mut runs, mut parsed) = (0usize, 0usize);
    while match secs {
        Some(s) => start.elapsed().as_secs() < s,
        None => runs < n,
    } {
        let mut m = seeds[runs % seeds.len()].clone();
        for _ in 0..1 + rnd() % 4 {
            let at = (rnd() as usize) % m.len();
            let word = match rnd() % 4 {
                0 => u32::MAX - (rnd() % 64) as u32,
                1 => 0x8000_0000 | (rnd() % 64) as u32,
                2 => (rnd() % 0x1_0000) as u32,
                _ => rnd() as u32,
            };
            match rnd() % 5 {
                0 => m[at] = rnd() as u8,
                1 | 2 if m.len() >= 4 => {
                    let at = (at & !3).min(m.len() - 4);
                    m[at..at + 4].copy_from_slice(&word.to_le_bytes());
                }
                3 => m.truncate(at.max(32)),
                _ => m.extend_from_slice(&word.to_le_bytes()),
            }
        }
        if rnd() % 8 != 0 {
            reseal(&mut m);
        }
        parsed += usize::from(Container::parse(&m).is_ok());
        read_all(&m);
        let (off, len, width) = (rnd() as u32, LENS[(rnd() % 3) as usize], rnd() as u32);
        if let Ok(r) = indirect::range(off, len, width) {
            assert!(r.end <= width as usize && r.len() == len as usize);
        }
        runs += 1;
    }
    (runs, parsed)
}

fn env<T: std::str::FromStr>(k: &str) -> Option<T> {
    std::env::var(k).ok()?.parse().ok()
}

#[test]
fn wrap_fuzz_short() {
    let (runs, parsed) = fuzz(
        env("WRAP_FUZZ_N").unwrap_or(3000),
        None,
        0x1234_5678_9abc_def0,
    );
    assert!(
        parsed > runs / 20,
        "{parsed} of {runs} mutated containers parsed"
    );
}

/// The long pass (WRAP_FUZZ_SECS, default 600 s).
#[test]
#[ignore = "10-minute random-input pass: run with --ignored"]
fn wrap_fuzz_long() {
    let secs = env("WRAP_FUZZ_SECS").unwrap_or(600);
    let seed = env("WRAP_FUZZ_SEED").unwrap_or(0x0bad_cafe_f00d_d00d);
    let (runs, parsed) = fuzz(0, Some(secs), seed);
    println!("wrap_fuzz_long: {runs} inputs, {parsed} parsed, seed {seed:#x}, {secs} s");
    assert!(parsed > 0);
}
