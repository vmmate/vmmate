//! Cmd12 format tests: every opcode round-trips, golden bytes, framing and value errors, and a
//! deterministic mutation pass over a full stream (debug assertions on; also the 32-bit run).

use alloc::vec::Vec;

use super::*;

static VALUES: [u32; 3] = [1, 2, 0xdead_beef];
static VBS: [VbView; 2] = [
    VbView {
        va: 0x1_0000_0000,
        size: 4096,
        stride: 32,
    },
    VbView {
        va: 0x2_0000_0040,
        size: 64,
        stride: 12,
    },
];
static VPS: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: 1920.0,
    height: 1080.0,
    min_depth: 0.0,
    max_depth: 1.0,
}];
static RECTS: [Rect; 2] = [
    Rect {
        left: 0,
        top: 0,
        right: 64,
        bottom: 32,
    },
    Rect {
        left: -4,
        top: 8,
        right: 16,
        bottom: 24,
    },
];
static RTVS: [u32; 3] = [11, 0, 13];
static SIG: [IndirectArg; 2] = [
    IndirectArg {
        kind: 5,
        a: 2,
        b: 0,
        c: 4,
    },
    IndirectArg {
        kind: 1,
        a: 0,
        b: 0,
        c: 0,
    },
];
static BARRIERS: [Barrier; 3] = [
    Barrier {
        kind: barrier::TRANSITION,
        flags: 0,
        resource: 7,
        after_resource: 0,
        subresource: ALL,
        before: 0x4,
        after: 0x80,
    },
    Barrier {
        kind: barrier::ALIASING,
        flags: 0,
        resource: 7,
        after_resource: 8,
        subresource: 0,
        before: 0,
        after: 0,
    },
    Barrier {
        kind: barrier::UAV,
        flags: 2,
        resource: 0,
        after_resource: 0,
        subresource: 0,
        before: 0,
        after: 0,
    },
];
static BARRIERS12: [Barrier12; 1] = [Barrier12 {
    kind: barrier12::BUFFER,
    sync_before: 1,
    sync_after: 2,
    access_before: 4,
    access_after: 8,
    layout_before: 0,
    layout_after: 0,
    resource: 9,
    subresources: [0; 6],
    flags: 0,
    offset: 256,
    size: u64::MAX,
}];

const LOC: TexLoc = TexLoc {
    resource: 21,
    kind: 1,
    subresource: 0,
    offset: 512,
    format: 28,
    width: 64,
    height: 32,
    depth: 1,
    row_pitch: 256,
};

