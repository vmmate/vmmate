#![no_main]
//! Hostile TilePool / ReserveTexture / TileMappings records, then their runs through the
//! consumer's run-to-Metal conversion: no panic, no overflow, regions inside the grid and pool.

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::cmd::{TileRun, op};
use vmmate_gpucmd::tiles::{Fit, Page, regions};
use vmmate_gpucmd::{Any, Ext, decode_any_record};

fuzz_target!(|data: &[u8]| {
    if data.len() < 12 {
        return;
    }
    let ops = [op::TILE_POOL, op::RESERVE_TEXTURE, op::TILE_MAPPINGS];
    let opcode = ops[data[0] as usize % 3];
    let (gw, gh) = (u32::from(data[1]) + 1, u32::from(data[2]) + 1);
    let fit = match data[3] % 3 {
        0 => Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        },
        1 => Fit {
            page: Page::K16,
            rx: 2,
            ry: 2,
        },
        _ => Fit {
            page: Page::K16,
            rx: 1,
            ry: 4,
        },
    };
    let pool_tiles = u64::from(u32::from_le_bytes([data[4], data[5], data[6], data[7]]));
    let payload = &data[8..];
    let mut rec = Vec::with_capacity(8 + payload.len());
    rec.extend_from_slice(&((8 + payload.len()) as u32).to_le_bytes());
    rec.extend_from_slice(&opcode.to_le_bytes());
    rec.extend_from_slice(&0u16.to_le_bytes());
    rec.extend_from_slice(payload);
    let Ok(Any::Ext(Ext::TileMappings { pool, runs, .. })) = decode_any_record(&rec) else {
        return;
    };
    for run in runs.iter() {
        assert!(run.w != 0);
        assert!(pool != 0 || run.heap_tile == TileRun::UNMAPPED);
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
});
