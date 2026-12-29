#![no_main]
//! Hostile reserved-texture descriptions and tile-mapping calls: no panic, no overflow, no
//! allocation past the caps (MAX_TILES, the walk cap).

use libfuzzer_sys::fuzz_target;
use vmmate_d3d12::footprint::Block;
use vmmate_d3d12::tiles::{
    Coord, Desc, HeapRef, Range, RangeFlag, RegionSize, Table, Tiling, copy_tiles,
};

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        let n = self.0.len().min(4);
        b[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        u32::from_le_bytes(b)
    }
    fn small(&mut self, max: u32) -> u32 {
        self.u32() % (max + 1)
    }
}

fn coord(i: &mut In, t: &Tiling) -> Coord {
    Coord {
        x: i.small(64),
        y: i.small(64),
        z: i.small(2),
        sub: i.small(t.subresources() + 1),
    }
}

fn size(i: &mut In) -> RegionSize {
    let f = i.u32();
    RegionSize {
        tiles: if f & 1 != 0 { i.u32() } else { i.small(256) },
        use_box: f & 2 != 0,
        w: i.small(64),
        h: i.small(64) as u16,
        d: i.small(2) as u16,
    }
}

fuzz_target!(|data: &[u8]| {
    let mut i = In(data);
    let blocks = [
        (1, 1, 1),
        (1, 1, 2),
        (1, 1, 4),
        (1, 1, 8),
        (1, 1, 16),
        (4, 4, 8),
        (4, 4, 16),
        (2, 1, 4),
        (1, 1, 12),
    ];
    let (bw, bh, bytes) = blocks[i.small(blocks.len() as u32 - 1) as usize];
    let f = i.u32();
    let desc = Desc {
        width: if f & 1 != 0 {
            u64::from(i.u32()) << (f >> 28)
        } else {
            u64::from(i.small(16384))
        },
        height: if f & 2 != 0 { i.u32() } else { i.small(16384) },
        array: if f & 4 != 0 { i.u32() } else { i.small(8) },
        mips: if f & 8 != 0 { i.u32() } else { i.small(15) },
        block: Block {
            w: bw,
            h: bh,
            bytes,
        },
    };
    let Ok(t) = Tiling::new(&desc) else { return };
    assert!(t.total >= 1 && t.total <= vmmate_d3d12::tiles::MAX_TILES as u32);
    for tile in [0, t.total - 1, t.total, i.u32()] {
        let _ = t.locate(tile);
    }
    let mut table = Table::new(&t);
    for _ in 0..i.small(4) {
        let regions: Vec<(Coord, RegionSize)> = (0..i.small(4))
            .map(|_| (coord(&mut i, &t), size(&mut i)))
            .collect();
        let ranges: Vec<Range> = (0..i.small(4))
            .map(|_| Range {
                flag: [
                    RangeFlag::None,
                    RangeFlag::Null,
                    RangeFlag::Skip,
                    RangeFlag::ReuseSingle,
                ][i.small(3) as usize],
                offset: i.u32() % 4096,
                count: if i.small(1) == 1 {
                    u32::MAX
                } else {
                    i.small(512)
                },
            })
            .collect();
        let heap = (i.small(1) == 1).then(|| HeapRef {
            pool: 1 + i.small(3),
            tiles: i.small(8192),
        });
        if let Ok(runs) = table.update(&t, &regions, &ranges, heap) {
            for r in runs {
                assert!(r.w >= 1 && r.level < t.mips && r.slice < t.array);
            }
        }
        let (c, s) = (coord(&mut i, &t), size(&mut i));
        if let Ok(src) = table.read_region(&t, c, s) {
            let d = coord(&mut i, &t);
            let _ = table.write_region(&t, d, s, &src);
        }
        let _ = copy_tiles(&t, coord(&mut i, &t), size(&mut i));
    }
});