/// One of every record, in opcode order.
fn sample() -> Vec<Cmd12<'static>> {
    alloc::vec![
        Cmd12::SetPso { pso: 3 },
        Cmd12::SetRootSig {
            bind: Bind::Compute,
            sig: 4,
        },
        Cmd12::RootConsts {
            bind: Bind::Graphics,
            param: 1,
            first: 61,
            values: List::Slice(&VALUES),
        },
        Cmd12::RootView {
            bind: Bind::Graphics,
            param: 2,
            va: 0xffff_0000_1000,
        },
        Cmd12::RootTable {
            bind: Bind::Compute,
            param: 0,
            heap: 5,
            index: 999_999,
        },
        Cmd12::SetHeaps { res: 5, smp: 0 },
        Cmd12::Topology(4),
        Cmd12::VertexBuffers {
            first: 30,
            views: List::Slice(&VBS),
        },
        Cmd12::IndexBuffer {
            va: 0x3_0000_0000,
            size: 600,
            format: FORMAT_R16_UINT,
        },
        Cmd12::Viewports(List::Slice(&VPS)),
        Cmd12::Scissors(List::Slice(&RECTS)),
        Cmd12::BlendFactor([0.25, 0.5, 0.75, 1.0]),
        Cmd12::StencilRef(0x80),
        Cmd12::DepthBounds { min: 0.1, max: 0.9 },
        Cmd12::Targets {
            rtvs: List::Slice(&RTVS),
            dsv: 14,
            flags: 1,
        },
        Cmd12::ClearRtv {
            view: 11,
            color: [1.0, 0.0, 0.5, 1.0],
            rects: List::Slice(&[]),
        },
        Cmd12::ClearDsv {
            view: 14,
            flags: 3,
            depth: 1.0,
            stencil: 0xff,
            rects: List::Slice(&RECTS),
        },
        Cmd12::ClearUav {
            view: 15,
            uint: true,
            values: [1, 2, 3, 4],
            rects: List::Slice(&[]),
        },
        Cmd12::DiscardResource {
            resource: 16,
            first: 0,
            count: ALL,
        },
        Cmd12::DiscardView { view: 11 },
        Cmd12::BeginPass { flags: 2 },
        Cmd12::EndPass,
        Cmd12::Draw {
            vertices: 3,
            instances: 1,
            first_vertex: 0,
            first_instance: 0,
        },
        Cmd12::DrawIndexed {
            indices: 36,
            instances: 2,
            first_index: 6,
            base_vertex: -4,
            first_instance: 1,
        },
        Cmd12::Dispatch {
            x: 65535,
            y: 1,
            z: 1,
        },
        Cmd12::DispatchMesh { x: 64, y: 64, z: 1 },
        Cmd12::ExecuteIndirect {
            stride: 32,
            max: 100,
            args: 17,
            args_offset: 64,
            count: 18,
            count_offset: 4,
            sig: List::Slice(&SIG),
        },
        Cmd12::Barriers(List::Slice(&BARRIERS)),
        Cmd12::Barriers12(List::Slice(&BARRIERS12)),
        Cmd12::CopyBuffer {
            dst: 19,
            dst_offset: 1 << 33,
            src: 20,
            src_offset: 8,
            size: 4096,
        },
        Cmd12::CopyTexture {
            dst: TexLoc {
                kind: 0,
                offset: 0,
                subresource: 3,
                ..LOC
            },
            at: [1, 2, 0],
            src: LOC,
            src_box: Some([0, 0, 0, 16, 16, 1]),
        },
        Cmd12::CopyResource { dst: 19, src: 20 },
        Cmd12::Resolve {
            dst: 22,
            dst_sub: 0,
            src: 23,
            src_sub: 1,
            format: 28,
        },
        Cmd12::BeginQuery {
            heap: 24,
            kind: 0,
            index: 5,
        },
        Cmd12::EndQuery {
            heap: 24,
            kind: QUERY_TIMESTAMP,
            index: 6,
        },
        Cmd12::ResolveQuery {
            heap: 24,
            kind: 0,
            first: 0,
            count: 8,
            dst: 19,
            dst_offset: 64,
        },
        Cmd12::Predicate {
            buffer: 19,
            offset: 8,
            op: 1,
        },
    ]
}

const ALL_OPS: [u16; 37] = [
    op::SET_PSO,
    op::SET_ROOT_SIG,
    op::ROOT_CONSTS,
    op::ROOT_VIEW,
    op::ROOT_TABLE,
    op::SET_HEAPS,
    op::TOPOLOGY,
    op::VERTEX_BUFFERS,
    op::INDEX_BUFFER,
    op::VIEWPORTS,
    op::SCISSORS,
    op::BLEND_FACTOR,
    op::STENCIL_REF,
    op::DEPTH_BOUNDS,
    op::TARGETS,
    op::CLEAR_RTV,
    op::CLEAR_DSV,
    op::CLEAR_UAV,
    op::DISCARD_RESOURCE,
    op::DISCARD_VIEW,
    op::BEGIN_PASS,
    op::END_PASS,
    op::DRAW,
    op::DRAW_INDEXED,
    op::DISPATCH,
    op::DISPATCH_MESH,
    op::EXECUTE_INDIRECT,
    op::BARRIERS,
    op::BARRIERS12,
    op::COPY_BUFFER,
    op::COPY_TEXTURE,
    op::COPY_RESOURCE,
    op::RESOLVE,
    op::BEGIN_QUERY,
    op::END_QUERY,
    op::RESOLVE_QUERY,
    op::PREDICATE,
];

