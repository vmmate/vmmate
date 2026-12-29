//! S5: queries, predication and suspended/resumed passes → expected `Enc12` call
//! traces on the mock. A child of the d12n tests, so it shares their registry and helpers.

use super::*;
use crate::d12n::d3d::query_kind;
use crate::d12n::enc::{Enc12, PassDesc};
use crate::d12n::list::encode_linked;
use crate::d12n::list::suspend::{ChainFail, ChainJobs, Link, PassShape, encode_chain, links};
use crate::d12n::reg::Kernels12;

/// Query heaps (their results buffers) and the predicate kernel's stand-in.
const QH: u32 = 70;
const QH2: u32 = 71;
const TSH: u32 = 72;
const KERNEL: u32 = 99;
const BINARY: u32 = 98;
const TICKS: u32 = 97;

fn reg5() -> Reg12<MockB> {
    let r = reg();
    r.insert(QH, buf(QH, 0x4000_0000, 64 * 8));
    r.insert(QH2, buf(QH2, 0x4100_0000, 64 * 8));
    r.insert(TSH, buf(TSH, 0x4200_0000, 64 * 8));
    r
}

fn reg_kernel() -> Reg12<MockB> {
    let r = reg5();
    assert!(r.set_kernels(Kernels12 {
        predicate: M(KERNEL),
        binary: M(BINARY),
        ticks: M(TICKS),
    }));
    assert!(
        !r.set_kernels(Kernels12 {
            predicate: M(0),
            binary: M(0),
            ticks: M(0),
        }),
        "set once"
    );
    r
}

/// Encodes `cmds` on its own with a 16-entry job counter heap.
fn run5(
    reg: &Reg12<MockB>,
    cmds: &[Cmd12],
    mode: BarrierMode,
) -> (
    MockEnc12,
    Result<ListOut<MockB>, ListFail>,
    RecordPages<VecPages>,
) {
    let mut enc = MockEnc12::on(reg, PAGES);
    enc.stamp_cap = 16;
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let r = encode_list(
        reg,
        &mut cmds.to_vec()[..],
        &mut enc,
        &mut pages,
        &mut NoHooks,
        mode,
    );
    assert_h1(&enc.calls);
    (enc, r, pages)
}

fn ok5(reg: &Reg12<MockB>, cmds: &[Cmd12]) -> (MockEnc12, RecordPages<VecPages>) {
    let (enc, r, pages) = run5(reg, cmds, BarrierMode::Full);
    r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    (enc, pages)
}

fn fail5(reg: &Reg12<MockB>, cmds: &[Cmd12]) -> ListFail {
    run5(reg, cmds, BarrierMode::Full)
        .1
        .err()
        .expect("the list must fail")
}

fn begin_q(heap: u32, index: u32) -> Cmd12<'static> {
    Cmd12::BeginQuery {
        heap,
        kind: query_kind::OCCLUSION,
        index,
    }
}

fn end_q(heap: u32, index: u32) -> Cmd12<'static> {
    Cmd12::EndQuery {
        heap,
        kind: query_kind::OCCLUSION,
        index,
    }
}

fn stamp(index: u32) -> Cmd12<'static> {
    Cmd12::EndQuery {
        heap: TSH,
        kind: query_kind::TIMESTAMP,
        index,
    }
}

fn resolve_q(heap: u32, kind: u32, first: u32, count: u32, dst_offset: u64) -> Cmd12<'static> {
    Cmd12::ResolveQuery {
        heap,
        kind,
        first,
        count,
        dst: BUF,
        dst_offset,
    }
}

fn count(t: &[String], what: &str) -> usize {
    t.iter().filter(|s| *s == what).count()
}

#[test]
#[should_panic(expected = "is not resident")]
fn the_mock_refuses_a_buffer_outside_the_residency_set() {
    let without_heaps = reg();
    let reg = reg5();
    let mut enc = MockEnc12::on(&without_heaps, PAGES);
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let _ = encode_list(
        &reg,
        &mut with(
            gfx_setup(),
            [targets(RTV, 0), begin_q(QH, 0), draw(), end_q(QH, 0)],
        )[..],
        &mut enc,
        &mut pages,
        &mut NoHooks,
        BarrierMode::Full,
    );
}

// ---- occlusion ----

#[test]
fn occlusion_counts_into_the_pass_visibility_buffer() {
    let cmds = with(
        gfx_setup(),
        [
            begin_q(QH, 3),
            targets(RTV, 0),
            draw(),
            end_q(QH, 3),
            draw(),
        ],
    );
    let t = ok5(&reg5(), &cmds).0.trace();
    assert_eq!(
        &t[..8],
        [
            "begin",
            "residency",
            "compute",
            "qbar",
            "fill b70=0",
            "ebar(B->DB)",
            "end",
            "render[c0:t10 load, vis:b70]",
        ],
        "the slot is zeroed once at the list start, before any pass: {t:#?}"
    );
    assert_eq!(&t[8..10], ["qbar", "vis Counting@24"]);
    let first = t.iter().position(|s| s == "draw").unwrap();
    assert_eq!(t[first + 1], "vis off", "End disables counting: {t:#?}");
    assert_eq!(count(&t, "draw"), 2);
}

#[test]
fn begin_inside_a_pass_on_its_heap_does_not_split_it() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            Cmd12::BeginQuery {
                heap: QH,
                kind: query_kind::BINARY_OCCLUSION,
                index: 0,
            },
            draw(),
            Cmd12::EndQuery {
                heap: QH,
                kind: query_kind::BINARY_OCCLUSION,
                index: 0,
            },
            draw(),
        ],
    );
    let (enc, _) = ok5(&reg5(), &cmds);
    let p = passes(&enc.calls);
    assert_eq!(p.len(), 1, "{:#?}", enc.trace());
    assert_eq!(p[0].visibility, Some((QH, true)), "accumulate");
    let t = enc.trace();
    assert!(
        t.contains(&"vis Counting@0".to_string()),
        "binary queries count too: {t:#?}"
    );
}

#[test]
fn a_query_across_a_pass_split_keeps_counting() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            begin_q(QH, 1),
            draw(),
            uav_barrier(BUF),
            draw(),
            end_q(QH, 1),
        ],
    );
    let (enc, _) = ok5(&reg5(), &cmds);
    let p = passes(&enc.calls);
    assert_eq!(p.len(), 2, "the full-mode barrier splits the pass");
    assert!(p.iter().all(|p| p.visibility == Some((QH, true))));
    assert_eq!(
        count(&enc.trace(), "vis Counting@8"),
        2,
        "{:#?}",
        enc.trace()
    );
}

#[test]
fn begin_on_another_heap_splits_the_pass() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            begin_q(QH, 0),
            draw(),
            end_q(QH, 0),
            begin_q(QH2, 0),
            draw(),
            end_q(QH2, 0),
        ],
    );
    let (enc, _) = ok5(&reg5(), &cmds);
    let vis: Vec<_> = passes(&enc.calls).iter().map(|p| p.visibility).collect();
    assert_eq!(vis, [Some((QH, true)), Some((QH2, true))]);
    let t = enc.trace();
    assert_eq!(
        &t[4..7],
        ["fill b70=0", "fill b71=0", "ebar(B->DB)"],
        "{t:#?}"
    );
}

