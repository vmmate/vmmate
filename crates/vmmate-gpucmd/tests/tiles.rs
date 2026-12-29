//! Reserved-texture records (`Ext::TilePool`, `ReserveTexture`, `TileMappings`): round trips
//! and the decoder's checks (protocol 1.31; kept apart from
//! `common::all_ext`).

use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, DecodeError, Ext, List, decode_any_record, decode_record, encode_record};

static RUNS: [TileRun; 2] = [
    TileRun {
        level: 0,
        slice: 0,
        x: 0,
        y: 3,
        w: 8,
        heap_tile: 40,
    },
    TileRun {
        level: 3,
        slice: 1,
        x: 2,
        y: 0,
        w: 1,
        heap_tile: u32::MAX - 1,
    },
];
static UNMAP: [TileRun; 1] = [TileRun {
    level: 1,
    slice: 0,
    x: 1,
    y: 1,
    w: 2,
    heap_tile: TileRun::UNMAPPED,
}];

fn samples() -> Vec<Ext<'static>> {
    vec![
        Ext::TilePool {
            id: 70,
            size: 1 << 30,
            heap: 69,
        },
        Ext::ReserveTexture {
            resource: 71,
            tile_w: 128,
            tile_h: 128,
            packed_mip: 4,
        },
        Ext::ReserveTexture {
            resource: 72,
            tile_w: 512,
            tile_h: 256,
            packed_mip: 15,
        },
        Ext::TileMappings {
            resource: 71,
            pool: 70,
            runs: List::Slice(&RUNS),
        },
        Ext::TileMappings {
            resource: 71,
            pool: 0,
            runs: List::Slice(&UNMAP),
        },
    ]
}

#[test]
fn tile_records_round_trip() {
    let mut seen = std::collections::BTreeSet::new();
    for c in samples() {
        assert!(Ext::is_ext(c.opcode()));
        let rec = encode_record(&c);
        assert_eq!(rec.len(), RECORD_HEADER + c.payload_len());
        let back = decode_any_record(&rec).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
        assert_eq!(back, Any::Ext(c));
        assert_eq!(encode_record(&back), rec);
        assert_eq!(
            decode_record(&rec),
            Err(DecodeError::UnknownOpcode(c.opcode()))
        );
        seen.insert(c.opcode());
    }
    assert_eq!(seen.len(), 3);
    // 8 header + resource + pool + count + 24 bytes a run
    let rec = encode_record(&Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&RUNS),
    });
    assert_eq!(rec.len(), 8 + 12 + 2 * 24);
}

fn rejected(c: Ext<'_>) -> bool {
    decode_any_record(&encode_record(&c)).is_err()
}

#[test]
fn malformed_tile_records_are_rejected() {
    assert!(rejected(Ext::TilePool {
        id: 1,
        size: 0,
        heap: 0
    }));
    assert!(rejected(Ext::TilePool {
        id: 1,
        size: 65535,
        heap: 0
    }));
    for (w, h, p) in [
        (0, 128, 0),
        (128, 0, 0),
        (96, 128, 0),
        (1024, 128, 0),
        (128, 128, 16),
    ] {
        assert!(
            rejected(Ext::ReserveTexture {
                resource: 1,
                tile_w: w,
                tile_h: h,
                packed_mip: p
            }),
            "{w}x{h} packed {p}"
        );
    }
    let r = |w, heap_tile, x| {
        [TileRun {
            level: 0,
            slice: 0,
            x,
            y: 0,
            w,
            heap_tile,
        }]
    };
    // empty, zero-width, overflowing, an unmap in a mapping record, a mapping in an unmap one
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&[])
    }));
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&r(0, 0, 0))
    }));
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&r(2, u32::MAX - 1, 0))
    }));
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&r(2, 0, u32::MAX))
    }));
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&r(1, TileRun::UNMAPPED, 0))
    }));
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 0,
        runs: List::Slice(&r(1, 5, 0))
    }));
    // more runs than one record may carry
    let many = vec![
        TileRun {
            level: 0,
            slice: 0,
            x: 0,
            y: 0,
            w: 1,
            heap_tile: 0
        };
        limits::TILE_RUNS as usize + 1
    ];
    assert!(rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&many)
    }));
    assert!(!rejected(Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&many[..limits::TILE_RUNS as usize])
    }));
    // truncated payloads
    let rec = encode_record(&Ext::TileMappings {
        resource: 1,
        pool: 2,
        runs: List::Slice(&RUNS),
    });
    for cut in 1..rec.len() - 8 {
        let mut short = rec[..rec.len() - cut].to_vec();
        let len = (short.len() as u32).to_le_bytes();
        short[..4].copy_from_slice(&len);
        assert!(decode_any_record(&short).is_err(), "cut {cut}");
    }
}

/// The fuzz target's records (fuzz-tiles/fuzz_targets/tile_records.rs) from a fixed xorshift stream,
/// so the i686 build runs them too: decode, then the run-to-Metal conversion stays inside the
/// grid and the pool.
#[test]
fn hostile_tile_records_from_a_fixed_stream() {
    use vmmate_gpucmd::tiles::{Fit, Page, regions};
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s as u32
    };
    let fits = [
        Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        },
        Fit {
            page: Page::K16,
            rx: 2,
            ry: 2,
        },
        Fit {
            page: Page::K16,
            rx: 1,
            ry: 4,
        },
    ];
    for _ in 0..20000 {
        let opcode = [op::TILE_POOL, op::RESERVE_TEXTURE, op::TILE_MAPPINGS][next() as usize % 3];
        let words = next() % 40;
        let mut payload = Vec::new();
        for w in 0..words {
            let v = match next() % 4 {
                0 => next(),
                1 => next() % 16,
                2 if w == 2 => words.saturating_sub(3) / 6,
                _ => u32::MAX - next() % 4,
            };
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let mut rec = Vec::new();
        rec.extend_from_slice(&((8 + payload.len()) as u32).to_le_bytes());
        rec.extend_from_slice(&opcode.to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes());
        rec.extend_from_slice(&payload);
        let Ok(Any::Ext(Ext::TileMappings { pool, runs, .. })) = decode_any_record(&rec) else {
            continue;
        };
        let (gw, gh) = (1 + next() % 64, 1 + next() % 64);
        let fit = fits[next() as usize % 3];
        let pool_tiles = u64::from(next());
        for run in runs.iter() {
            assert!(run.w != 0 && (pool != 0 || run.heap_tile == TileRun::UNMAPPED));
            let Some(rs) = regions(&run, (gw, gh), fit, pool_tiles) else {
                continue;
            };
            let per = u64::from(fit.rx * fit.ry);
            for r in rs {
                assert!(r.x + r.w <= gw * fit.rx && r.y + r.h <= gh * fit.ry);
                if let Some(o) = r.heap_offset {
                    assert!(o + u64::from(r.w * r.h) <= pool_tiles * per);
                }
            }
        }
    }
}
