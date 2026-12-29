//! Occlusion queries on the wire and in the consumer's tracker
//! (`MINOR_OCCLUSION`, docs/designs/gpu-occlusion.md).

use vmmate_gpucmd::cmd::{BUFFER_MEMORY_ALIGN, op};
use vmmate_gpucmd::occlusion::{
    ACTIVE, CellAlloc, Dst, Entry, Flush, MAX_CELL_BYTES, MAX_CELLS, Mode, Occlusion,
    POLL_BUDGET_NS, PollBudget, SLOTS, SLOTS_RESERVE, SPIN_GAP_NS, SetMode, Tracker, VISIBLE,
    apply, flags,
};
use vmmate_gpucmd::{Any, Ext, decode_any_record, decode_record, encode_record};

const PAGE: u64 = BUFFER_MEMORY_ALIGN;

#[test]
fn minor_is_numbered_within_the_current_version() {
    // a consumer of this build advertises it
    const _: () = assert!(vmmate_gpucmd::MINOR_OCCLUSION <= vmmate_gpucmd::VERSION_MINOR);
}

#[test]
fn round_trips() {
    for o in [
        Occlusion::Cells {
            addr: PAGE,
            len: PAGE,
        },
        Occlusion::Cells {
            addr: 7 * PAGE,
            len: MAX_CELL_BYTES,
        },
        Occlusion::Begin {
            cell: 0,
            binary: false,
        },
        Occlusion::Begin {
            cell: MAX_CELLS - 1,
            binary: true,
        },
        Occlusion::End { cell: 5 },
        Occlusion::Copy {
            first: 3,
            count: 4,
            dst: Dst::Buffer { id: 9, offset: 64 },
        },
        Occlusion::Copy {
            first: 0,
            count: MAX_CELLS,
            dst: Dst::Memory {
                addr: PAGE,
                len: MAX_CELL_BYTES,
            },
        },
    ] {
        let c = Ext::Occlusion(o);
        assert_eq!(c.opcode(), op::OCCLUSION);
        assert!(Ext::is_ext(op::OCCLUSION));
        let rec = encode_record(&c);
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)), "{o:?}");
        // a decoder without the command skips it as unknown
        assert!(decode_record(&rec).is_err());
    }
}

#[test]
fn rejections() {
    let bad = |o: Occlusion| {
        assert!(
            decode_any_record(&encode_record(&Ext::Occlusion(o))).is_err(),
            "{o:?}"
        )
    };
    bad(Occlusion::Cells { addr: 0, len: PAGE });
    bad(Occlusion::Cells {
        addr: PAGE + 8,
        len: PAGE,
    });
    bad(Occlusion::Cells { addr: PAGE, len: 8 });
    bad(Occlusion::Cells {
        addr: PAGE,
        len: MAX_CELL_BYTES + PAGE,
    });
    bad(Occlusion::Cells {
        addr: u64::MAX - PAGE + 1,
        len: PAGE,
    });
    bad(Occlusion::Begin {
        cell: MAX_CELLS,
        binary: false,
    });
    bad(Occlusion::End { cell: u32::MAX });
    bad(Occlusion::Copy {
        first: 0,
        count: 0,
        dst: Dst::Buffer { id: 1, offset: 0 },
    });
    bad(Occlusion::Copy {
        first: MAX_CELLS - 1,
        count: 2,
        dst: Dst::Buffer { id: 1, offset: 0 },
    });
    bad(Occlusion::Copy {
        first: u32::MAX,
        count: 2,
        dst: Dst::Buffer { id: 1, offset: 0 },
    });
    bad(Occlusion::Copy {
        first: 0,
        count: 1,
        dst: Dst::Buffer { id: 1, offset: 4 },
    });
    bad(Occlusion::Copy {
        first: 0,
        count: 2,
        dst: Dst::Buffer {
            id: 1,
            offset: u64::MAX - 7,
        },
    });
    bad(Occlusion::Copy {
        first: 0,
        count: 1,
        dst: Dst::Memory {
            addr: PAGE + 8,
            len: PAGE,
        },
    });
    bad(Occlusion::Copy {
        first: 0,
        count: (PAGE / 8) as u32 + 1,
        dst: Dst::Memory {
            addr: PAGE,
            len: PAGE,
        },
    });
    // an unknown kind, a short payload, a binary flag that is not 0/1
    let mut rec = encode_record(&Ext::Occlusion(Occlusion::End { cell: 1 }));
    rec[8] = 9;
    assert!(decode_any_record(&rec).is_err());
    let rec = encode_record(&Ext::Occlusion(Occlusion::Begin {
        cell: 1,
        binary: true,
    }));
    let mut b = rec.clone();
    b[13] = 2;
    assert!(decode_any_record(&b).is_err());
    for n in 0..rec.len() {
        let _ = decode_any_record(&rec[..n]);
    }
}

