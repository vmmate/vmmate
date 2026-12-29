//! Reserved textures on the consumer side: which Metal placement-sparse page size serves a
//! D3D12 tile shape, and how a [`TileRun`] becomes Metal mapping regions
//! (`MTL4UpdateSparseTextureMappingOperation`: a region in Metal tiles, a heap offset in Metal
//! tiles, Metal assigning consecutive heap tiles in X, Y, Z order). Pure and host-tested; the
//! Metal calls are vmmate-gpu's (docs/designs/d3d12-tiled.md §4.2).

use crate::cmd::TileRun;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// The first minor version with reserved textures (`Ext::TilePool`, `Ext::ReserveTexture`,
/// `Ext::TileMappings`). Producers gate on the hello's
/// `hello_flags::PLACEMENT_SPARSE`, which only a consumer that runs the records sets.
pub const MINOR: u16 = 31;

/// A placement-sparse page size (`MTLSparsePageSize`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// 16 KiB: four Metal tiles make one D3D12 tile.
    K16,
    /// 64 KiB: one Metal tile is one D3D12 tile.
    K64,
}

impl Page {
    pub fn bytes(self) -> u64 {
        match self {
            Page::K16 => 16 << 10,
            Page::K64 => 64 << 10,
        }
    }
}

/// How a D3D12 tile maps onto Metal tiles: the page size and how many Metal tiles one D3D12
/// tile spans along X and Y.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fit {
    pub page: Page,
    pub rx: u32,
    pub ry: u32,
}

/// The page size whose Metal tile shape tiles a D3D12 tile of `d3d` (width, height in texels)
/// exactly: 64 KiB when Metal's 64 KiB shape is D3D12's, else 16 KiB when four of Metal's
/// 16 KiB tiles cover it (whole tiles each way). None when neither does (the texture then
/// gets full storage). `m64` / `m16` are Metal's shapes for the format (0 when unknown).
pub fn fit(d3d: (u32, u32), m64: (u32, u32), m16: (u32, u32)) -> Option<Fit> {
    if d3d.0 == 0 || d3d.1 == 0 {
        return None;
    }
    if m64 == d3d {
        return Some(Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        });
    }
    let (mw, mh) = m16;
    if mw == 0 || mh == 0 || !d3d.0.is_multiple_of(mw) || !d3d.1.is_multiple_of(mh) {
        return None;
    }
    let (rx, ry) = (d3d.0 / mw, d3d.1 / mh);
    (rx * ry == 4).then_some(Fit {
        page: Page::K16,
        rx,
        ry,
    })
}

/// One Metal mapping region: `w` x `h` Metal tiles from (`x`, `y`), backed from Metal heap tile
/// `heap_offset` on (None: unmapped).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub heap_offset: Option<u64>,
}

/// The Metal regions of `run` for a level whose D3D12 tile grid is `grid` (width, height in
/// tiles) in a pool of `pool_tiles` 64 KiB tiles. None when the run does not fit the grid or
/// the pool (the consumer drops the record: the producer validated it, so it is corrupt).
pub fn regions(run: &TileRun, grid: (u32, u32), fit: Fit, pool_tiles: u64) -> Option<Regions> {
    let end = run.x.checked_add(run.w)?;
    if run.w == 0 || end > grid.0 || run.y >= grid.1 {
        return None;
    }
    let first = if run.heap_tile == TileRun::UNMAPPED {
        None
    } else {
        let last = u64::from(run.heap_tile) + u64::from(run.w);
        if last > pool_tiles {
            return None;
        }
        Some(u64::from(run.heap_tile))
    };
    Some(Regions {
        run: *run,
        fit,
        first,
        i: 0,
    })
}

/// The iterator [`regions`] returns: one region for a 1:1 fit (the whole run), else one per
/// D3D12 tile.
pub struct Regions {
    run: TileRun,
    fit: Fit,
    first: Option<u64>,
    i: u32,
}

impl Iterator for Regions {
    type Item = Region;

    fn next(&mut self) -> Option<Region> {
        let Fit { rx, ry, .. } = self.fit;
        let per = u64::from(rx * ry);
        if rx == 1 && ry == 1 {
            if self.i > 0 {
                return None;
            }
            self.i = self.run.w;
            return Some(Region {
                x: self.run.x,
                y: self.run.y,
                w: self.run.w,
                h: 1,
                heap_offset: self.first,
            });
        }
        if self.i >= self.run.w {
            return None;
        }
        let i = self.i;
        self.i += 1;
        Some(Region {
            x: (self.run.x + i) * rx,
            y: self.run.y * ry,
            w: rx,
            h: ry,
            heap_offset: self.first.map(|f| (f + u64::from(i)) * per),
        })
    }
}