#[test]
fn begin_after_a_resolve_zeroes_its_slot_in_place() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            resolve_q(QH, query_kind::OCCLUSION, 0, 2, 0),
            begin_q(QH, 1),
            draw(),
            end_q(QH, 1),
            resolve_q(QH, query_kind::OCCLUSION, 1, 1, 64),
            begin_q(QH, 1),
            draw(),
            end_q(QH, 1),
        ],
    );
    let t = ok5(&reg5(), &cmds).0.trace();
    let fills: Vec<usize> = (0..t.len()).filter(|&i| t[i] == "fill b70=0").collect();
    assert_eq!(
        fills.len(),
        2,
        "both Begins follow a read of the slot: {t:#?}"
    );
    for i in fills {
        assert_eq!(t[i - 1], "ebar(DB->B)", "after the resolve copy: {t:#?}");
        assert_eq!(t[i + 1], "ebar(B->DB)", "before the next read: {t:#?}");
    }
    assert_eq!(count(&t, "copy b70->b20"), 2);
}

#[test]
fn query_rules() {
    let reg = reg5();
    let pass = |q: Vec<Cmd12<'static>>| with(with(gfx_setup(), [targets(RTV, 0)]), q);
    assert_eq!(
        fail5(&reg, &pass(vec![begin_q(QH, 0), begin_q(QH2, 0), draw()])),
        ListFail::Fallback(Cause::QueryOverlap)
    );
    assert_eq!(
        fail5(&reg, &pass(vec![begin_q(QH, 64)])),
        ListFail::Malformed("query index past its heap")
    );
    assert_eq!(
        fail5(&reg, &pass(vec![end_q(QH, 0)])),
        ListFail::Malformed("EndQuery without its BeginQuery")
    );
    assert_eq!(
        fail5(&reg, &pass(vec![begin_q(QH, 0), draw()])),
        ListFail::Malformed("occlusion query open at the list end")
    );
    assert_eq!(
        fail5(
            &reg,
            &pass(vec![
                begin_q(QH, 0),
                resolve_q(QH, 0, 0, 1, 0),
                end_q(QH, 0)
            ])
        ),
        ListFail::Malformed("ResolveQueryData of a query in progress")
    );
    assert_eq!(
        fail5(&reg, &pass(vec![resolve_q(QH, 0, 0, 2, 0x10000 - 8)])),
        ListFail::Malformed("ResolveQueryData past its destination")
    );
    assert_eq!(
        fail5(&reg, &pass(vec![resolve_q(QH, 0, 0, 1, 4)])),
        ListFail::Malformed("ResolveQueryData past its destination")
    );
    for kind in [3, 4, 8, 10] {
        assert_eq!(
            fail5(&reg, &pass(vec![resolve_q(QH, kind, 0, 1, 0)])),
            ListFail::Fallback(Cause::Query),
            "query type {kind}"
        );
        let b = Cmd12::BeginQuery {
            heap: QH,
            kind,
            index: 0,
        };
        assert_eq!(
            fail5(&reg, &pass(vec![b])),
            ListFail::Fallback(Cause::Query)
        );
    }
    let (enc, _) = ok5(&reg, &pass(vec![resolve_q(QH, 1, 0, 0, 0)]));
    assert!(
        !enc.trace().iter().any(|s| s.starts_with("copy")),
        "an empty resolve copies nothing"
    );
}

#[test]
fn occlusion_resolve_is_a_gpu_copy() {
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            begin_q(QH, 2),
            draw(),
            end_q(QH, 2),
            resolve_q(QH, query_kind::OCCLUSION, 2, 1, 16),
        ],
    );
    let (enc, _) = ok5(&reg5(), &cmds);
    let copy = enc
        .calls
        .iter()
        .find(|c| matches!(c, Call::CopyBuffer { .. }))
        .cloned();
    assert_eq!(
        copy,
        Some(Call::CopyBuffer {
            src: QH,
            src_off: 16,
            dst: BUF,
            dst_off: 16,
            len: 8,
        })
    );
    let t = enc.trace();
    let at = t.iter().position(|s| s == "copy b70->b20").unwrap();
    assert_eq!(
        &t[at - 2..at],
        ["compute", "qbar"],
        "H1 orders the results: {t:#?}"
    );
}

#[test]
fn binary_resolve_normalises_through_the_kernel() {
    let bin = |begin: bool, index: u32| {
        let (heap, kind) = (QH, query_kind::BINARY_OCCLUSION);
        if begin {
            Cmd12::BeginQuery { heap, kind, index }
        } else {
            Cmd12::EndQuery { heap, kind, index }
        }
    };
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            bin(true, 3),
            draw(),
            uav_barrier(BUF),
            draw(),
            bin(false, 3),
            resolve_q(QH, query_kind::BINARY_OCCLUSION, 2, 2, 16),
        ],
    );
    let (enc, _) = ok5(&reg_kernel(), &cmds);
    let t = enc.trace();
    assert!(
        !t.iter().any(|s| s.starts_with("copy")),
        "no raw copy: {t:#?}"
    );
    let cpso = format!("cpso{BINARY}");
    let k = t
        .iter()
        .position(|s| *s == cpso)
        .unwrap_or_else(|| panic!("the kernel runs: {t:#?}"));
    assert_eq!(
        &t[k - 2..k + 6],
        [
            "compute",
            "qbar",
            cpso.as_str(),
            "addr2",
            "addr3",
            "addr4",
            "dispatch",
            "ebar(D->DB)"
        ],
        "{t:#?}"
    );
    let dst = match reg5().get(BUF).as_deref() {
        Some(Obj12::Buffer(b)) => b.addr,
        _ => unreachable!("BUF is a buffer"),
    };
    assert_eq!(
        &enc.calls[k + 1..k + 3],
        [
            Call::SetAddress(2, 0x4000_0000 + 16),
            Call::SetAddress(3, dst + 16)
        ],
        "the heap from query 2, the destination at its offset"
    );
    assert_eq!(
        fail5(&reg5(), &cmds),
        ListFail::Fallback(Cause::Query),
        "no kernel built"
    );
}

#[test]
fn occlusion_index_past_the_visibility_offset_cap_goes_to_the_replay() {
    const BIG: u32 = 73;
    let reg = reg5();
    reg.insert(BIG, buf(BIG, 0x4300_0000, 8200 * 8));
    let q = |index: u32| {
        with(
            gfx_setup(),
            [
                targets(RTV, 0),
                begin_q(BIG, index),
                draw(),
                end_q(BIG, index),
            ],
        )
    };
    let t = ok5(&reg, &q(8191)).0.trace();
    assert!(t.contains(&"vis Counting@65528".to_string()), "{t:#?}");
    assert_eq!(
        fail5(&reg, &q(8192)),
        ListFail::Fallback(Cause::QueryOffset)
    );
    assert_eq!(
        fail5(&reg, &q(u32::MAX)),
        ListFail::Malformed("query index past its heap"),
        "no overflow on an app index of u32::MAX"
    );
}

// ---- timestamps ----

