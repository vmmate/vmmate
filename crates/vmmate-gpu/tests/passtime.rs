//! VMMATE_GPU_PASS_TIMES aggregation (src/passtime/stats.rs), included by path: vmmate-gpu's library is
//! macOS-only, the aggregation is plain Rust, so these run on Linux (x86_64, aarch64 under qemu) and the Mac.

#[allow(dead_code, reason = "the executor uses parts these tests do not")]
#[path = "../src/passtime/stats.rs"]
mod stats;

use stats::*;

fn clock() -> Clock {
    Clock::default()
}

/// GPU timestamps never start at 0 (0 means "not written"): test times are offsets from T0.
const T0: u64 = 1_000_000_000;

fn at(raw: [u64; 4]) -> [u64; 4] {
    raw.map(|t| if t == 0 || t == u64::MAX { t } else { T0 + t })
}

fn render<'a>(sig: u64, tags: &'a [Tag], raw: [u64; 4]) -> PassIn<'a> {
    PassIn {
        kind: Kind::Render,
        sig,
        size: (1920, 1080),
        format: 115,
        attachments: 2,
        tags,
        overflow: false,
        raw: at(raw),
    }
}

fn compute<'a>(tags: &'a [Tag], raw: [u64; 2]) -> PassIn<'a> {
    PassIn {
        kind: Kind::Compute,
        sig: 0,
        size: (0, 0),
        format: 0,
        attachments: 0,
        tags,
        overflow: false,
        raw: at([raw[0], raw[1], 0, 0]),
    }
}