fn stream(cmds: &[Cmd12<'_>]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut w = Writer::new(&mut v);
    for c in cmds {
        w.push(c).unwrap();
    }
    assert_eq!(w.records() as usize, cmds.len());
    assert_eq!(w.bytes() as usize, v.len());
    v
}

#[test]
fn sample_covers_every_opcode_once() {
    let ops: Vec<u16> = sample().iter().map(Cmd12::opcode).collect();
    assert_eq!(ops, ALL_OPS);
    for (i, a) in ALL_OPS.iter().enumerate() {
        assert!(!ALL_OPS[i + 1..].contains(a), "opcode {a:#x} twice");
    }
}

#[test]
fn every_record_round_trips() {
    let cmds = sample();
    let bytes = stream(&cmds);
    assert_eq!(bytes.len() % 4, 0);
    let mut r = Reader12::new(&bytes, Limits { max_id: 24 });
    let mut i = 0;
    while let Some(rec) = r.next() {
        let c = rec.unwrap();
        assert_eq!(c, cmds[i], "record {i}");
        assert_eq!(encode_one(&c).unwrap(), encode_one(&cmds[i]).unwrap());
        i += 1;
    }
    assert_eq!(i, cmds.len());
    assert!(r.done());
    assert_eq!(r.records() as usize, cmds.len());
}

#[test]
fn records_are_word_sized_and_framed() {
    for c in sample() {
        let b = encode_one(&c).unwrap();
        assert_eq!(b.len() % 4, 0);
        assert_eq!(b.len(), c.encoded_len());
        assert_eq!(u16::from_le_bytes([b[0], b[1]]), c.opcode());
        assert_eq!(usize::from(u16::from_le_bytes([b[2], b[3]])) * 4, b.len());
    }
}

#[test]
fn golden_bytes() {
    let draw = Cmd12::DrawIndexed {
        indices: 36,
        instances: 1,
        first_index: 0,
        base_vertex: -1,
        first_instance: 2,
    };
    assert_eq!(
        encode_one(&draw).unwrap(),
        [
            0x31, 0, 6, 0, 36, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 2, 0, 0, 0
        ]
    );
    let consts = Cmd12::RootConsts {
        bind: Bind::Compute,
        param: 2,
        first: 1,
        values: List::Slice(&[7]),
    };
    assert_eq!(
        encode_one(&consts).unwrap(),
        [
            3, 0, 6, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0
        ]
    );
    let view = Cmd12::RootView {
        bind: Bind::Graphics,
        param: 1,
        va: 0x0102_0304_0506_0708,
    };
    assert_eq!(
        encode_one(&view).unwrap(),
        [4, 0, 5, 0, 0, 0, 0, 0, 1, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1]
    );
    assert_eq!(encode_one(&Cmd12::EndPass).unwrap(), [0x26, 0, 1, 0]);
}

#[test]
fn every_truncation_is_an_error_at_the_cut_record() {
    let cmds = sample();
    let bytes = stream(&cmds);
    let mut bounds = Vec::new();
    let mut at = 0;
    for c in &cmds {
        bounds.push(at);
        at += c.encoded_len();
    }
    for cut in 0..bytes.len() {
        let mut r = Reader12::new(&bytes[..cut], Limits::ANY);
        let mut n = 0;
        let mut err = None;
        while let Some(rec) = r.next() {
            match rec {
                Ok(_) => n += 1,
                Err(e) => err = Some(e),
            }
        }
        if bounds.contains(&cut) {
            assert!(err.is_none() && r.done(), "cut {cut}");
        } else {
            let e = err.expect("a cut record is an error");
            assert_eq!(e.offset as usize, bounds[n], "cut {cut}");
            assert!(matches!(e.err, DecodeError::Truncated { .. }), "{e:?}");
            assert!(!r.done());
        }
    }
}

fn first_error(bytes: &[u8], lim: Limits) -> Option<Error12> {
    let mut r = Reader12::new(bytes, lim);
    while let Some(rec) = r.next() {
        if let Err(e) = rec {
            assert!(r.next().is_none(), "the reader stops at its first error");
            return Some(e);
        }
    }
    None
}

#[test]
fn framing_errors() {
    let draw = encode_one(&Cmd12::Draw {
        vertices: 3,
        instances: 1,
        first_vertex: 0,
        first_instance: 0,
    })
    .unwrap();
    // A zero length.
    let mut b = draw.clone();
    b.extend_from_slice(&[0x30, 0, 0, 0]);
    let e = first_error(&b, Limits::ANY).unwrap();
    assert_eq!(e.offset, 20);
    assert!(matches!(e.err, DecodeError::BadValue { .. }));
    // An unknown opcode with a valid length.
    let mut b = draw.clone();
    b.extend_from_slice(&[0x7f, 0, 1, 0]);
    assert_eq!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::UnknownOpcode(0x7f)
    );
    // A length one word too long: trailing bytes.
    let mut b = draw.clone();
    b[2] = 6;
    b.extend_from_slice(&[0; 4]);
    assert_eq!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::TrailingBytes { opcode: op::DRAW }
    );
    // A length one word too short: truncated payload.
    let mut b = draw;
    b[2] = 4;
    b.truncate(16);
    assert_eq!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::Truncated { opcode: op::DRAW }
    );
    // A list count beyond the record.
    let mut b = encode_one(&Cmd12::Viewports(List::Slice(&VPS))).unwrap();
    b[4] = 2;
    assert!(matches!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::Truncated { .. }
    ));
    // A list count above the limit.
    b[4] = 17;
    assert!(matches!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::TooMany { count: 17, .. }
    ));
    // A bool32 that is neither 0 nor 1, and box words without a box.
    let mut b = encode_one(&Cmd12::ClearUav {
        view: 1,
        uint: false,
        values: [0; 4],
        rects: List::Slice(&[]),
    })
    .unwrap();
    b[8] = 2;
    assert!(first_error(&b, Limits::ANY).is_some());
    let mut b = encode_one(&Cmd12::CopyTexture {
        dst: LOC,
        at: [0; 3],
        src: LOC,
        src_box: None,
    })
    .unwrap();
    let n = b.len();
    b[n - 4] = 1;
    assert_eq!(
        first_error(&b, Limits::ANY).unwrap().err,
        DecodeError::BadValue {
            opcode: op::COPY_TEXTURE,
            field: "box"
        }
    );
}

