//! VMMATE_GPU_TIMESTAMPS attribution and clock rate (src/tsquery.rs), included by path: vmmate-gpu's
//! library is macOS-only, the logic is plain Rust, so these run on Linux (x86_64, aarch64 under qemu) and the Mac.

#[allow(dead_code, reason = "the executor uses parts these tests do not")]
#[path = "../src/tsquery.rs"]
mod tsquery;

use tsquery::*;

fn render(first: u32, worked: bool) -> Enc {
    Enc {
        kind: Kind::Render,
        first,
        worked,
    }
}

fn compute(first: u32) -> Enc {
    Enc {
        kind: Kind::Compute,
        first,
        worked: true,
    }
}

fn blit(first: u32) -> Enc {
    Enc {
        kind: Kind::Blit,
        first,
        worked: true,
    }
}

fn at(entries: u32, open: bool, open_worked: bool) -> At {
    At {
        entries,
        open,
        open_worked,
    }
}

#[test]
fn inside_an_encoder_with_work_takes_its_end() {
    let encs = [render(0, true), render(4, true)];
    // render: fragment end is the 4th slot
    assert_eq!(attribute(&encs, at(2, true, true)), Source::Slot(7));
    let encs = [render(0, true), compute(4)];
    assert_eq!(attribute(&encs, at(2, true, true)), Source::Slot(5));
    let encs = [blit(0)];
    assert_eq!(attribute(&encs, at(1, true, true)), Source::Slot(1));
}

#[test]
fn between_encoders_takes_the_previous_worked_end() {
    let encs = [render(0, true), compute(4), render(6, true)];
    // after the compute pass, before the third encoder opened
    assert_eq!(attribute(&encs, at(2, false, false)), Source::Slot(5));
    // an empty render pass in between is skipped (it writes no samples)
    let encs = [compute(0), render(2, false), render(6, true)];
    assert_eq!(attribute(&encs, at(2, false, false)), Source::Slot(1));
}

#[test]
fn an_open_encoder_without_work_yet_looks_back_first() {
    // a pass is open, nothing drawn yet: the work before is the previous encoder's
    let encs = [compute(0), render(2, true)];
    assert_eq!(attribute(&encs, at(2, true, false)), Source::Slot(1));
}

#[test]
fn nothing_before_takes_the_next_worked_start() {
    // first thing in the command buffer, the pass then draws: its vertex start
    let encs = [render(0, true)];
    assert_eq!(attribute(&encs, at(1, true, false)), Source::Slot(0));
    // no encoder yet: the first later encoder with work, skipping empty ones
    let encs = [render(0, false), compute(4)];
    assert_eq!(attribute(&encs, at(0, false, false)), Source::Slot(4));
}

#[test]
fn no_worked_encoder_around_takes_a_marker() {
    assert_eq!(attribute(&[], at(0, false, false)), Source::Marker);
    let encs = [render(0, false), render(4, false)];
    assert_eq!(attribute(&encs, at(1, false, false)), Source::Marker);
    assert_eq!(attribute(&encs, at(2, true, false)), Source::Marker);
}

#[test]
fn out_of_range_positions_are_clamped() {
    // a cursor past the entries (cannot happen; must not panic)
    let encs = [compute(0)];
    assert_eq!(attribute(&encs, at(9, true, true)), Source::Slot(1));
    assert_eq!(attribute(&encs, at(9, false, false)), Source::Slot(1));
    assert_eq!(attribute(&[], at(3, true, true)), Source::Marker);
}

#[test]
fn rates_snap_to_nominal_and_stay_fixed() {
    // 1 GHz ticks measured with 0.08 % error
    assert_eq!(rate(100_080_000, 100_000_000), Some(1_000_000_000));
    // 0.8 % off: measured as is (snapping stops at 0.1 %)
    assert_eq!(rate(100_800_000, 100_000_000), Some(1_008_000_000));
    // the 24 MHz timebase
    assert_eq!(rate(2_400_000 + 1_000, 100_000_000), Some(24_000_000));
    // something else: measured as is
    assert_eq!(rate(19_200_000, 1_000_000_000), Some(19_200_000));
    // too short, or no progress
    assert_eq!(rate(1_000_000, 1_000_000), None);
    assert_eq!(rate(0, 1_000_000_000), None);
    // no overflow at large spans
    assert_eq!(rate(u64::MAX, u64::MAX), Some(1_000_000_000));
}

#[test]
fn the_rate_fixes_once_after_the_span() {
    let mut r = Rate::default();
    assert_eq!(r.wait_ns(5), None);
    assert_eq!(r.feed(1_000, 50_000), None);
    assert_eq!(r.wait_ns(1_000 + 5_000_000), Some(95_000_000));
    // too soon: not fixed, the first pair stays
    assert_eq!(r.feed(1_000 + 5_000_000, 50_000 + 5_000_000), None);
    let f = r.feed(1_000 + 130_000_000, 50_000 + 130_000_000);
    assert_eq!(f, Some(1_000_000_000));
    // later pairs change nothing (a D3D frequency is constant)
    assert_eq!(r.feed(2_000_000_000, 60_000), Some(1_000_000_000));
    assert_eq!(r.wait_ns(0), Some(0));
}

#[test]
fn a_clock_going_back_restarts_the_measurement() {
    let mut r = Rate::default();
    assert_eq!(r.feed(1_000_000_000, 9_000_000_000), None);
    // the GPU clock reset (sleep and wake)
    assert_eq!(r.feed(1_010_000_000, 5_000), None);
    assert_eq!(
        r.feed(1_120_000_000, 5_000 + 110_000_000),
        Some(1_000_000_000)
    );
}