fn counting(slot: u32) -> Option<SetMode> {
    Some(SetMode {
        mode: Mode::Counting,
        slot,
    })
}
fn boolean(slot: u32) -> Option<SetMode> {
    Some(SetMode {
        mode: Mode::Boolean,
        slot,
    })
}
const OFF: Option<SetMode> = Some(SetMode {
    mode: Mode::Disabled,
    slot: 0,
});

/// Runs a flush the way the sum kernel does, on cells and visibility slot values.
fn run(f: &Flush, vis: &[u64], cells: &mut [u64]) {
    let mut seen = std::collections::BTreeSet::new();
    for e in &f.entries {
        assert!(
            seen.insert(e.cell),
            "one entry per cell per flush (threads may not race)"
        );
        let old = cells[e.cell as usize];
        cells[e.cell as usize] = apply(e, &f.slots, vis, old);
    }
}

#[test]
fn one_query_in_one_encoder() {
    let mut t = Tracker::new(16);
    assert_eq!(t.draw(1, true), None, "nothing active");
    t.begin(3, false);
    assert_eq!(t.draw(1, true), counting(0));
    assert_eq!(t.draw(1, true), None, "the segment stays open");
    t.end(3);
    assert_eq!(t.draw(1, true), OFF, "a draw after End is not counted");
    assert_eq!(t.draw(1, true), None);
    let f = t.flush();
    assert_eq!(
        f.entries,
        vec![Entry {
            cell: 3,
            first: 0,
            count: 1,
            flags: flags::OVERWRITE
        }]
    );
    let mut cells = [99u64; 16];
    run(&f, &[42], &mut cells);
    assert_eq!(cells[3], 42);
}

#[test]
fn encoders_without_draws_use_no_slot() {
    let mut t = Tracker::new(4);
    t.begin(1, true);
    // encoders 1..3 open and end (clears, resolves) without a draw; encoder 4 draws
    assert_eq!(t.draw(4, true), boolean(0));
    // the pass breaks (a copy) and reopens: a fresh slot, Metal resets slots per encoder
    assert_eq!(t.draw(5, true), boolean(1));
    t.end(1);
    let f = t.flush();
    let mut cells = [0u64; 4];
    run(&f, &[1, 1], &mut cells);
    assert_eq!(cells[1], 1, "binary clamps the sum of two segments");
    run(&t.flush(), &[], &mut cells);
    assert_eq!(cells[1], 1, "an empty flush writes nothing");
}

#[test]
fn overlapping_queries_share_segments() {
    let mut t = Tracker::new(8);
    t.begin(0, false); // A
    assert_eq!(t.draw(1, true), counting(0));
    t.begin(1, false); // A+B
    assert_eq!(t.draw(1, true), counting(1));
    t.end(0); // B
    assert_eq!(t.draw(1, true), counting(2));
    t.end(1);
    assert_eq!(t.draw(1, true), OFF);
    let f = t.flush();
    let mut cells = [0u64; 8];
    run(&f, &[10, 20, 30], &mut cells);
    assert_eq!(cells[0], 30, "A: slots 0 and 1");
    assert_eq!(cells[1], 50, "B: slots 1 and 2");
}

#[test]
fn changes_without_draws_between_use_one_slot() {
    let mut t = Tracker::new(8);
    t.begin(0, false);
    t.end(0);
    t.begin(1, false);
    t.begin(2, false);
    t.end(1);
    assert_eq!(
        t.draw(1, true),
        counting(0),
        "only the set at the draw counts"
    );
    t.end(2);
    let f = t.flush();
    let mut cells = [9u64; 8];
    run(&f, &[7], &mut cells);
    assert_eq!(cells[..3], [0, 0, 7], "queries without draws read 0");
}