/// S5b: a COMPUTE queue's list on the MTL4 queue stamps like any other. MTL4
/// command buffers have no queue type, so the empty render encoder of an out-of-pass stamp is
/// legal there; its H1 barrier puts each stamp after the dispatches before it, and the next
/// dispatch opens a new compute encoder behind its own barrier, after the stamp. No stamp lands
/// in a compute encoder (the mock refuses one: it reads 0 on the GPU).
#[test]
fn timestamps_on_a_compute_list_follow_its_dispatches() {
    let cmds = with(
        compute_setup(),
        [
            stamp(0),
            dispatch(),
            stamp(1),
            dispatch(),
            dispatch(),
            stamp(2),
            resolve_q(TSH, query_kind::TIMESTAMP, 0, 3, 0),
        ],
    );
    let (enc, r, _) = run5(&reg5(), &cmds, BarrierMode::Full);
    let out = r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    let t = enc.trace();
    let at = |s: &str| {
        t.iter()
            .position(|c| c == s)
            .unwrap_or_else(|| panic!("{s} missing: {t:#?}"))
    };
    let d: Vec<usize> = (0..t.len()).filter(|&i| t[i] == "dispatch").collect();
    assert_eq!(d.len(), 3, "{t:#?}");
    let s: Vec<usize> = (0..3).map(|i| at(&format!("stamp{i}"))).collect();
    assert!(
        s[0] < d[0] && d[0] < s[1] && s[1] < d[1] && d[2] < s[2],
        "stamps in list order around the dispatches: {t:#?}"
    );
    for (i, &k) in s.iter().enumerate() {
        assert_eq!(
            &t[k - 2..=k + 1],
            ["render[]", "qbar", &format!("stamp{i}"), "end"],
            "an empty render encoder behind H1, ended at once: {t:#?}"
        );
    }
    assert_eq!(
        count(&t, "compute"),
        4,
        "one per run of dispatches, the stamp fence's and the ResolveQuery copy's: {t:#?}"
    );
    assert_eq!(out.stats.stamp_passes, 3);
    assert_eq!(count(&t, "render[]"), 3, "no other render encoder: {t:#?}");
    assert!(
        at("resolve stamps 0+3->b72@0") > s[2],
        "resolved after the last stamp: {t:#?}"
    );
}

#[test]
fn timestamps_go_through_the_job_counter_heap() {
    let cmds = with(
        gfx_setup(),
        [
            stamp(4),
            targets(RTV, 0),
            draw(),
            stamp(5),
            draw(),
            resolve_q(TSH, query_kind::TIMESTAMP, 4, 2, 0),
            stamp(9),
        ],
    );
    let (enc, r, _) = run5(&reg5(), &cmds, BarrierMode::Full);
    let out = r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    let t = enc.trace();
    assert_eq!(
        &t[..6],
        ["begin", "residency", "render[]", "qbar", "stamp0", "end"],
        "outside a pass: an empty encoder of its own behind the H1 barrier, ended at once: {t:#?}"
    );
    assert_eq!(
        out.stats.stamp_passes, 2,
        "stamps 4 and 9; 5 is in the pass"
    );
    assert!(t.contains(&"stamp1".to_string()));
    let resolve = t
        .iter()
        .position(|s| s == "resolve stamps 0+2->b72@32")
        .unwrap_or_else(|| panic!("one resolve for the two entries: {t:#?}"));
    assert_eq!(
        &t[resolve - 5..resolve],
        ["end", "compute", "qbar", "fence stamps", "end"],
        "after the pass ended, behind a fence an encoder opened after it updates: {t:#?}"
    );
    assert_eq!(&t[resolve + 1..resolve + 3], ["compute", "qbar"]);
    assert_eq!(t[resolve + 3], "copy b72->b20");
    assert_eq!(
        &t[t.len() - 15..],
        [
            "copy b72->b20",
            "end",
            "render[]",
            "qbar",
            "stamp2",
            "end",
            "endbuf",
            "begin",
            "residency",
            "compute",
            "qbar",
            "fence stamps",
            "end",
            "resolve stamps 2+1->b72@72",
            "endbuf"
        ],
        "after the copy encoder ends, in its own encoder, resolved at the list end in a new command buffer (one resolve per buffer) behind the fence of an encoder opened after it: {t:#?}"
    );
}

#[test]
fn every_counter_heap_resolve_gets_its_own_command_buffer() {
    let cmds = with(
        gfx_setup(),
        [
            stamp(1),
            stamp(5),
            resolve_q(TSH, query_kind::TIMESTAMP, 1, 1, 0),
            stamp(7),
        ],
    );
    let (enc, r, _) = run5(&reg5(), &cmds, BarrierMode::Full);
    let out = r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    let t = enc.trace();
    let buffers: Vec<Vec<&String>> = t
        .split(|s| s == "endbuf")
        .filter(|b| !b.is_empty())
        .map(|b| {
            b.iter()
                .filter(|s| s.starts_with("resolve stamps"))
                .collect()
        })
        .collect();
    assert_eq!(
        buffers,
        [
            vec!["resolve stamps 0+1->b72@8"],
            vec!["resolve stamps 1+1->b72@40"],
            vec!["resolve stamps 2+1->b72@56"]
        ],
        "slots 0 and 1 sit at offsets 8 and 40, so two runs; one resolve per buffer: {t:#?}"
    );
    assert_eq!(out.buffers, 3);
    let copy = t.iter().position(|s| s == "copy b72->b20").unwrap();
    let second = t
        .iter()
        .position(|s| s == "resolve stamps 1+1->b72@40")
        .unwrap();
    assert!(
        copy > second && !t[second..copy].contains(&"endbuf".to_string()),
        "the copy follows both resolves, in the second buffer: {t:#?}"
    );
}

#[test]
fn a_timestamp_never_goes_into_a_compute_encoder() {
    let cmds = with(
        with(gfx_setup(), compute_setup()),
        [dispatch(), stamp(3), dispatch(), stamp(4)],
    );
    let t = ok5(&reg5(), &cmds).0.trace();
    let at = |s: &str| {
        t.iter()
            .position(|x| x == s)
            .unwrap_or_else(|| panic!("{s}: {t:#?}"))
    };
    assert_eq!(
        &t[at("stamp0") - 3..at("stamp0")],
        ["end", "render[]", "qbar"],
        "the dispatch's encoder ends first, the stamp gets its own: {t:#?}"
    );
    assert_eq!(
        &t[at("stamp1") - 3..at("stamp1")],
        ["end", "render[]", "qbar"],
        "{t:#?}"
    );
    assert_eq!(
        &t[at("stamp0") + 1..at("stamp0") + 4],
        ["end", "compute", "qbar"],
        "the next dispatch opens a new encoder after it: {t:#?}"
    );
    assert!(
        t.contains(&"resolve stamps 0+2->b72@24".to_string()),
        "{t:#?}"
    );
}

/// The mock rule behind the stamp encoder: a command-buffer `writeTimestampIntoHeap:` holds no
/// later work back, so it can land after the next pass's stamp (23 of 500 probe runs).
#[test]
#[should_panic(expected = "a command-buffer timestamp")]
fn the_mock_refuses_a_command_buffer_timestamp() {
    let mut enc = MockEnc12::default();
    enc.stamp_cap = 1;
    enc.begin_buffer();
    enc.timestamp();
}