/// Which pool backs each standard tile of one reserved texture, and how many tiles each pool
/// backs, so the consumer lets go of a pool the texture no longer maps (an engine that cycles
/// heaps under one long-lived texture). Tiles of `levels` standard levels of `slices` slices.
pub struct Mapped {
    /// First tile of (slice, level), slice-major, and that level's grid width.
    starts: Vec<(u32, u32)>,
    levels: u32,
    tiles: Vec<u32>,
    counts: BTreeMap<u32, u64>,
}

/// The most standard tiles [`Mapped`] tracks (D3D12's producers cap a resource at 2^20).
pub const MAX_MAPPED: u64 = 1 << 20;

impl Mapped {
    /// None when the texture has more than [`MAX_MAPPED`] standard tiles or a zero tile.
    pub fn new(size: (u32, u32), tile: (u32, u32), levels: u32, slices: u32) -> Option<Mapped> {
        if tile.0 == 0 || tile.1 == 0 {
            return None;
        }
        let mut starts = Vec::new();
        let mut total: u64 = 0;
        for _ in 0..slices {
            for l in 0..levels {
                let (gw, gh) = ((size.0 >> l) / tile.0, (size.1 >> l) / tile.1);
                starts.push((u32::try_from(total).ok()?, gw));
                total += u64::from(gw) * u64::from(gh);
                if total > MAX_MAPPED {
                    return None;
                }
            }
        }
        Some(Mapped {
            starts,
            levels,
            tiles: alloc::vec![0; total as usize],
            counts: BTreeMap::new(),
        })
    }

    /// Records `runs` now backed by `pool` (0: unmapped) and returns the pools that back no
    /// tile any more. A run outside the tracked tiles is skipped (the caller validated them).
    pub fn apply(&mut self, pool: u32, runs: &[TileRun]) -> Vec<u32> {
        let mut touched = Vec::new();
        for r in runs {
            if r.level >= self.levels {
                continue;
            }
            let Some(&(start, gw)) = self
                .starts
                .get((r.slice as usize).saturating_mul(self.levels as usize) + r.level as usize)
            else {
                continue;
            };
            let first = u64::from(start) + u64::from(r.y) * u64::from(gw) + u64::from(r.x);
            for i in 0..u64::from(r.w) {
                let Some(t) = usize::try_from(first + i)
                    .ok()
                    .and_then(|i| self.tiles.get_mut(i))
                else {
                    break;
                };
                let old = core::mem::replace(t, pool);
                if old == pool {
                    continue;
                }
                if old != 0 {
                    if let Some(c) = self.counts.get_mut(&old) {
                        *c -= 1;
                    }
                    touched.push(old);
                }
                if pool != 0 {
                    *self.counts.entry(pool).or_insert(0) += 1;
                }
            }
        }
        touched.sort_unstable();
        touched.dedup();
        touched.retain(|p| self.counts.get(p) == Some(&0));
        for p in &touched {
            self.counts.remove(p);
        }
        touched
    }