#[test]
fn ids_above_the_limit_are_rejected() {
    let bytes = stream(&sample());
    assert!(first_error(&bytes, Limits { max_id: 24 }).is_none());
    let e = first_error(&bytes, Limits { max_id: 23 }).unwrap();
    assert!(matches!(
        e.err,
        DecodeError::BadValue {
            opcode: op::BEGIN_QUERY,
            ..
        }
    ));
    let e = first_error(&bytes, Limits { max_id: 2 }).unwrap();
    assert_eq!(e.offset, 0);
}

#[test]
fn writer_refuses_what_the_reader_refuses() {
    let bad: [Cmd12<'_>; 14] = [
        Cmd12::RootConsts {
            bind: Bind::Graphics,
            param: 0,
            first: 62,
            values: List::Slice(&VALUES),
        },
        Cmd12::RootConsts {
            bind: Bind::Graphics,
            param: 0,
            first: 0,
            values: List::Slice(&[]),
        },
        Cmd12::RootView {
            bind: Bind::Graphics,
            param: 64,
            va: 0,
        },
        Cmd12::RootTable {
            bind: Bind::Graphics,
            param: 0,
            heap: 0,
            index: 0,
        },
        Cmd12::VertexBuffers {
            first: 31,
            views: List::Slice(&VBS),
        },
        Cmd12::IndexBuffer {
            va: 64,
            size: 4,
            format: 0,
        },
        Cmd12::Topology(65),
        Cmd12::ClearDsv {
            view: 1,
            flags: 0,
            depth: 0.0,
            stencil: 0,
            rects: List::Slice(&[]),
        },
        Cmd12::DiscardResource {
            resource: 1,
            first: 2,
            count: u32::MAX - 1,
        },
        Cmd12::BeginPass { flags: 0x20 },
        Cmd12::Dispatch {
            x: 65536,
            y: 1,
            z: 1,
        },
        Cmd12::DispatchMesh {
            x: 65535,
            y: 65535,
            z: 1,
        },
        Cmd12::ExecuteIndirect {
            stride: 4,
            max: 1,
            args: 1,
            args_offset: 0,
            count: 0,
            count_offset: 0,
            sig: List::Slice(&[]),
        },
        Cmd12::Predicate {
            buffer: 1,
            offset: 0,
            op: 2,
        },
    ];
    for c in &bad {
        let mut v = Vec::new();
        let e = Writer::new(&mut v).push(c);
        assert!(matches!(e, Err(EncodeError::Invalid(_))), "{c:?}");
        assert!(v.is_empty(), "nothing written on an error");
    }
}

