use super::*;

const RGBA8: Block = Block {
    w: 1,
    h: 1,
    bytes: 4,
};
const BC1: Block = Block {
    w: 4,
    h: 4,
    bytes: 8,
};
const BC7: Block = Block {
    w: 4,
    h: 4,
    bytes: 16,
};

fn desc(width: u64, height: u32, array: u32, mips: u32, block: Block) -> Desc {
    Desc {
        width,
        height,
        array,
        mips,
        block,
    }
}

fn shape(w: u32, h: u32) -> Option<Shape> {
    Some(Shape { w, h, d: 1 })
}

#[test]
fn standard_shapes_match_d3d12s_table() {
    let plain = |bytes| Block { w: 1, h: 1, bytes };
    assert_eq!(standard_shape(plain(1)), shape(256, 256));
    assert_eq!(standard_shape(plain(2)), shape(256, 128));
    assert_eq!(standard_shape(plain(4)), shape(128, 128));
    assert_eq!(standard_shape(plain(8)), shape(128, 64));
    assert_eq!(standard_shape(plain(16)), shape(64, 64));
    assert_eq!(standard_shape(BC1), shape(512, 256));
    assert_eq!(standard_shape(BC7), shape(256, 256));
    // every shape is one 64 KiB tile
    for b in [plain(1), plain(2), plain(4), plain(8), plain(16), BC1, BC7] {
        let s = standard_shape(b).unwrap();
        let elems = u64::from(s.w / b.w) * u64::from(s.h / b.h);
        assert_eq!(elems * u64::from(b.bytes), TILE_BYTES, "{b:?}");
    }
}

#[test]
fn formats_without_a_shape_are_refused() {
    for b in [
        Block {
            w: 1,
            h: 1,
            bytes: 12,
        },
        Block {
            w: 1,
            h: 1,
            bytes: 0,
        },
        Block {
            w: 2,
            h: 1,
            bytes: 4,
        },
        Block {
            w: 4,
            h: 4,
            bytes: 4,
        },
        Block {
            w: 0,
            h: 0,
            bytes: 0,
        },
    ] {
        assert_eq!(standard_shape(b), None, "{b:?}");
        assert_eq!(
            Tiling::new(&desc(256, 256, 1, 1, b)),
            Err(TileError::Format)
        );
    }
}

#[test]
fn tier1_packs_from_the_first_mip_that_is_not_whole_tiles() {
    let t = Tiling::new(&desc(1024, 1024, 1, 0, RGBA8)).unwrap();
    assert_eq!(t.mips, 11);
    assert_eq!(t.packed.standard_mips, 4);
    assert_eq!(t.packed.packed_mips, 7);
    assert_eq!(t.packed.start, 64 + 16 + 4 + 1);
    // 64x64 .. 1x1 at 4 bytes: 21,844 bytes, one tile
    assert_eq!(t.packed.tiles, 1);
    assert_eq!(t.total, 86);
    assert_eq!(
        t.sub(0),
        Some(SubTiling {
            w: 8,
            h: 8,
            d: 1,
            start: 0
        })
    );
    assert_eq!(
        t.sub(3),
        Some(SubTiling {
            w: 1,
            h: 1,
            d: 1,
            start: 84
        })
    );
    assert_eq!(t.sub(4), None);
    // a non-square chain: 1024x256 at level 2 is 256x64, not whole 128x128 tiles
    let t = Tiling::new(&desc(1024, 256, 1, 0, RGBA8)).unwrap();
    assert_eq!(t.packed.standard_mips, 2);
    // a base level that is not whole tiles: everything is packed, from tile 0
    let t = Tiling::new(&desc(200, 200, 1, 1, RGBA8)).unwrap();
    assert_eq!(t.packed.standard_mips, 0);
    assert_eq!(t.packed.packed_mips, 1);
    assert_eq!(t.packed.start, 0);
    assert_eq!(t.packed.tiles, 3); // 160,000 bytes
    assert_eq!(t.total, 3);
    // nothing packed: start is 0 by D3D12's convention
    let t = Tiling::new(&desc(256, 256, 1, 2, RGBA8)).unwrap();
    assert_eq!(
        t.packed,
        Packed {
            standard_mips: 2,
            packed_mips: 0,
            tiles: 0,
            start: 0
        }
    );
    assert_eq!(t.total, 5);
}