#[test]
#[should_panic(expected = "without its H1 queue barrier")]
fn the_mock_refuses_a_timestamp_before_the_ordering_barrier() {
    let mut enc = MockEnc12::default();
    enc.stamp_cap = 1;
    enc.begin_buffer();
    assert!(enc.open_render(&PassDesc {
        colors: Vec::new(),
        depth: None,
        stencil: None,
        width: 1,
        height: 1,
        samples: 1,
        visibility: None,
        suspending: false,
        resuming: false,
    }));
    enc.timestamp();
}

#[test]
fn timestamps_without_a_heap_go_to_the_replay() {
    let reg = reg5();
    let mut enc = MockEnc12::on(&reg, PAGES);
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let r = encode_list(
        &reg,
        &mut with(gfx_setup(), [stamp(0)])[..],
        &mut enc,
        &mut pages,
        &mut NoHooks,
        BarrierMode::Full,
    );
    assert_eq!(r.err(), Some(ListFail::Fallback(Cause::TimestampHeap)));
    assert_eq!(
        fail5(&reg, &[stamp(64)]),
        ListFail::Malformed("query index past its heap")
    );
}

// ---- predication ----

fn ib() -> Cmd12<'static> {
    Cmd12::IndexBuffer {
        va: 0x5_0000_0000,
        size: 1024,
        format: 57,
    }
}

fn predicate(buffer: u32, offset: u64, op: u32) -> Cmd12<'static> {
    Cmd12::Predicate { buffer, offset, op }
}

fn words(pages: &RecordPages<VecPages>, addr: u64, n: usize) -> Vec<u32> {
    pages
        .pages
        .read(addr, n * 4)
        .chunks(4)
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

#[test]
fn predicated_draws_and_dispatches_become_indirect() {
    let reg = reg_kernel();
    let cmds = with(
        with(gfx_setup(), compute_setup()),
        [
            ib(),
            targets(RTV, 0),
            predicate(BUF, 8, 1),
            draw(),
            Cmd12::DrawIndexed {
                indices: 6,
                instances: 2,
                first_index: 3,
                base_vertex: -1,
                first_instance: 4,
            },
            dispatch(),
            predicate(0, 0, 0),
            draw(),
        ],
    );
    let (enc, pages) = ok5(&reg, &cmds);
    let t = enc.trace();
    assert_eq!(
        &t[2..12],
        [
            "compute",
            "qbar",
            "cpso99",
            "addr2",
            "addr3",
            "addr4",
            "addr5",
            "dispatch",
            "ebar(D->DB)",
            "end",
        ],
        "{t:#?}"
    );
    let addr = |i: u32| {
        enc.calls.iter().find_map(|c| match c {
            Call::SetAddress(j, a) if *j == i => Some(*a),
            _ => None,
        })
    };
    assert_eq!(addr(2), Some(0x1000_0000 + 8), "the predicate value");
    let block = addr(3).unwrap();
    assert_eq!(addr(4), Some(block), "arguments rewritten in place");
    assert_eq!(
        words(&pages, block, 15),
        [3, 1, 0, 0, 0, 6, 2, 3, u32::MAX, 4, 4, 4, 1, 0, 0]
    );
    assert_eq!(
        words(&pages, addr(5).unwrap(), 4),
        [1, 3, 5, 5],
        "op, count, words, stride"
    );
    assert!(enc.calls.contains(&Call::Dispatch([1, 1, 1], [64, 1, 1])));
    assert!(
        enc.calls
            .contains(&Call::DrawIndirect(Prim::Triangle, block))
    );
    assert!(enc.calls.contains(&Call::DrawIndexedIndirect(
        Prim::Triangle,
        IndexType::U16,
        0x1000_0000,
        1024,
        block + 20
    )));
    assert!(
        enc.calls
            .contains(&Call::DispatchIndirect(block + 40, [8, 8, 1]))
    );
    assert!(
        enc.calls.contains(&Call::ComputePso(CPSO)),
        "the app's PSO is set again"
    );
    assert_eq!(
        count(&t, "draw"),
        1,
        "after SetPredication(null) draws are direct"
    );
}

#[test]
fn the_kernel_orders_after_earlier_work_in_its_encoder_in_every_mode() {
    let reg = reg_kernel();
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            resolve_q(QH, query_kind::OCCLUSION, 0, 1, 8),
            transition(BUF, state::COPY_DEST, state::INDIRECT_ARGUMENT),
            predicate(BUF, 8, 0),
            draw(),
        ],
    );
    for mode in [BarrierMode::Full, BarrierMode::Exact] {
        let (enc, r, _) = run5(&reg, &cmds, mode);
        r.unwrap();
        let t = enc.trace();
        let k = t.iter().position(|s| s == "cpso99").unwrap();
        assert_eq!(t[k - 1], "ebar(DB->D)", "{mode:?}: {t:#?}");
        assert_eq!(t[k + 6], "ebar(D->DB)", "{mode:?}: {t:#?}");
    }
}

#[test]
fn predicated_execute_indirect_copies_its_arguments_through_the_kernel() {
    let reg = reg_kernel();
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            predicate(BUF2, 0, 0),
            Cmd12::ExecuteIndirect {
                stride: 32,
                max: 3,
                args: BUF,
                args_offset: 0x100,
                count: 0,
                count_offset: 0,
                sig: sig1(indirect_arg::DRAW),
            },
        ],
    );
    let (enc, pages) = ok5(&reg, &cmds);
    let addrs: Vec<(u32, u64)> = enc
        .calls
        .iter()
        .filter_map(|c| match c {
            Call::SetAddress(i, a) if (2..=5).contains(i) => Some((*i, *a)),
            _ => None,
        })
        .collect();
    assert_eq!(
        addrs.len(),
        4,
        "one kernel dispatch (the region has no direct draws)"
    );
    assert_eq!(addrs[1], (3, 0x1000_0100), "the app's argument buffer");
    let dst = addrs[2].1;
    assert_eq!(
        words(&pages, addrs[3].1, 4),
        [0, 3, 4, 8],
        "4 words, 32-byte stride"
    );
    let ind: Vec<u64> = enc
        .calls
        .iter()
        .filter_map(|c| match c {
            Call::DrawIndirect(_, a) => Some(*a),
            _ => None,
        })
        .collect();
    assert_eq!(ind, [dst, dst + 20, dst + 40]);
}