#[test]
fn barrier_batches_fit_one_record() {
    let many = [BARRIERS[0]; limits::BARRIERS as usize];
    let len = encode_one(&Cmd12::Barriers(List::Slice(&many)))
        .unwrap()
        .len();
    assert!(len <= MAX_RECORD);
    let many12 = [BARRIERS12[0]; limits::BARRIERS as usize];
    assert!(encode_one(&Cmd12::Barriers12(List::Slice(&many12))).is_ok());
    let too_many = [BARRIERS[0]; limits::BARRIERS as usize + 1];
    assert!(encode_one(&Cmd12::Barriers(List::Slice(&too_many))).is_err());
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Mutations of the sample stream (bit flips, interesting words, splices, cuts) through the
/// fuzz body. Iterations: 4000, or VMMATE_CMD12_ITERS.
#[test]
fn mutated_streams_never_panic() {
    let iters = std::env::var("VMMATE_CMD12_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4000u32);
    let mut seed = 24u32.to_le_bytes().to_vec();
    seed.extend(stream(&sample()));
    fuzz_stream(&seed);
    let mut rng = Rng(1);
    const WORDS: [u32; 8] = [
        0,
        1,
        0x7fff,
        0x8000,
        0xffff,
        0x1_0000,
        0x7fff_ffff,
        u32::MAX,
    ];
    for _ in 0..iters {
        let mut d = seed.clone();
        for _ in 0..1 + rng.below(4) {
            let at = rng.below(d.len());
            match rng.below(5) {
                0 => d[at] ^= 1 << rng.below(8),
                1 => d[at] = rng.next() as u8,
                2 => {
                    let w = WORDS[rng.below(WORDS.len())].to_le_bytes();
                    let at = at & !3;
                    for (i, b) in w.iter().enumerate() {
                        if let Some(x) = d.get_mut(at + i) {
                            *x = *b;
                        }
                    }
                }
                3 => d.truncate(at),
                _ => {
                    let from = rng.below(seed.len());
                    let n = rng.below(64).min(seed.len() - from);
                    d.splice(at..at, seed[from..from + n].iter().copied());
                }
            }
            if d.is_empty() {
                break;
            }
        }
        fuzz_stream(&d);
    }
}

fn shape_of(cmds: &[Cmd12<'_>]) -> u64 {
    let mut s = Shape::default();
    for c in cmds {
        c.shape(&mut s);
    }
    s.0
}

#[test]
fn a_shape_ignores_immediates_and_follows_ids_and_structure() {
    let frame = |consts: &'static [u32], va: u64, x: u32| {
        [
            Cmd12::SetPso { pso: 7 },
            Cmd12::RootConsts {
                bind: Bind::Graphics,
                param: 0,
                first: 0,
                values: List::Slice(consts),
            },
            Cmd12::RootView {
                bind: Bind::Graphics,
                param: 1,
                va,
            },
            Cmd12::Dispatch { x, y: 1, z: 1 },
        ]
    };
    static A: [u32; 2] = [1, 2];
    static B: [u32; 2] = [9, 8];
    static C: [u32; 3] = [1, 2, 3];
    let base = shape_of(&frame(&A, 0x1000, 4));
    assert_eq!(base, shape_of(&frame(&B, 0x8000, 64)), "immediates");
    assert_ne!(
        base,
        shape_of(&frame(&C, 0x1000, 4)),
        "a root constant count"
    );
    let mut other = frame(&A, 0x1000, 4);
    other[0] = Cmd12::SetPso { pso: 8 };
    assert_ne!(base, shape_of(&other), "another pipeline");
    assert_ne!(
        base,
        shape_of(&frame(&A, 0x1000, 4)[..3]),
        "another record count"
    );
    let copy = |src_offset: u64, subresource: u32| {
        let loc = TexLoc {
            resource: 3,
            kind: 0,
            subresource,
            offset: src_offset,
            format: 0,
            width: 0,
            height: 0,
            depth: 0,
            row_pitch: 0,
        };
        [
            Cmd12::CopyBuffer {
                dst: 1,
                dst_offset: src_offset,
                src: 2,
                src_offset,
                size: 64,
            },
            Cmd12::CopyTexture {
                dst: loc,
                at: [0; 3],
                src: loc,
                src_box: None,
            },
        ]
    };
    assert_eq!(
        shape_of(&copy(0, 1)),
        shape_of(&copy(256, 1)),
        "copy offsets"
    );
    assert_ne!(
        shape_of(&copy(0, 1)),
        shape_of(&copy(0, 2)),
        "a subresource (its plane)"
    );
}

#[test]
fn a_shape_keeps_clear_rects_and_the_s5_fields_a_verdict_reads() {
    static FULL: [Rect; 1] = [Rect {
        left: 0,
        top: 0,
        right: 64,
        bottom: 32,
    }];
    static PART: [Rect; 1] = [Rect {
        left: 0,
        top: 0,
        right: 48,
        bottom: 24,
    }];
    let rtv = |rects: &'static [Rect], color: f32| {
        [Cmd12::ClearRtv {
            view: 5,
            color: [color; 4],
            rects: List::Slice(rects),
        }]
    };
    assert_eq!(
        shape_of(&rtv(&FULL, 0.0)),
        shape_of(&rtv(&FULL, 1.0)),
        "clear values are immediates"
    );
    assert_ne!(
        shape_of(&rtv(&FULL, 0.0)),
        shape_of(&rtv(&PART, 0.0)),
        "a rect that stops covering the target (dynamic resolution) is another shape"
    );
    let dsv = |rects: &'static [Rect]| {
        [Cmd12::ClearDsv {
            view: 6,
            flags: 1,
            depth: 1.0,
            stencil: 0,
            rects: List::Slice(rects),
        }]
    };
    assert_ne!(shape_of(&dsv(&FULL)), shape_of(&dsv(&PART)));
    let begin = |index: u32| {
        [Cmd12::BeginQuery {
            heap: 9,
            kind: 0,
            index,
        }]
    };
    assert_ne!(
        shape_of(&begin(8191)),
        shape_of(&begin(8192)),
        "a query index (the visibility offset cap)"
    );
    let pred = |offset: u64, op: u32| {
        [Cmd12::Predicate {
            buffer: 3,
            offset,
            op,
        }]
    };
    assert_eq!(
        shape_of(&pred(0, 0)),
        shape_of(&pred(64, 0)),
        "a predicate offset"
    );
    assert_ne!(
        shape_of(&pred(0, 0)),
        shape_of(&pred(0, 1)),
        "the predicate op"
    );
    assert_ne!(
        shape_of(&[Cmd12::BeginPass { flags: 0 }]),
        shape_of(&[Cmd12::BeginPass { flags: 2 }]),
        "the suspend and resume flags"
    );
}