/// key=value tokens of a line (after "passtime: <word>").
fn fields(line: &str) -> std::collections::HashMap<String, String> {
    line.split_whitespace()
        .filter_map(|t| t.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn render_span_uses_both_stages_in_order() {
    let s = span(Kind::Render, [100, 300, 200, 900], 0, &clock()).unwrap();
    assert_eq!((s.start, s.end), (100.0, 900.0));
    assert_eq!(s.vertex, Some(200.0));
    assert_eq!(s.fragment, Some(700.0));
}

#[test]
fn missing_or_error_samples_drop_only_their_stage() {
    // vertex stage never ran (clear-only pass): fragment alone
    let s = span(Kind::Render, [0, 0, 500, 800], 0, &clock()).unwrap();
    assert_eq!(
        (s.start, s.end, s.vertex, s.fragment),
        (500.0, 800.0, None, Some(300.0))
    );
    // MTLCounterErrorValue on the fragment end
    let s = span(Kind::Render, [10, 20, 30, u64::MAX], 0, &clock()).unwrap();
    assert_eq!((s.start, s.end, s.fragment), (10.0, 20.0, None));
    // an end before its start is not a stage
    let s = span(Kind::Render, [50, 40, 60, 70], 0, &clock()).unwrap();
    assert_eq!((s.vertex, s.fragment), (None, Some(10.0)));
    // nothing at all: an empty encoder
    assert!(span(Kind::Render, [0; 4], 0, &clock()).is_none());
    assert!(span(Kind::Compute, [5, 0, 0, 0], 0, &clock()).is_none());
    assert!(span(Kind::Blit, [u64::MAX, u64::MAX, 0, 0], 0, &clock()).is_none());
    let b = span(Kind::Blit, [5, 9, 77, 88], 0, &clock()).unwrap();
    assert_eq!((b.start, b.end, b.vertex), (5.0, 9.0, None));
}

#[test]
fn union_merges_overlapping_and_touching_spans() {
    let mut v = vec![
        (10.0, 20.0),
        (0.0, 5.0),
        (15.0, 30.0),
        (30.0, 31.0),
        (40.0, 41.0),
    ];
    assert_eq!(union(&mut v), 5.0 + 21.0 + 1.0);
    assert_eq!(union(&mut []), 0.0);
    let mut nested = vec![(0.0, 100.0), (10.0, 20.0), (30.0, 40.0)];
    assert_eq!(union(&mut nested), 100.0);
}

#[test]
fn clock_calibrates_from_two_pairs_far_enough_apart() {
    let mut c = Clock::default();
    assert_eq!(c.ns_per_tick(), 1.0);
    assert!(!c.calibrated());
    c.sample(1_000_000_000, 1_000);
    // too soon: ignored, the first pair stays
    c.sample(1_000_000_000 + CALIBRATE_MIN_NS / 2, 2_000);
    assert_eq!(c.ns_per_tick(), 1.0);
    // 24 MHz-style ticks: 1 s = 24,000,000 ticks
    c.sample(2_000_000_000, 1_000 + 24_000_000);
    assert!((c.ns_per_tick() - 1e9 / 24e6).abs() < 1e-9);
    assert!(c.calibrated());
    assert_eq!(c.ns(24), 24.0 * 1e9 / 24e6);
    // the GPU clock went backwards (wrap, reset): restart, keep the ratio
    let r = c.ns_per_tick();
    c.sample(3_000_000_000, 5);
    assert_eq!(c.ns_per_tick(), r);
    // an absurd ratio is rejected
    c.sample(4_000_000_000, 6);
    assert_eq!(c.ns_per_tick(), r);
    // and calibration resumes from the last good pair
    c.sample(5_000_000_000, 6 + 1_000_000_000);
    assert!((c.ns_per_tick() - 1.0).abs() < 1e-9);
}

#[test]
fn command_buffer_totals_and_empty_encoders() {
    let mut a = Agg::default();
    let t = [(1, 0xaa)];
    let passes = [
        render(1, &t, [0, 0, 0, 0]),
        render(1, &t, [1_000, 2_000, 1_500, 5_000]),
        compute(&[(7, 0)], [4_000, 6_000]),
    ];
    a.add_cb(6_000.0, &passes, 3, &clock());
    assert_eq!((a.cbs, a.passes, a.empty, a.dropped), (1, 2, 1, 3));
    assert_eq!(a.cb_ns, 6_000.0);
    assert_eq!(a.span_ns, 4_000.0 + 2_000.0);
    assert_eq!(a.busy_ns, 5_000.0, "1000..6000 is one busy stretch");
}

#[test]
fn pixel_shader_time_is_split_and_marked_shared() {
    let mut a = Agg::default();
    let one = [(1, 0x10)];
    let two = [(1, 0x10), (2, 0x20), (3, 0x20), (4, 0)];
    a.add_cb(
        0.0,
        &[
            render(5, &one, [0, 10, 10, 410]), // 400 fragment ns, PS 0x10 only
            render(6, &two, [0, 10, 10, 210]), // 200 split between 0x10 and 0x20
        ],
        0,
        &clock(),
    );
    let s10 = a.shaders[&0x10];
    let s20 = a.shaders[&0x20];
    assert_eq!(
        (s10.ns, s10.passes, s10.shared, s10.compute),
        (500.0, 2, true, false)
    );
    assert_eq!((s20.ns, s20.passes, s20.shared), (100.0, 1, true));
    assert!(
        !a.shaders.contains_key(&0),
        "no pixel shader is not a shader"
    );
}

#[test]
fn overflowed_tags_mark_the_share_as_shared() {
    let mut a = Agg::default();
    let t = [(1, 0x30)];
    let mut p = render(1, &t, [0, 1, 1, 101]);
    p.overflow = true;
    a.add_cb(0.0, &[p], 0, &clock());
    assert!(a.shaders[&0x30].shared);
    assert_eq!(a.shaders[&0x30].ns, 100.0);
}

#[test]
fn compute_time_goes_to_kernels_and_blits_to_nobody() {
    let mut a = Agg::default();
    let k = [(0x77, 0), (0x78, 0)];
    let blit = PassIn {
        kind: Kind::Blit,
        sig: 0,
        size: (0, 0),
        format: 0,
        attachments: 0,
        tags: &[],
        overflow: false,
        raw: [10, 30, 0, 0],
    };
    a.add_cb(0.0, &[compute(&k, [100, 300]), blit], 0, &clock());
    assert_eq!(a.shaders[&0x77].ns, 100.0);
    assert!(a.shaders[&0x77].compute && a.shaders[&0x77].shared);
    assert_eq!(a.shaders.len(), 2);
    assert_eq!(a.passes, 2);
}

#[test]
fn passes_with_the_same_key_accumulate_across_command_buffers() {
    let mut a = Agg::default();
    let t = [(1, 2)];
    for _ in 0..3 {
        a.add_cb(0.0, &[render(9, &t, [1, 101, 51, 1_001])], 0, &clock());
    }
    let k = PassKey {
        kind: Kind::Render,
        sig: 9,
        first: (1, 2),
    };
    let s = &a.table[&k];
    assert_eq!(
        (s.count, s.ns, s.vertex_ns, s.fragment_ns),
        (3, 3_000.0, 300.0, 2_850.0)
    );
    assert_eq!(s.shaders, vec![2]);
}

#[test]
fn pass_table_and_shader_table_are_bounded() {
    let mut a = Agg::default();
    let tags: Vec<[Tag; 1]> = (0..MAX_PASS_KEYS as u64 + 10)
        .map(|i| [(i + 1, 0)])
        .collect();
    for (i, t) in tags.iter().enumerate() {
        a.add_cb(0.0, &[render(i as u64, t, [0, 1, 1, 2])], 0, &clock());
    }
    assert_eq!(
        a.table.len(),
        MAX_PASS_KEYS + 1,
        "10 keys went to the other row"
    );
    assert_eq!(a.table[&OTHER_KEY].count, 10);
    let mut b = Agg::default();
    let many: Vec<[Tag; 1]> = (0..MAX_SHADERS as u64 + 5).map(|i| [(0, i + 1)]).collect();
    for t in &many {
        b.add_cb(0.0, &[render(1, t, [0, 1, 1, 2])], 0, &clock());
    }
    assert_eq!(b.shaders.len(), MAX_SHADERS);
}

#[test]
fn report_ranks_by_time_and_clears() {
    let mut a = Agg::default();
    let fast = [(1, 0xf1)];
    let slow = [(2, 0x51)];
    a.add_cb(
        4e6,
        &[
            render(1, &fast, [1, 1_001, 1_001, 501_001]),
            render(2, &slow, [1, 1_001, 1_001, 3_001_001]),
        ],
        0,
        &clock(),
    );
    let lines = a.report(1.0, 10, &clock());
    assert!(lines[0].starts_with("passtime: sec=1.00 cbs=1 cb_ms=4.000 "));
    let head = fields(&lines[0]);
    assert_eq!(head["passes"], "2");
    assert_eq!(head["busy_ms"], "3.001");
    let pass: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("passtime: pass "))
        .collect();
    assert_eq!(pass.len(), 2);
    let p1 = fields(pass[0]);
    assert_eq!((p1["rank"].as_str(), p1["kind"].as_str()), ("1", "R"));
    assert_eq!(p1["shaders"], format!("{:016x}", 0x51));
    assert_eq!(p1["fs_ms"], "3.000");
    assert_eq!(p1["size"], "1920x1080");
    assert_eq!(p1["key"].len(), 16);
    let sh: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("passtime: shader "))
        .collect();
    let s1 = fields(sh[0]);
    assert_eq!(
        (s1["stage"].as_str(), s1["hash"].clone()),
        ("ps", format!("{:016x}", 0x51))
    );
    assert_eq!(s1["shared"], "0");
    // cleared: the next report is empty
    let again = a.report(1.0, 10, &clock());
    assert_eq!(again.len(), 1);
    assert!(again[0].contains(" cbs=0 "));
}