#[test]
fn mixed_modes_count() {
    let mut t = Tracker::new(8);
    t.begin(0, true);
    assert_eq!(t.draw(1, true), boolean(0));
    t.begin(1, false);
    assert_eq!(
        t.draw(1, true),
        counting(1),
        "a counting query needs counts"
    );
    t.end(1);
    t.end(0);
    let f = t.flush();
    let mut cells = [0u64; 8];
    run(&f, &[1, 500], &mut cells);
    assert_eq!(cells[0], 1);
    assert_eq!(cells[1], 500);
}

#[test]
fn queries_carry_over_command_buffers() {
    let mut t = Tracker::new(8);
    t.begin(2, false);
    t.draw(1, true);
    let f1 = t.flush(); // commit with the query open
    let mut cells = [7u64; 8];
    run(&f1, &[5], &mut cells);
    assert_eq!(cells[2], 5, "the partial sum overwrites");
    assert_eq!(
        t.draw(1, true),
        counting(0),
        "a new buffer: a new encoder, slots from 0"
    );
    t.end(2);
    let f2 = t.flush();
    assert_eq!(
        f2.entries[0].flags & flags::OVERWRITE,
        0,
        "adds to the partial sum"
    );
    run(&f2, &[6], &mut cells);
    assert_eq!(cells[2], 11);
}

#[test]
fn empty_query_writes_zero_at_its_end() {
    let mut t = Tracker::new(8);
    t.begin(4, false);
    assert!(
        t.flush().is_empty(),
        "nothing counted yet, nothing to write"
    );
    t.end(4);
    let f = t.flush();
    let mut cells = [123u64; 8];
    run(&f, &[], &mut cells);
    assert_eq!(cells[4], 0, "a query that drew nothing reads 0");
}

#[test]
fn restart_and_reuse() {
    let mut t = Tracker::new(8);
    t.begin(1, false);
    t.draw(1, true); // slot 0
    t.begin(1, false); // restart
    t.draw(1, true); // slot 1
    t.end(1);
    t.begin(1, false); // re-Begin before the flush: the ended instance is superseded
    t.draw(1, true); // slot 2
    t.end(1);
    let f = t.flush();
    assert_eq!(f.entries.len(), 1);
    let mut cells = [0u64; 8];
    run(&f, &[100, 10, 1], &mut cells);
    assert_eq!(cells[1], 1, "only the last instance counts");
}

#[test]
fn untrusted_orders() {
    let mut t = Tracker::new(4);
    t.end(1);
    t.begin(4, false);
    t.begin(1000, false);
    assert_eq!(
        t.stats.ignored, 3,
        "End without Begin, Begin outside the region"
    );
    assert_eq!(t.draw(u64::MAX, false), None);
    assert!(t.flush().is_empty());
    let mut none = Tracker::default();
    none.begin(0, false);
    assert!(!none.busy(), "no region: nothing counts");
}

#[test]
fn too_many_active_saturate() {
    let mut t = Tracker::new(MAX_CELLS);
    for c in 0..ACTIVE as u32 {
        t.begin(c, false);
        assert!(t.draw(1, true).is_some());
    }
    t.begin(ACTIVE as u32, false);
    t.end(ACTIVE as u32);
    for c in 0..ACTIVE as u32 {
        t.end(c);
    }
    let f = t.flush();
    let mut cells = vec![0u64; ACTIVE + 1];
    let vis = vec![1u64; SLOTS as usize];
    run(&f, &vis, &mut cells);
    assert_eq!(cells[ACTIVE], VISIBLE, "an uncounted query reads visible");
    assert!(cells[..ACTIVE].iter().all(|&v| v > 0 && v != VISIBLE));
}

#[test]
fn out_of_slots_saturates_and_asks_for_a_flush() {
    let mut t = Tracker::new(4);
    t.begin(0, true);
    let mut enc = 0;
    while !t.wants_flush() {
        assert!(t.draw(enc, true).is_some());
        enc += 1;
    }
    assert_eq!(enc, u64::from(SLOTS - SLOTS_RESERVE + 1));
    while t.draw(enc, true).is_some_and(|m| m.mode != Mode::Disabled) {
        enc += 1;
    }
    assert_eq!(t.draw(enc + 1, true), None, "no slot left, not counting");
    t.end(0);
    let f = t.flush();
    assert_ne!(f.entries[0].flags & flags::SATURATED, 0);
    let mut cells = [0u64; 4];
    run(&f, &[], &mut cells);
    assert_eq!(cells[0], 1, "binary visible");
}