#[test]
fn a_shape_keeps_the_alignment_of_the_offsets_a_verdict_reads() {
    let pred = |offset: u64| {
        [Cmd12::Predicate {
            buffer: 3,
            offset,
            op: 0,
        }]
    };
    assert_eq!(shape_of(&pred(0)), shape_of(&pred(64)));
    assert_ne!(
        shape_of(&pred(0)),
        shape_of(&pred(4)),
        "a misaligned predicate"
    );
    let resolve = |dst_offset: u64| {
        [Cmd12::ResolveQuery {
            heap: 9,
            kind: 0,
            first: 0,
            count: 2,
            dst: 4,
            dst_offset,
        }]
    };
    assert_eq!(shape_of(&resolve(0)), shape_of(&resolve(256)));
    assert_ne!(
        shape_of(&resolve(0)),
        shape_of(&resolve(12)),
        "a misaligned destination"
    );
    let indirect = |args_offset: u64, count_offset: u64| {
        [Cmd12::ExecuteIndirect {
            stride: 16,
            max: 4,
            args: 5,
            args_offset,
            count: 6,
            count_offset,
            sig: List::Slice(&[]),
        }]
    };
    assert_eq!(shape_of(&indirect(0, 0)), shape_of(&indirect(64, 128)));
    assert_ne!(
        shape_of(&indirect(0, 0)),
        shape_of(&indirect(2, 0)),
        "misaligned arguments"
    );
    assert_ne!(
        shape_of(&indirect(0, 0)),
        shape_of(&indirect(0, 1)),
        "a misaligned count"
    );
}