#[test]
fn arrays_may_not_pack_and_count_tiles_per_slice() {
    assert_eq!(
        Tiling::new(&desc(256, 256, 2, 0, RGBA8)),
        Err(TileError::ArrayPacked)
    );
    let t = Tiling::new(&desc(256, 256, 4, 2, RGBA8)).unwrap();
    assert_eq!(t.total, 20);
    assert_eq!(t.subresources(), 8);
    assert_eq!(
        t.sub(2),
        Some(SubTiling {
            w: 2,
            h: 2,
            d: 1,
            start: 5
        })
    );
    assert_eq!(
        t.sub(7),
        Some(SubTiling {
            w: 1,
            h: 1,
            d: 1,
            start: 19
        })
    );
    assert_eq!(t.sub(8), None);
}

#[test]
fn block_compressed_tiling() {
    let t = Tiling::new(&desc(1024, 512, 1, 1, BC1)).unwrap();
    assert_eq!(
        t.sub(0),
        Some(SubTiling {
            w: 2,
            h: 2,
            d: 1,
            start: 0
        })
    );
    let t = Tiling::new(&desc(2048, 2048, 1, 0, BC7)).unwrap();
    // 2048, 1024, 512, 256 are whole 256x256 tiles; 128 .. 1 are packed
    assert_eq!(t.packed.standard_mips, 4);
    assert_eq!(t.packed.start, 64 + 16 + 4 + 1);
    assert_eq!(
        Tiling::new(&desc(1022, 512, 1, 1, BC1)),
        Err(TileError::Dimension)
    );
}