#[test]
fn report_top_n_and_stable_ties() {
    let mut a = Agg::default();
    let tags: Vec<[Tag; 1]> = (0..20u64).map(|i| [(i, i + 100)]).collect();
    for (i, t) in tags.iter().enumerate() {
        a.add_cb(0.0, &[render(i as u64, t, [0, 1, 1, 11])], 0, &clock());
    }
    let mut b = Agg::default();
    for (i, t) in tags.iter().enumerate().rev() {
        b.add_cb(0.0, &[render(i as u64, t, [0, 1, 1, 11])], 0, &clock());
    }
    let la = a.report(1.0, 5, &clock());
    let lb = b.report(1.0, 5, &clock());
    assert_eq!(
        la, lb,
        "equal times rank by key, not by arrival or hash map order"
    );
    assert_eq!(
        la.iter()
            .filter(|l| l.starts_with("passtime: pass "))
            .count(),
        5
    );
    assert_eq!(
        la.iter()
            .filter(|l| l.starts_with("passtime: shader "))
            .count(),
        5
    );
}

#[test]
fn all_empty_encoders_say_no_samples() {
    let mut a = Agg::default();
    a.add_cb(
        1e6,
        &[render(1, &[], [0; 4]), compute(&[], [0, 0])],
        0,
        &clock(),
    );
    let lines = a.report(1.0, 10, &clock());
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("passtime: no samples (2 encoders"))
    );
}

#[test]
fn ticks_scale_with_the_clock() {
    let mut c = Clock::default();
    c.sample(0, 1);
    c.sample(1_000_000_000, 1 + 500_000_000); // 2 ns per tick
    let mut a = Agg::default();
    a.add_cb(0.0, &[compute(&[(9, 0)], [1_000, 2_000])], 0, &c);
    assert_eq!(a.span_ns, 2_000.0);
    assert_eq!(a.shaders[&9].ns, 2_000.0);
}