    /// Tiles pool `pool` backs.
    pub fn count(&self, pool: u32) -> u64 {
        self.counts.get(&pool).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn run(x: u32, y: u32, w: u32, heap_tile: u32) -> TileRun {
        TileRun {
            level: 0,
            slice: 0,
            x,
            y,
            w,
            heap_tile,
        }
    }

    #[test]
    fn a_pool_is_released_when_its_last_tile_moves() {
        // 512x256 in 128x128 tiles: level 0 4x2, level 1 2x1
        let mut m = Mapped::new((512, 256), (128, 128), 2, 1).unwrap();
        assert!(m.apply(7, &[run(0, 0, 4, 0), run(0, 1, 4, 4)]).is_empty());
        assert_eq!(m.count(7), 8);
        // half of it to pool 9, the rest unmapped: 7 goes
        assert!(m.apply(9, &[run(0, 0, 4, 0)]).is_empty());
        assert_eq!(m.apply(0, &[run(0, 1, 4, 0)]), [7]);
        assert_eq!((m.count(7), m.count(9)), (0, 4));
        // remapping a tile to the pool it is in changes nothing
        assert!(m.apply(9, &[run(0, 0, 2, 0)]).is_empty());
        assert_eq!(m.apply(0, &[run(0, 0, 4, 0)]), [9]);
        // level 1 and runs outside the tracked tiles
        let l1 = TileRun {
            level: 1,
            ..run(0, 0, 2, 0)
        };
        assert!(
            m.apply(
                3,
                &[l1, TileRun { level: 2, ..l1 }, TileRun { slice: 1, ..l1 }]
            )
            .is_empty()
        );
        assert_eq!(m.count(3), 2);
        assert!(Mapped::new((1 << 14, 1 << 14), (1, 1), 1, 1).is_none());
        assert!(Mapped::new((128, 128), (0, 128), 1, 1).is_none());
    }

    #[test]
    fn fit_prefers_one_metal_tile_per_d3d12_tile() {
        let one = Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        };
        assert_eq!(fit((128, 128), (128, 128), (64, 64)), Some(one));
        assert_eq!(
            fit((128, 128), (256, 64), (64, 64)),
            Some(Fit {
                page: Page::K16,
                rx: 2,
                ry: 2
            })
        );
        assert_eq!(
            fit((256, 128), (128, 256), (256, 32)),
            Some(Fit {
                page: Page::K16,
                rx: 1,
                ry: 4
            })
        );
        // neither page size tiles it
        assert_eq!(fit((128, 128), (256, 64), (256, 16)), None);
        assert_eq!(fit((128, 128), (256, 64), (48, 64)), None);
        assert_eq!(fit((128, 128), (0, 0), (0, 0)), None);
        assert_eq!(fit((0, 0), (0, 0), (0, 0)), None);
        // whole tiles but not four of them (a 16 KiB tile is a quarter of 64 KiB)
        assert_eq!(fit((128, 128), (1, 1), (128, 128)), None);
        assert_eq!(Page::K16.bytes() * 4, Page::K64.bytes());
    }

    #[test]
    fn a_run_is_one_region_at_one_to_one() {
        let one = Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        };
        let r: Vec<_> = regions(&run(2, 3, 4, 10), (8, 8), one, 14)
            .unwrap()
            .collect();
        assert_eq!(
            r,
            [Region {
                x: 2,
                y: 3,
                w: 4,
                h: 1,
                heap_offset: Some(10)
            }]
        );
        let r: Vec<_> = regions(&run(0, 0, 8, TileRun::UNMAPPED), (8, 1), one, 0)
            .unwrap()
            .collect();
        assert_eq!(
            r,
            [Region {
                x: 0,
                y: 0,
                w: 8,
                h: 1,
                heap_offset: None
            }]
        );
    }

    #[test]
    fn a_run_is_one_region_per_tile_at_sixteen_kib() {
        let quad = Fit {
            page: Page::K16,
            rx: 2,
            ry: 2,
        };
        let r: Vec<_> = regions(&run(1, 2, 2, 5), (4, 4), quad, 7)
            .unwrap()
            .collect();
        assert_eq!(
            r,
            [
                Region {
                    x: 2,
                    y: 4,
                    w: 2,
                    h: 2,
                    heap_offset: Some(20)
                },
                Region {
                    x: 4,
                    y: 4,
                    w: 2,
                    h: 2,
                    heap_offset: Some(24)
                },
            ]
        );
    }

    #[test]
    fn runs_outside_the_grid_or_pool_are_refused() {
        let one = Fit {
            page: Page::K64,
            rx: 1,
            ry: 1,
        };
        assert!(regions(&run(7, 0, 2, 0), (8, 8), one, 100).is_none());
        assert!(regions(&run(0, 8, 1, 0), (8, 8), one, 100).is_none());
        assert!(regions(&run(0, 0, 0, 0), (8, 8), one, 100).is_none());
        assert!(regions(&run(u32::MAX, 0, 2, 0), (8, 8), one, 100).is_none());
        assert!(regions(&run(0, 0, 4, 97), (8, 8), one, 100).is_none());
        assert!(regions(&run(0, 0, 4, 96), (8, 8), one, 100).is_some());
        assert!(regions(&run(0, 0, 1, u32::MAX - 1), (8, 8), one, u64::MAX).is_some());
    }
}