#[test]
fn hostile_descriptions_are_refused() {
    assert_eq!(
        Tiling::new(&desc(0, 1, 1, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(1, 0, 1, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(256, 256, 0, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(u64::MAX, 256, 1, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(32768, 256, 1, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(256, 256, 4096, 1, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(256, 256, 1, 10, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(256, 256, 1, 16, RGBA8)),
        Err(TileError::Dimension)
    );
    assert_eq!(
        Tiling::new(&desc(16384, 16384, 2048, 1, RGBA8)),
        Err(TileError::TooManyTiles)
    );
    // the largest one that fits: 16384 tiles a slice, 64 slices
    let t = Tiling::new(&desc(16384, 16384, 64, 1, RGBA8)).unwrap();
    assert_eq!(t.total, MAX_TILES);
}

#[test]
fn every_tile_locates_to_the_coordinate_that_names_it() {
    for d in [
        desc(1024, 1024, 1, 0, RGBA8),
        desc(512, 256, 3, 2, RGBA8),
        desc(2048, 1024, 1, 0, BC1),
        desc(300, 300, 1, 0, RGBA8),
    ] {
        let t = Tiling::new(&d).unwrap();
        for tile in 0..t.total {
            let c = match t.locate(tile).unwrap() {
                Loc::Standard { level, slice, x, y } => Coord {
                    x,
                    y,
                    z: 0,
                    sub: level + slice * t.mips,
                },
                Loc::Packed { i } => Coord {
                    x: i,
                    y: 0,
                    z: 0,
                    sub: t.packed.standard_mips,
                },
            };
            assert_eq!(t.index(c), Some(tile), "{d:?} tile {tile}");
        }
        assert_eq!(t.locate(t.total), None);
    }
}

#[test]
fn coordinates_outside_the_resource_name_no_tile() {
    let t = Tiling::new(&desc(1024, 1024, 1, 0, RGBA8)).unwrap();
    let c = |x, y, z, sub| Coord { x, y, z, sub };
    assert_eq!(t.index(c(7, 7, 0, 0)), Some(63));
    assert_eq!(t.index(c(8, 0, 0, 0)), None);
    assert_eq!(t.index(c(0, 8, 0, 0)), None);
    assert_eq!(t.index(c(0, 0, 1, 0)), None);
    assert_eq!(t.index(c(0, 0, 0, 11)), None);
    assert_eq!(t.index(c(0, 0, 0, u32::MAX)), None);
    // every packed subresource names the same tail
    assert_eq!(t.index(c(0, 0, 0, 4)), Some(85));
    assert_eq!(t.index(c(0, 0, 0, 10)), Some(85));
    assert_eq!(t.index(c(1, 0, 0, 4)), None);
    assert_eq!(t.index(c(0, 1, 0, 4)), None);
}

#[test]
fn regions_walk_boxes_and_runs_into_the_next_subresources() {
    let t = Tiling::new(&desc(1024, 1024, 1, 0, RGBA8)).unwrap();
    let at = Coord {
        x: 6,
        y: 7,
        z: 0,
        sub: 0,
    };
    let linear = RegionSize {
        tiles: 4,
        ..Default::default()
    };
    let tiles: Vec<_> = (0..4).map(|i| t.region_tile(at, linear, i)).collect();
    assert_eq!(tiles, [Some(62), Some(63), Some(64), Some(65)]);
    assert_eq!(t.region_tile(Coord::default(), linear, 86), None);
    assert_eq!(t.region_tile(Coord::default(), linear, u32::MAX), None);
    let bx = RegionSize {
        tiles: 4,
        use_box: true,
        w: 2,
        h: 2,
        d: 1,
    };
    let tiles: Vec<_> = (0..4)
        .map(|i| t.region_tile(Coord::default(), bx, i))
        .collect();
    assert_eq!(tiles, [Some(0), Some(1), Some(8), Some(9)]);
    // a box past the subresource's edge: those tiles are skipped, not wrapped
    let tiles: Vec<_> = (0..4).map(|i| t.region_tile(at, bx, i)).collect();
    assert_eq!(tiles, [Some(62), Some(63), None, None]);
    let edge = Coord {
        x: u32::MAX,
        ..Default::default()
    };
    assert_eq!(t.region_tile(edge, bx, 1), None);
    assert_eq!(Tiling::region_len(bx), Some(4));
    let huge = RegionSize {
        tiles: 0,
        use_box: true,
        w: u32::MAX,
        h: u16::MAX,
        d: u16::MAX,
    };
    assert_eq!(Tiling::region_len(huge), None);
}

fn heap(pool: u32, tiles: u32) -> Option<HeapRef> {
    Some(HeapRef { pool, tiles })
}

fn range(flag: RangeFlag, offset: u32, count: u32) -> Range {
    Range {
        flag,
        offset,
        count,
    }
}

fn whole(t: &Tiling) -> (Coord, RegionSize) {
    (
        Coord::default(),
        RegionSize {
            tiles: t.total,
            ..Default::default()
        },
    )
}

#[test]
fn mapping_a_whole_resource_gives_one_run_per_row() {
    let t = Tiling::new(&desc(512, 256, 1, 0, RGBA8)).unwrap();
    // level 0: 4x2 tiles, level 1: 2x1, level 2 (128x64) packed
    assert_eq!(t.total, 4 * 2 + 2 + 1);
    let mut tab = Table::new(&t);
    let runs = tab
        .update(
            &t,
            &[whole(&t)],
            &[range(RangeFlag::None, 10, u32::MAX)],
            heap(7, 100),
        )
        .unwrap();
    let r = |level, x, y, w, heap_tile| Run {
        pool: 7,
        level,
        slice: 0,
        x,
        y,
        w,
        heap_tile,
    };
    assert_eq!(
        runs,
        [r(0, 0, 0, 4, 10), r(0, 0, 1, 4, 14), r(1, 0, 0, 2, 18)]
    );
    // the packed tile is in the table, not in the runs
    assert_eq!(tab.get(10), Some(Entry { pool: 7, tile: 20 }));
}

#[test]
fn null_skip_and_reuse_follow_d3d12() {
    let t = Tiling::new(&desc(512, 256, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    tab.update(
        &t,
        &[whole(&t)],
        &[range(RangeFlag::None, 0, u32::MAX)],
        heap(1, 64),
    )
    .unwrap();
    // tiles 0-1 unmapped, 2-3 skipped (kept), 4-7 all on heap tile 9
    let runs = tab
        .update(
            &t,
            &[whole(&t)],
            &[
                range(RangeFlag::Null, 0, 2),
                range(RangeFlag::Skip, 0, 2),
                range(RangeFlag::ReuseSingle, 9, 4),
            ],
            heap(1, 64),
        )
        .unwrap();
    let un = |x, y, w| Run {
        pool: 0,
        level: 0,
        slice: 0,
        x,
        y,
        w,
        heap_tile: UNMAPPED_TILE,
    };
    let one = |x, y| Run {
        pool: 1,
        level: 0,
        slice: 0,
        x,
        y,
        w: 1,
        heap_tile: 9,
    };
    assert_eq!(
        runs,
        [un(0, 0, 2), one(0, 1), one(1, 1), one(2, 1), one(3, 1)]
    );
    assert_eq!(tab.get(2), Some(Entry { pool: 1, tile: 2 }));
    // NULL and SKIP need no heap
    tab.update(
        &t,
        &[whole(&t)],
        &[range(RangeFlag::Null, 0, u32::MAX)],
        None,
    )
    .unwrap();
    assert!((0..t.total).all(|i| !tab.get(i).unwrap().mapped()));
}

#[test]
fn the_last_mapping_of_a_tile_wins() {
    let t = Tiling::new(&desc(256, 256, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    let one = RegionSize {
        tiles: 1,
        ..Default::default()
    };
    let at = Coord {
        x: 1,
        ..Default::default()
    };
    let runs = tab
        .update(
            &t,
            &[(at, one), (at, one)],
            &[range(RangeFlag::None, 3, 1), range(RangeFlag::None, 5, 1)],
            heap(2, 8),
        )
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].heap_tile, 5);
    assert_eq!(tab.get(1), Some(Entry { pool: 2, tile: 5 }));
}

#[test]
fn a_bad_call_changes_nothing() {
    let t = Tiling::new(&desc(256, 256, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    let before = tab.clone();
    let all = [whole(&t)];
    // the fourth tile is past the heap's end
    assert_eq!(
        tab.update(&t, &all, &[range(RangeFlag::None, 0, u32::MAX)], heap(1, 3)),
        Err(MapError::HeapRange)
    );
    assert_eq!(
        tab.update(
            &t,
            &all,
            &[range(RangeFlag::None, u32::MAX, u32::MAX)],
            heap(1, u32::MAX)
        ),
        Err(MapError::HeapRange)
    );
    assert_eq!(
        tab.update(&t, &all, &[range(RangeFlag::None, 0, 4)], None),
        Err(MapError::NoHeap)
    );
    assert_eq!(
        tab.update(&t, &all, &[range(RangeFlag::None, 0, 4)], heap(0, 8)),
        Err(MapError::HeapRange)
    );
    let big = RegionSize {
        tiles: u32::MAX,
        ..Default::default()
    };
    assert_eq!(
        tab.update(
            &t,
            &[(Coord::default(), big)],
            &[range(RangeFlag::Null, 0, 1)],
            None
        ),
        Err(MapError::TooLarge)
    );
    let many = vec![
        (
            Coord::default(),
            RegionSize {
                tiles: 1 << 21,
                ..Default::default()
            }
        );
        3
    ];
    assert_eq!(
        tab.update(&t, &many, &[range(RangeFlag::Null, 0, 1)], None),
        Err(MapError::TooLarge)
    );
    assert_eq!(tab, before);
    assert_eq!(RangeFlag::from_bits(3), None);
    assert_eq!(RangeFlag::from_bits(4), Some(RangeFlag::ReuseSingle));
}

#[test]
fn out_of_range_tiles_are_skipped_and_still_take_range_tiles() {
    let t = Tiling::new(&desc(256, 256, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    let bx = RegionSize {
        tiles: 4,
        use_box: true,
        w: 2,
        h: 2,
        d: 1,
    };
    // a 2x2 box at (1, 1) of a 2x2 grid walks (1,1) (2,1) (1,2) (2,2): only (1, 1) exists,
    // and it takes the first range tile
    let runs = tab
        .update(
            &t,
            &[
                (
                    Coord {
                        x: 1,
                        y: 1,
                        z: 0,
                        sub: 0,
                    },
                    bx,
                ),
                (
                    Coord::default(),
                    RegionSize {
                        tiles: 1,
                        ..Default::default()
                    },
                ),
            ],
            &[range(RangeFlag::None, 0, u32::MAX)],
            heap(1, 8),
        )
        .unwrap();
    assert_eq!(tab.get(3), Some(Entry { pool: 1, tile: 0 }));
    // the next region's tile took range tile 4, after the box's three skipped ones
    assert_eq!(tab.get(0), Some(Entry { pool: 1, tile: 4 }));
    assert_eq!(runs.len(), 2);
}

#[test]
fn copy_tile_mappings_reads_the_source_before_writing() {
    let t = Tiling::new(&desc(512, 128, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    tab.update(
        &t,
        &[whole(&t)],
        &[range(RangeFlag::None, 20, u32::MAX)],
        heap(4, 64),
    )
    .unwrap();
    // shift the row right by one, overlapping: tiles 1..3 take 0..2's mappings
    let three = RegionSize {
        tiles: 3,
        ..Default::default()
    };
    let src = tab.read_region(&t, Coord::default(), three).unwrap();
    let runs = tab
        .write_region(
            &t,
            Coord {
                x: 1,
                ..Default::default()
            },
            three,
            &src,
        )
        .unwrap();
    assert_eq!(
        runs,
        [Run {
            pool: 4,
            level: 0,
            slice: 0,
            x: 1,
            y: 0,
            w: 3,
            heap_tile: 20
        }]
    );
    assert_eq!(tab.get(0), Some(Entry { pool: 4, tile: 20 }));
    assert_eq!(tab.get(3), Some(Entry { pool: 4, tile: 22 }));
    // out of range either side refuses the whole copy
    let before = tab.clone();
    assert_eq!(
        tab.read_region(
            &t,
            Coord {
                x: 2,
                ..Default::default()
            },
            three
        ),
        Err(MapError::Coordinates)
    );
    assert_eq!(
        tab.write_region(
            &t,
            Coord {
                x: 2,
                ..Default::default()
            },
            three,
            &src
        ),
        Err(MapError::Coordinates)
    );
    assert_eq!(
        tab.write_region(&t, Coord::default(), three, &src[..2]),
        Err(MapError::Coordinates)
    );
    assert_eq!(tab, before);
}

#[test]
fn copy_tiles_boxes_follow_the_tile_shape() {
    let t = Tiling::new(&desc(1024, 1024, 1, 0, RGBA8)).unwrap();
    let at = Coord {
        x: 7,
        y: 7,
        z: 0,
        sub: 0,
    };
    let (boxes, packed) = copy_tiles(
        &t,
        at,
        RegionSize {
            tiles: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(packed, 0);
    assert_eq!(
        boxes[0],
        TileCopy {
            index: 0,
            sub: 0,
            x: 896,
            y: 896,
            w: 128,
            h: 128
        }
    );
    assert_eq!(
        boxes[1],
        TileCopy {
            index: 1,
            sub: 1,
            x: 0,
            y: 0,
            w: 128,
            h: 128
        }
    );
    let (boxes, packed) = copy_tiles(
        &t,
        Coord {
            x: 0,
            y: 0,
            z: 0,
            sub: 3,
        },
        RegionSize {
            tiles: 2,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!((boxes.len(), packed), (1, 1));
    assert_eq!(
        copy_tiles(
            &t,
            Coord {
                x: 0,
                y: 0,
                z: 0,
                sub: 3
            },
            RegionSize {
                tiles: 3,
                ..Default::default()
            }
        ),
        Err(MapError::Coordinates)
    );
}

/// The DirectX-Graphics-Samples D3D12ReservedResources calls (rr.cpp): the packed tail mapped
/// once at (0, 0, 0, NumStandardMips) without a box, then one boxed region per standard mip,
/// the mip shown before unmapped with a NULL range in the same call.
#[test]
fn the_reserved_resources_sample_streams_one_mip_at_a_time() {
    let t = Tiling::new(&desc(1024, 1024, 1, 0, RGBA8)).unwrap();
    assert_eq!(t.packed.standard_mips, 4);
    let mut tab = Table::new(&t);
    let packed = (
        Coord {
            sub: t.packed.standard_mips,
            ..Default::default()
        },
        RegionSize {
            tiles: t.packed.tiles,
            ..Default::default()
        },
    );
    let runs = tab
        .update(
            &t,
            &[packed],
            &[range(RangeFlag::None, 0, t.packed.tiles)],
            heap(3, 64),
        )
        .unwrap();
    assert!(runs.is_empty(), "packed tiles are the executor's");
    assert_eq!(tab.get(t.packed.start), Some(Entry { pool: 3, tile: 0 }));
    let mip = |sub: u32, n: u32| {
        (
            Coord {
                sub,
                ..Default::default()
            },
            RegionSize {
                tiles: n * n,
                use_box: true,
                w: n,
                h: n as u16,
                d: 1,
            },
        )
    };
    let r = |pool, level, y, w, heap_tile| Run {
        pool,
        level,
        slice: 0,
        x: 0,
        y,
        w,
        heap_tile,
    };
    let runs = tab
        .update(
            &t,
            &[mip(2, 2)],
            &[range(RangeFlag::None, 8, 4)],
            heap(3, 64),
        )
        .unwrap();
    assert_eq!(runs, [r(3, 2, 0, 2, 8), r(3, 2, 1, 2, 10)]);
    let runs = tab
        .update(
            &t,
            &[mip(1, 4), mip(2, 2)],
            &[range(RangeFlag::None, 16, 16), range(RangeFlag::Null, 0, 4)],
            heap(3, 64),
        )
        .unwrap();
    let un = |y| r(0, 2, y, 2, UNMAPPED_TILE);
    assert_eq!(
        runs,
        [
            r(3, 1, 0, 4, 16),
            r(3, 1, 1, 4, 20),
            r(3, 1, 2, 4, 24),
            r(3, 1, 3, 4, 28),
            un(0),
            un(1),
        ]
    );
    assert_eq!(tab.get(t.packed.start), Some(Entry { pool: 3, tile: 0 }));
}

#[test]
fn a_walk_past_twice_the_resource_is_refused() {
    let t = Tiling::new(&desc(512, 256, 1, 1, RGBA8)).unwrap();
    let mut tab = Table::new(&t);
    let all = whole(&t);
    let null = [range(RangeFlag::Null, 0, u32::MAX)];
    assert!(tab.update(&t, &[all; 2], &null, None).is_ok());
    assert_eq!(
        tab.update(&t, &[all; 3], &null, None),
        Err(MapError::TooLarge)
    );
}

/// The fuzz target's calls (fuzz/fuzz_targets/tiles.rs) from a fixed xorshift stream, so the
/// i686 build runs them under Wine too (usize is 32 bits there).
#[test]
fn hostile_calls_from_a_fixed_stream_never_panic() {
    let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |max: u32| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        if max == u32::MAX {
            s as u32
        } else {
            (s as u32) % (max + 1)
        }
    };
    let blocks = [
        RGBA8,
        BC1,
        BC7,
        Block {
            w: 1,
            h: 1,
            bytes: 1,
        },
        Block {
            w: 1,
            h: 1,
            bytes: 16,
        },
    ];
    for _ in 0..3000 {
        let wide = next(7) == 0;
        let d = desc(
            if wide {
                u64::from(next(u32::MAX)) << next(31)
            } else {
                u64::from(next(16384))
            },
            if wide { next(u32::MAX) } else { next(16384) },
            if next(7) == 0 {
                next(u32::MAX)
            } else {
                next(4)
            },
            next(15),
            blocks[next(blocks.len() as u32 - 1) as usize],
        );
        let Ok(t) = Tiling::new(&d) else { continue };
        let mut tab = Table::new(&t);
        let c = |n: &mut dyn FnMut(u32) -> u32| Coord {
            x: n(32),
            y: n(32),
            z: n(1),
            sub: n(t.subresources() + 1),
        };
        let sz = |n: &mut dyn FnMut(u32) -> u32| RegionSize {
            tiles: if n(3) == 0 { n(u32::MAX) } else { n(128) },
            use_box: n(1) == 1,
            w: n(32),
            h: n(32) as u16,
            d: n(1) as u16,
        };
        let regions: Vec<_> = (0..next(3))
            .map(|_| (c(&mut next), sz(&mut next)))
            .collect();
        let flags = [
            RangeFlag::None,
            RangeFlag::Null,
            RangeFlag::Skip,
            RangeFlag::ReuseSingle,
        ];
        let ranges: Vec<_> = (0..next(3))
            .map(|_| {
                range(
                    flags[next(3) as usize],
                    next(4096),
                    if next(1) == 1 { u32::MAX } else { next(256) },
                )
            })
            .collect();
        let pool = heap(1 + next(2), next(8192));
        if let Ok(runs) = tab.update(&t, &regions, &ranges, pool) {
            assert!(
                runs.iter()
                    .all(|r| r.w >= 1 && r.level < t.mips && r.slice < t.array)
            );
        }
        let (at, size) = (c(&mut next), sz(&mut next));
        if let Ok(src) = tab.read_region(&t, at, size) {
            let to = c(&mut next);
            let _ = tab.write_region(&t, to, size, &src);
        }
        let _ = copy_tiles(&t, c(&mut next), sz(&mut next));
    }
}