#[test]
fn pass_ids_differ_by_every_field() {
    let k = PassKey {
        kind: Kind::Render,
        sig: 1,
        first: (2, 3),
    };
    let ids = [
        pass_id(&k),
        pass_id(&PassKey {
            kind: Kind::Compute,
            ..k
        }),
        pass_id(&PassKey { sig: 2, ..k }),
        pass_id(&PassKey { first: (3, 3), ..k }),
        pass_id(&PassKey { first: (2, 4), ..k }),
    ];
    for i in 0..ids.len() {
        for j in i + 1..ids.len() {
            assert_ne!(ids[i], ids[j]);
        }
    }
}

/// Random command buffers with garbage timestamps (0, u64::MAX, reversed, huge): no panic, busy never
/// exceeds the span sum, every report line is well formed. A small LCG keeps it deterministic.
#[test]
fn random_samples_never_break_the_invariants() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed >> 11
    };
    let mut a = Agg::default();
    let mut c = Clock::default();
    for round in 0..2_000u64 {
        if round % 97 == 0 {
            c.sample(round * 200_000_000, next());
        }
        let ntags = (next() % 12) as usize;
        let tags: Vec<Tag> = (0..ntags).map(|_| (next() % 5, next() % 5)).collect();
        let n = (next() % 6) as usize;
        let passes: Vec<PassIn<'_>> = (0..n)
            .map(|_| {
                let pick = |v: u64| match v % 7 {
                    0 => 0,
                    1 => u64::MAX,
                    2 => u64::MAX - 1,
                    _ => v % 1_000_000_000,
                };
                PassIn {
                    kind: [Kind::Render, Kind::Compute, Kind::Blit][(next() % 3) as usize],
                    sig: next() % 4,
                    size: (next() as u32, next() as u32),
                    format: next() as u32,
                    attachments: next() as u8,
                    tags: &tags[..ntags.min(MAX_TAGS)],
                    overflow: ntags > MAX_TAGS,
                    raw: [pick(next()), pick(next()), pick(next()), pick(next())],
                }
            })
            .collect();
        let cb_ns = (next() % 10_000_000) as f64;
        let dropped = next() % 3;
        let mut one = Agg::default();
        one.add_cb(cb_ns, &passes, dropped, &c);
        assert!(
            one.busy_ns <= one.span_ns * (1.0 + 1e-12) + 1e-6,
            "busy {} > spans {}",
            one.busy_ns,
            one.span_ns
        );
        assert!(one.busy_ns.is_finite() && one.span_ns.is_finite() && one.busy_ns >= 0.0);
        assert_eq!(one.passes + one.empty, passes.len() as u64);
        a.add_cb(cb_ns, &passes, dropped, &c);
        if round % 250 == 249 {
            for line in a.report(1.0, 10, &c) {
                assert!(line.starts_with("passtime: "));
                assert!(!line.contains("NaN") && !line.contains("inf"), "{line}");
            }
        }
    }
}

/// ST-1: rows rank by the pass's own stage work, not by its wall span (a pass whose fragment stage
/// started long after its vertex stage spent that time waiting on other passes).
#[test]
fn report_ranks_passes_by_work_not_span() {
    let mut a = Agg::default();
    let waits = [(1, 0xa1)];
    let works = [(2, 0xb1)];
    a.add_cb(
        5e6,
        &[
            render(1, &waits, [1, 1_001, 4_000_001, 4_001_001]),
            render(2, &works, [1, 1_001, 1_001, 2_001_001]),
        ],
        0,
        &clock(),
    );
    let lines = a.report(1.0, 10, &clock());
    let pass: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("passtime: pass "))
        .map(|l| fields(l))
        .collect();
    assert_eq!(pass[0]["shaders"], format!("{:016x}", 0xb1));
    assert_eq!(
        (
            pass[0]["ms"].as_str(),
            pass[0]["work_ms"].as_str(),
            pass[0]["gap_ms"].as_str()
        ),
        ("2.001", "2.001", "0.000")
    );
    assert_eq!(pass[1]["shaders"], format!("{:016x}", 0xa1));
    assert_eq!(
        (
            pass[1]["ms"].as_str(),
            pass[1]["work_ms"].as_str(),
            pass[1]["gap_ms"].as_str()
        ),
        ("4.001", "0.002", "3.999")
    );
}