#[test]
fn predication_rules() {
    let reg = reg_kernel();
    let gfx = |c: Vec<Cmd12<'static>>| with(with(gfx_setup(), [targets(RTV, 0)]), c);
    assert_eq!(
        fail5(&reg5(), &gfx(vec![predicate(BUF, 0, 0), draw()])),
        ListFail::Fallback(Cause::Predication),
        "no kernel"
    );
    ok5(
        &reg5(),
        &gfx(vec![predicate(BUF, 0, 0), predicate(0, 0, 0), draw()]),
    );
    assert_eq!(
        fail5(&reg, &gfx(vec![predicate(BUF, 4, 0), draw()])),
        ListFail::Malformed("predicate outside its buffer")
    );
    assert_eq!(
        fail5(&reg, &gfx(vec![predicate(BUF, 0x10000 - 4, 0), draw()])),
        ListFail::Malformed("predicate outside its buffer")
    );
    assert_eq!(
        fail5(&reg, &gfx(vec![predicate(BUF, 0, 2), draw()])),
        ListFail::Malformed("predication op")
    );
    let copy = Cmd12::CopyBuffer {
        dst: BUF2,
        dst_offset: 0,
        src: BUF,
        src_offset: 0,
        size: 16,
    };
    let clear = Cmd12::ClearRtv {
        view: RTV,
        color: [0.0; 4],
        rects: List::Slice(&[]),
    };
    for (c, cause) in [
        (copy, Cause::PredicatedCopy),
        (clear, Cause::PredicatedClear),
    ] {
        assert_eq!(
            fail5(&reg, &gfx(vec![predicate(BUF, 0, 0), c])),
            ListFail::Fallback(cause)
        );
    }
    ok5(
        &reg,
        &gfx(vec![predicate(BUF, 0, 0), predicate(0, 0, 0), copy, clear]),
    );
    const HUGE: u32 = 80;
    reg.insert(HUGE, buf(HUGE, 0x10_0000_0000, 1 << 36));
    let huge = Cmd12::ExecuteIndirect {
        stride: 0xffff_fffc,
        max: 8,
        args: HUGE,
        args_offset: 0,
        count: 0,
        count_offset: 0,
        sig: sig1(indirect_arg::DRAW),
    };
    assert_eq!(
        fail5(&reg, &gfx(vec![predicate(BUF, 0, 0), huge])),
        ListFail::Fallback(Cause::IndirectMax),
        "command 7's word offset does not fit the kernel's 32-bit index"
    );
}

#[test]
fn predication_inside_a_pass_runs_ahead_without_splitting_it() {
    let reg = reg_kernel();
    let cmds = with(
        gfx_setup(),
        [
            targets(RTV, 0),
            draw(),
            predicate(BUF, 0, 0),
            draw(),
            predicate(0, 0, 0),
            draw(),
            predicate(BUF, 8, 1),
            draw(),
            Cmd12::ExecuteIndirect {
                stride: 32,
                max: 2,
                args: BUF2,
                args_offset: 0x0,
                count: 0,
                count_offset: 0,
                sig: sig1(indirect_arg::DRAW),
            },
            predicate(0, 0, 0),
            draw(),
        ],
    );
    for mode in [BarrierMode::Full, BarrierMode::Exact] {
        let (enc, r, pages) = run5(&reg, &cmds, mode);
        r.unwrap_or_else(|e| panic!("{mode:?}: {e:?}"));
        let t = enc.trace();
        let opens: Vec<&String> = t.iter().filter(|s| s.starts_with("render")).collect();
        assert_eq!(opens, ["render[c0:t10 load]"], "{mode:?}: no split: {t:#?}");
        let pass = t.iter().position(|s| s.starts_with("render")).unwrap();
        let kernel = ["addr2", "addr3", "addr4", "addr5", "dispatch"];
        let mut ahead = vec!["begin", "residency", "compute", "qbar", "cpso99"];
        for _ in 0..3 {
            ahead.extend(kernel);
        }
        ahead.push("end");
        assert_eq!(
            &t[..pass],
            ahead,
            "{mode:?}: one compute encoder, no barrier between"
        );
        assert_eq!(count(&t, "compute"), 1, "{mode:?}: {t:#?}");
        let dsts: Vec<u64> = enc
            .calls
            .iter()
            .filter_map(|c| match c {
                Call::SetAddress(4, a) => Some(*a),
                _ => None,
            })
            .collect();
        let values: Vec<u64> = enc
            .calls
            .iter()
            .filter_map(|c| match c {
                Call::SetAddress(2, a) => Some(*a),
                _ => None,
            })
            .collect();
        assert_eq!(values, [0x1000_0000, 0x1000_0008, 0x1000_0008]);
        assert_eq!(words(&pages, dsts[0], 4), [3, 1, 0, 0], "region 1's draw");
        let ind: Vec<u64> = enc
            .calls
            .iter()
            .filter_map(|c| match c {
                Call::DrawIndirect(_, a) => Some(*a),
                _ => None,
            })
            .collect();
        assert_eq!(
            ind,
            [dsts[0], dsts[1], dsts[2], dsts[2] + 20],
            "{mode:?}: the draws read the slots filled ahead"
        );
        assert_eq!(
            count(&t, "draw"),
            3,
            "{mode:?}: the unpredicated draws stay direct"
        );
    }
}

#[test]
fn a_predicate_or_argument_buffer_written_inside_the_pass_still_splits_it() {
    let reg = reg_kernel();
    let cases = [
        with(
            gfx_setup(),
            [
                targets(RTV, 0),
                draw(),
                transition(BUF, state::COPY_DEST, state::INDIRECT_ARGUMENT),
                predicate(BUF, 0, 0),
                draw(),
                predicate(0, 0, 0),
                draw(),
            ],
        ),
        with(
            gfx_setup(),
            [
                targets(RTV, 0),
                predicate(BUF, 0, 0),
                draw(),
                transition(BUF2, state::COPY_DEST, state::INDIRECT_ARGUMENT),
                Cmd12::ExecuteIndirect {
                    stride: 32,
                    max: 2,
                    args: BUF2,
                    args_offset: 0x0,
                    count: 0,
                    count_offset: 0,
                    sig: sig1(indirect_arg::DRAW),
                },
                predicate(0, 0, 0),
                draw(),
            ],
        ),
    ];
    for cmds in cases {
        let (enc, r, _) = run5(&reg, &cmds, BarrierMode::Exact);
        r.unwrap();
        let t = enc.trace();
        let opens: Vec<usize> = t
            .iter()
            .enumerate()
            .filter(|(_, s)| s.starts_with("render"))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(opens.len(), 2, "the kernel splits the pass: {t:#?}");
        assert!(
            t[opens[0]..opens[1]].iter().any(|s| s == "cpso99"),
            "the kernel runs at its record, inside the pass: {t:#?}"
        );
    }
}

// ---- suspend / resume ----