#[test]
fn unattached_and_blind_draws_saturate() {
    // a pass opened before the first Begin carries no visibility buffer
    let mut t = Tracker::new(4);
    t.begin(0, false);
    assert_eq!(t.draw(1, false), None);
    t.end(0);
    let mut cells = [0u64; 4];
    run(&t.flush(), &[], &mut cells);
    assert_eq!(cells[0], VISIBLE);
    // Begin inside an open, unattached encoder, then a pass with the buffer
    let mut t = Tracker::new(4);
    assert_eq!(t.draw(1, false), None);
    t.begin(1, false);
    assert_eq!(
        t.draw(1, false),
        None,
        "never a SetMode into an encoder without the buffer"
    );
    assert_eq!(t.draw(2, true), counting(0));
    t.end(1);
    run(&t.flush(), &[3], &mut cells);
    assert_eq!(cells[1], VISIBLE, "partly uncounted: visible");
    // a parallel encoder's draws
    let mut t = Tracker::new(4);
    t.begin(2, true);
    t.blind();
    t.end(2);
    run(&t.flush(), &[], &mut cells);
    assert_eq!(cells[2], 1);
}

#[test]
fn counted_tracks_segments_per_flush() {
    let mut t = Tracker::new(4);
    t.begin(0, false);
    assert!(!t.counted());
    t.draw(1, true);
    assert!(t.counted());
    t.flush();
    assert!(!t.counted());
}

#[test]
fn apply_bounds() {
    // entries naming slots past the lists (a broken flush) read 0, never panic
    let e = Entry {
        cell: 0,
        first: 5,
        count: 9,
        flags: 0,
    };
    assert_eq!(apply(&e, &[0, 1], &[3], 7), 7);
    let e = Entry {
        cell: 0,
        first: 0,
        count: 2,
        flags: flags::OVERWRITE,
    };
    assert_eq!(apply(&e, &[0, 900], &[3], 7), 3);
    let e = Entry {
        cell: 0,
        first: 0,
        count: 1,
        flags: 0,
    };
    assert_eq!(apply(&e, &[0], &[u64::MAX], 2), 1, "wrapping");
}

#[test]
fn cell_alloc() {
    let mut a = CellAlloc::new(8);
    assert_eq!(a.alloc(3, 0), Some(0));
    assert_eq!(a.alloc(3, 0), Some(3));
    assert_eq!(a.alloc(3, 0), None, "two left");
    a.free(0, 3, 10);
    assert_eq!(a.alloc(3, 9), None, "held until fence 10 completed");
    assert_eq!(a.alloc(1, 10), Some(0));
    a.free(3, 3, 11);
    a.free(0, 1, 11);
    assert_eq!(a.alloc(8, 11), Some(0), "freed runs coalesce");
    assert_eq!(a.available(), 0);
    assert_eq!(a.alloc(0, 0), None);
    assert_eq!(CellAlloc::new(0).alloc(1, 0), None);
    assert_eq!(CellAlloc::new(u32::MAX).available(), u64::from(MAX_CELLS));
}

#[test]
fn poll_budget() {
    let mut p = PollBudget::default();
    // once a frame: never spent
    for i in 1..100u64 {
        assert!(!p.not_ready(i * 16_000_000));
    }
    // a spin loop: spent after ~2 ms
    let mut p = PollBudget::default();
    let mut t = 1_000;
    let mut polls = 0;
    while !p.not_ready(t) {
        t += 10_000;
        polls += 1;
    }
    assert!(p.spent());
    assert_eq!(polls, (POLL_BUDGET_NS / 10_000) as usize);
    // gaps at the edge do not count
    let mut p = PollBudget::default();
    p.not_ready(1);
    assert!(!p.not_ready(1 + SPIN_GAP_NS));
    assert!(!p.spent());
    // a clock going backwards never panics or spends
    let mut p = PollBudget::default();
    p.not_ready(u64::MAX);
    assert!(!p.not_ready(0));
}

#[test]
fn pending_names_only_ended_unsummed_cells() {
    let mut t = Tracker::new(16);
    t.begin(3, false);
    t.draw(1, true);
    assert!(!t.pending(0, 16), "an active query is not pending");
    t.end(3);
    assert!(t.pending(3, 1) && t.pending(0, 4) && t.pending(2, 8));
    assert!(!t.pending(4, 12) && !t.pending(0, 3) && !t.pending(3, 0));
    assert!(!t.pending(u32::MAX, u32::MAX), "no wrap");
    t.flush();
    assert!(!t.pending(0, 16), "summed at the flush");
}