fn pass(flags: u32, rtv: u32, body: Vec<Cmd12<'static>>) -> Vec<Cmd12<'static>> {
    let mut v = vec![Cmd12::BeginPass { flags }, targets(rtv, 0)];
    v.extend(body);
    v.push(Cmd12::EndPass);
    v
}

const S: u32 = pass_flags::SUSPENDING;
const R: u32 = pass_flags::RESUMING;

fn links_of(reg: &Reg12<MockB>, lists: &[Vec<Cmd12<'static>>]) -> Vec<Result<Link, Cause>> {
    let mut copies: Vec<Vec<Cmd12>> = lists.to_vec();
    let mut refs: Vec<&mut [Cmd12]> = copies.iter_mut().map(Vec::as_mut_slice).collect();
    links(reg, &mut refs)
}

/// Encodes a group into one mock (which checks Metal's chain rule across the lists), up to the
/// first list that fails: the executor then sends the rest of its chain to the replay too.
fn run_group(
    reg: &Reg12<MockB>,
    lists: &[Vec<Cmd12<'static>>],
) -> (MockEnc12, Vec<Result<ListOut<MockB>, ListFail>>) {
    run_group_with(reg, lists, &mut NoHooks)
}

fn run_group_with<H: Hooks12>(
    reg: &Reg12<MockB>,
    lists: &[Vec<Cmd12<'static>>],
    hooks: &mut H,
) -> (MockEnc12, Vec<Result<ListOut<MockB>, ListFail>>) {
    let mut enc = MockEnc12::on(reg, PAGES);
    enc.stamp_cap = 16;
    let mut pages = RecordPages::new(VecPages::new(PAGES));
    let mut out = Vec::new();
    let mut shape = None;
    for (cmds, link) in lists.iter().zip(links_of(reg, lists)) {
        let link = link.unwrap_or_else(|c| panic!("chain refused: {c:?}"));
        let r = encode_linked(
            reg,
            &mut cmds.clone()[..],
            link,
            &mut shape,
            &mut enc,
            &mut pages,
            &mut *hooks,
            BarrierMode::Full,
        );
        let failed = r.is_err();
        out.push(r);
        if failed {
            break;
        }
    }
    assert_h1(&enc.calls);
    (enc, out)
}

fn group_ok(reg: &Reg12<MockB>, lists: &[Vec<Cmd12<'static>>]) -> Vec<String> {
    let (enc, out) = run_group(reg, lists);
    for r in out {
        r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    }
    assert!(enc.suspended.is_none(), "the chain ends resumed");
    enc.trace()
}

#[test]
fn links_pair_suspends_with_resumes() {
    let reg = reg5();
    let susp = with(gfx_setup(), pass(S, RTV, vec![draw()]));
    let res = pass(R, RTV, vec![draw()]);
    let mid = pass(R | S, RTV2, vec![draw()]);
    let plain = with(gfx_setup(), [targets(RTV, 0), draw()]);
    let l = |s, r| {
        Ok(Link {
            suspends: s,
            resumes: r,
        })
    };
    assert_eq!(
        links_of(
            &reg,
            &[
                plain.clone(),
                susp.clone(),
                mid.clone(),
                res.clone(),
                plain.clone()
            ]
        ),
        [
            Ok(Link::NONE),
            l(true, false),
            l(true, true),
            l(false, true),
            Ok(Link::NONE)
        ],
        "a view of the same subresource resumes too"
    );
    assert_eq!(
        links_of(&reg, &[susp.clone(), plain.clone()]),
        [Err(Cause::SuspendUnmatched), Err(Cause::SuspendUnmatched)],
        "the list after an unmatched suspend is in its chain"
    );
    assert_eq!(
        links_of(&reg, &[res.clone(), susp.clone()]),
        [Err(Cause::ResumeUnmatched), Err(Cause::SuspendUnmatched)]
    );
    assert_eq!(
        links_of(&reg, &[plain.clone(), res.clone(), plain.clone()]),
        [Ok(Link::NONE), Err(Cause::ResumeUnmatched), Ok(Link::NONE)],
        "a lone resume fails alone"
    );
    assert_eq!(
        links_of(&reg, &[susp.clone(), pass(R, RTV_B, vec![draw()])]),
        [Err(Cause::SuspendTargets), Err(Cause::SuspendTargets)]
    );
    let after = with(susp.clone(), [draw()]);
    let before = with(vec![dispatch()], res.clone());
    let second = with(pass(0, RTV, vec![draw()]), res.clone());
    for broken in [
        vec![after, res.clone()],
        vec![susp.clone(), before],
        vec![susp.clone(), second],
        vec![
            with(pass(S, RTV, vec![draw()]), pass(0, RTV, vec![])),
            res.clone(),
        ],
    ] {
        assert_eq!(
            links_of(&reg, &broken),
            [Err(Cause::SuspendWork), Err(Cause::SuspendWork)],
            "the whole chain falls back"
        );
    }
    assert_eq!(
        links_of(&reg, &[susp.clone(), res.clone(), susp, mid, res]),
        [
            l(true, false),
            l(false, true),
            l(true, false),
            l(true, true),
            l(false, true)
        ],
        "two chains in one group"
    );
}

#[test]
fn a_suspended_pass_resumes_in_the_next_list() {
    let reg = reg5();
    let t = group_ok(
        &reg,
        &[
            with(gfx_setup(), pass(S, RTV, vec![draw()])),
            with(gfx_setup(), pass(R | S, RTV, vec![draw()])),
            with(gfx_setup(), pass(R, RTV, vec![draw()])),
        ],
    );
    let opens: Vec<&String> = t.iter().filter(|s| s.starts_with("render")).collect();
    assert_eq!(
        opens,
        [
            "render[c0:t10 load]+susp",
            "render[c0:t10 load]+res+susp",
            "render[c0:t10 load]+res"
        ],
        "{t:#?}"
    );
    assert_eq!(count(&t, "endbuf"), 3, "one command buffer per list");
}

#[test]
fn chained_passes_without_draws_still_open_their_encoders() {
    let reg = reg5();
    let clear = Cmd12::ClearRtv {
        view: RTV,
        color: [1.0; 4],
        rects: List::Slice(&[]),
    };
    let t = group_ok(
        &reg,
        &[
            vec![
                Cmd12::BeginPass { flags: S },
                targets(RTV, 0),
                clear,
                Cmd12::EndPass,
            ],
            pass(R, RTV, vec![]),
        ],
    );
    let opens: Vec<&String> = t.iter().filter(|s| s.starts_with("render")).collect();
    assert_eq!(
        opens,
        ["render[c0:t10 clear]+susp", "render[c0:t10 clear]+res"],
        "the resume repeats the suspended descriptor (Metal clears once per chain)"
    );
}

#[test]
fn every_resume_repeats_the_suspended_descriptor() {
    let reg = reg5();
    let clear = Cmd12::ClearRtv {
        view: RTV,
        color: [0.25, 0.5, 0.75, 1.0],
        rects: List::Slice(&[]),
    };
    let (enc, out) = run_group(
        &reg,
        &[
            with(gfx_setup(), pass(S, RTV, vec![clear, draw()])),
            with(gfx_setup(), pass(R | S, RTV, vec![draw()])),
            with(
                gfx_setup(),
                pass(
                    R,
                    RTV,
                    vec![draw(), Cmd12::DiscardView { view: RTV }, draw()],
                ),
            ),
        ],
    );
    for r in out {
        r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    }
    let p = passes(&enc.calls);
    assert_eq!(
        p.len(),
        3,
        "the discard keeps the chained encoder: {:#?}",
        enc.trace()
    );
    for pass in &p {
        let c = &pass.colors[0];
        assert_eq!(
            (c.load, c.store, c.clear),
            (
                LoadAction::Clear,
                StoreAction::Store,
                [0.25, 0.5, 0.75, 1.0]
            )
        );
        assert_eq!(pass.visibility, None);
    }
    assert!(
        !enc.trace().iter().any(|s| s.starts_with("store")),
        "chained encoders set no deferred store action"
    );
}

#[test]
fn no_budget_split_between_a_suspend_and_its_resume() {
    let reg = reg5();
    let mut hooks = Budget {
        work: 0,
        split_after: 0,
    };
    let (enc, out) = run_group_with(
        &reg,
        &[
            with(gfx_setup(), pass(S, RTV, vec![draw()])),
            with(gfx_setup(), pass(R, RTV, vec![draw()])),
        ],
        &mut hooks,
    );
    for r in out {
        r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{:#?}", enc.trace()));
    }
    let t = enc.trace();
    let susp = t.iter().position(|s| s.ends_with("+susp")).unwrap();
    let res = t.iter().position(|s| s.ends_with("+res")).unwrap();
    assert_eq!(
        count(&t[susp..res], "endbuf"),
        1,
        "only the list boundary: {t:#?}"
    );
    assert!(
        count(&t[res..], "endbuf") >= 2,
        "splits resume after the chain: {t:#?}"
    );
}

#[test]
fn a_split_inside_a_suspending_pass_goes_to_the_replay() {
    let reg = reg5();
    let res = with(gfx_setup(), pass(R, RTV, vec![draw()]));
    let clear = Cmd12::ClearRtv {
        view: RTV,
        color: [1.0; 4],
        rects: List::Slice(&[]),
    };
    for body in [
        vec![draw(), uav_barrier(BUF), draw()],
        vec![draw(), clear, draw()],
    ] {
        let (_, out) = run_group(&reg, &[with(gfx_setup(), pass(S, RTV, body)), res.clone()]);
        assert_eq!(
            out[0].as_ref().err(),
            Some(&ListFail::Fallback(Cause::SuspendWork)),
            "the resume could not carry the split's barrier or clear"
        );
    }
    let t = group_ok(
        &reg,
        &[
            with(gfx_setup(), pass(S, RTV, vec![draw()])),
            with(
                gfx_setup(),
                pass(R, RTV, vec![draw(), uav_barrier(BUF), draw()]),
            ),
        ],
    );
    let opens: Vec<&String> = t.iter().filter(|s| s.starts_with("render")).collect();
    assert_eq!(
        opens,
        [
            "render[c0:t10 load]+susp",
            "render[c0:t10 load]+res",
            "render[c0:t10 load]"
        ],
        "a resumed pass that does not suspend splits as usual"
    );
}

#[test]
fn work_inside_a_chain_goes_to_the_replay() {
    let reg = reg_kernel();
    let res = with(gfx_setup(), pass(R, RTV, vec![draw()]));
    let cases = [
        (
            with(
                with(gfx_setup(), compute_setup()),
                pass(S, RTV, vec![draw(), dispatch()]),
            ),
            Cause::SuspendWork,
        ),
        (
            with(
                gfx_setup(),
                pass(S, RTV, vec![begin_q(QH, 0), draw(), end_q(QH, 0)]),
            ),
            Cause::SuspendQuery,
        ),
        (
            with(gfx_setup(), pass(S, RTV, vec![draw(), stamp(0)])),
            Cause::SuspendQuery,
        ),
    ];
    for (susp, cause) in cases {
        let (_, out) = run_group(&reg, &[susp, res.clone()]);
        assert_eq!(out[0].as_ref().err(), Some(&ListFail::Fallback(cause)));
    }
    let predicated = pass(S, RTV, vec![draw(), predicate(BUF, 0, 0), draw()]);
    let t = group_ok(&reg, &[with(gfx_setup(), predicated), res.clone()]);
    assert_eq!(
        count(&t, "dispatch"),
        1,
        "the kernel runs ahead of the suspending encoder: {t:#?}"
    );
    let (_, out) = run_group(
        &reg,
        &[
            with(gfx_setup(), pass(S, RTV, vec![draw()])),
            with(
                gfx_setup(),
                pass(R | S, RTV, vec![draw(), predicate(BUF, 0, 0), draw()]),
            ),
            res.clone(),
        ],
    );
    assert_eq!(
        out[1].as_ref().err(),
        Some(&ListFail::Fallback(Cause::SuspendWork)),
        "no kernel runs ahead of a resuming encoder"
    );
    let lists = [
        with(gfx_setup(), pass(S, RTV, vec![draw()])),
        with(
            gfx_setup(),
            pass(R, RTV, vec![begin_q(QH, 0), draw(), end_q(QH, 0)]),
        ),
    ];
    let (_, out) = run_group(&reg, &lists);
    assert!(out[0].is_ok());
    assert_eq!(
        out[1].as_ref().err(),
        Some(&ListFail::Fallback(Cause::SuspendQuery)),
        "the slot cannot be zeroed before the resume"
    );
}

/// [`encode_chain`]'s jobs on one mock encoder, which checks Metal's chain rule across the
/// lists; `commit` refuses a pass left suspended, as `Job12::commit_chain` does.
struct MockJobs<'r> {
    reg: &'r Reg12<MockB>,
    lists: Vec<Vec<Cmd12<'static>>>,
    enc: MockEnc12,
    pages: RecordPages<VecPages>,
    committed: Vec<usize>,
    discarded: Vec<usize>,
}

impl ChainJobs<MockB> for MockJobs<'_> {
    fn encode(
        &mut self,
        i: usize,
        link: Link,
        shape: &mut Option<PassShape>,
    ) -> Result<ListOut<MockB>, ListFail> {
        encode_linked(
            self.reg,
            &mut self.lists[i][..],
            link,
            shape,
            &mut self.enc,
            &mut self.pages,
            &mut NoHooks,
            BarrierMode::Full,
        )
    }

    fn commit(&mut self, outs: &[ListOut<MockB>]) -> Result<(), String> {
        if self.enc.suspended.is_some() {
            return Err("a pass left suspended".into());
        }
        self.committed = (0..outs.len()).collect();
        Ok(())
    }

    fn discard(&mut self, i: usize) {
        self.discarded.push(i);
    }
}

fn chain_of<'r>(
    reg: &'r Reg12<MockB>,
    lists: Vec<Vec<Cmd12<'static>>>,
) -> (MockJobs<'r>, Vec<Link>) {
    let links = links_of(reg, &lists)
        .into_iter()
        .map(|l| l.unwrap_or_else(|c| panic!("chain refused: {c:?}")))
        .collect();
    let jobs = MockJobs {
        reg,
        lists,
        enc: MockEnc12::on(reg, PAGES),
        pages: RecordPages::new(VecPages::new(PAGES)),
        committed: Vec::new(),
        discarded: Vec::new(),
    };
    (jobs, links)
}

#[test]
fn a_chain_commits_only_when_every_list_encoded() {
    let reg = reg5();
    let susp = with(gfx_setup(), pass(S, RTV, vec![draw()]));
    let (mut jobs, links) = chain_of(
        &reg,
        vec![susp.clone(), with(gfx_setup(), pass(R, RTV, vec![draw()]))],
    );
    assert_eq!(encode_chain(&links, &mut jobs).map(|o| o.len()), Ok(2));
    assert_eq!(jobs.committed, [0, 1]);
    assert!(jobs.discarded.is_empty());
    let fails = [
        (
            pass(R, RTV, vec![draw(), Cmd12::Topology(99), draw()]),
            Cause::Topology,
            "after the resume",
        ),
        (
            pass(R, RTV, vec![begin_q(QH, 0), draw(), end_q(QH, 0)]),
            Cause::SuspendQuery,
            "before the resume",
        ),
    ];
    for (second, cause, when) in fails {
        let (mut jobs, links) = chain_of(&reg, vec![susp.clone(), with(gfx_setup(), second)]);
        assert_eq!(
            encode_chain(&links, &mut jobs).err(),
            Some(ChainFail {
                member: 1,
                fail: ListFail::Fallback(cause)
            }),
            "list 2 of 2 fails {when}"
        );
        assert!(jobs.committed.is_empty(), "nothing commits ({when})");
        assert_eq!(
            jobs.discarded,
            [0, 1],
            "every job of the chain is dropped ({when})"
        );
    }
    let (mut jobs, _) = chain_of(&reg, vec![with(gfx_setup(), [targets(RTV, 0), draw()])]);
    let ends_suspended = [Link {
        resumes: false,
        suspends: true,
    }];
    assert_eq!(
        encode_chain(&ends_suspended, &mut jobs).err(),
        Some(ChainFail {
            member: 0,
            fail: ListFail::Malformed("not one chain")
        }),
        "a chain that ends suspended"
    );
    assert!(jobs.committed.is_empty());
    assert_eq!(jobs.discarded, [0]);
}

#[test]
fn chained_lists_alone_still_fall_back() {
    let reg = reg5();
    for flags in [S, R, R | S] {
        assert_eq!(
            fail5(&reg, &with(gfx_setup(), pass(flags, RTV, vec![draw()]))),
            ListFail::Fallback(Cause::SuspendResume)
        );
    }
}

// ---- timestamp units (review 2026-11-27, option B) ----

#[test]
fn tick_ratios_reduce_exactly_and_refuse_wide_terms() {
    use crate::d12n::list::query::tick_ratio;
    assert_eq!(tick_ratio(24_000_000, 1_000_000_000), Some((125, 3)), "M2");
    assert_eq!(tick_ratio(1_000_000_000, 1_000_000_000), Some((1, 1)));
    assert_eq!(tick_ratio(1_000_000_000, 24_000_000), Some((3, 125)));
    assert_eq!(tick_ratio(19_200_000, 1_000_000_000), Some((625, 12)));
    assert_eq!(tick_ratio(0, 1_000_000_000), None);
    assert_eq!(tick_ratio(24_000_000, 0), None);
    assert_eq!(
        tick_ratio(u64::from(u32::MAX) + 2, 1),
        None,
        "a den past 32 bits (coprime)"
    );
    assert_eq!(
        tick_ratio(1 << 40, 1 << 41),
        Some((2, 1)),
        "large but reducible"
    );
}

#[test]
fn tick_scaling_is_exact_and_never_overflows() {
    use crate::d12n::list::query::scale_ticks;
    let exact = |t: u64, num: u32, den: u32| {
        u64::try_from(u128::from(t) * u128::from(num) / u128::from(den)).unwrap_or(u64::MAX)
    };
    for (num, den) in [
        (125, 3),
        (3, 125),
        (625, 12),
        (1, 1),
        (u32::MAX, u32::MAX - 1),
    ] {
        let d = u64::from(den);
        for t in [
            0,
            1,
            d - 1,
            d,
            4_181_951_934_577,
            u64::MAX / d,
            u64::MAX / d * d - 1,
            (1 << 63) - 1,
            1 << 63,
            (1 << 63) + 1,
            u64::MAX - 1,
            u64::MAX,
        ] {
            assert_eq!(
                scale_ticks(t, num, den),
                exact(t, num, den),
                "{t} * {num} / {den}"
            );
        }
    }
    assert_eq!(
        scale_ticks(4_181_951_934_577, 125, 3),
        174_247_997_274_041,
        "probe 2026-11-27"
    );
}

/// Right after each counter heap resolve, `vmm_ticks` scales the resolved entries in place in the
/// heap's buffer (so any later reader, native or replayed, sees the front's unit), before
/// ResolveQueryData copies them; without the kernel such a list replays.
#[test]
fn resolved_ticks_are_scaled_in_place_before_the_copy() {
    use crate::d12n::mock::Call;
    let cmds = with(
        gfx_setup(),
        [
            stamp(4),
            targets(RTV, 0),
            draw(),
            stamp(5),
            resolve_q(TSH, query_kind::TIMESTAMP, 4, 2, 0),
        ],
    );
    let run = |reg: &Reg12<MockB>| {
        let mut enc = MockEnc12::on(reg, PAGES);
        enc.stamp_cap = 16;
        enc.stamp_scale = Some((125, 3));
        let mut pages = RecordPages::new(VecPages::new(PAGES));
        let r = encode_list(
            reg,
            &mut cmds.to_vec()[..],
            &mut enc,
            &mut pages,
            &mut NoHooks,
            BarrierMode::Full,
        );
        assert_h1(&enc.calls);
        (enc, r)
    };
    let (enc, r) = run(&reg_kernel());
    let t = enc.trace();
    r.unwrap_or_else(|e| panic!("list failed: {e:?}\n{t:#?}"));
    let at = |s: &str| {
        t.iter()
            .position(|x| x == s)
            .unwrap_or_else(|| panic!("no {s}: {t:#?}"))
    };
    let (resolve, kernel, copy) = (
        at("resolve stamps 0+2->b72@32"),
        at(&format!("cpso{TICKS}")),
        at("copy b72->b20"),
    );
    let dispatch = kernel
        + t[kernel..]
            .iter()
            .position(|x| x == "dispatch")
            .expect("dispatch");
    assert!(
        resolve < kernel && dispatch < copy,
        "resolve, then the scale, then the copy: {t:#?}"
    );
    assert_eq!(&t[resolve + 1..resolve + 3], ["compute", "qbar"], "{t:#?}");
    assert!(
        enc.calls
            .iter()
            .any(|c| matches!(c, Call::SetAddress(2, a) if *a == 0x4200_0000 + 32)),
        "the kernel works in place on entries 4 and 5 of the heap's buffer"
    );
    assert!(
        enc.calls
            .iter()
            .any(|c| matches!(c, Call::Dispatch([1, 1, 1], [64, 1, 1]))),
        "one thread per query, one group for two"
    );
    let (_, r) = run(&reg5());
    assert!(
        matches!(r, Err(ListFail::Fallback(Cause::TimestampHeap))),
        "no kernel: the list replays"
    );
}

/// The jobs' scale and the activation bracket's conversion are one
/// ratio into `STAMP_UNIT_HZ` (`sampleTimestamps`' ns), never the rate the front measured; the
/// clock-domain probe's 24 MHz ticks land inside its `sampleTimestamps` bracket.
#[test]
fn counter_heap_ticks_convert_to_sample_timestamps_ns() {
    use crate::d12n::list::query::{STAMP_UNIT_HZ, scale_ticks, stamp_ratio, ticks_ns};
    assert_eq!(STAMP_UNIT_HZ, 1_000_000_000);
    let (before, after) = (174_247_995_643_833u64, 174_247_998_242_125u64);
    for (tick, ns) in [
        (4_181_951_934_577u64, 174_247_997_274_041u64),
        (4_181_951_949_740, 174_247_997_905_833),
        (4_181_951_953_734, 174_247_998_072_250),
    ] {
        assert_eq!(ticks_ns(tick, 24_000_000), Some(ns));
        assert!(before <= ns && ns <= after, "{ns}");
    }
    for hz in [24_000_000, 19_200_000, 48_000_000, 1_000_000_000] {
        let (num, den) = stamp_ratio(hz).expect("a 32-bit ratio");
        for t in [0, 1, 4_181_951_934_577, 1 << 63, u64::MAX] {
            assert_eq!(
                ticks_ns(t, hz),
                Some(scale_ticks(t, num, den)),
                "{t} at {hz} Hz"
            );
        }
    }
    assert_eq!(ticks_ns(5, 1_000_000_000), Some(5));
    assert_eq!(ticks_ns(5, 0), None);
    assert_eq!(ticks_ns(u64::MAX, 1), Some(u64::MAX), "saturates");
}
