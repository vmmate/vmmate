//! The buffer model a swap chain's Presents carry (present_flags `model` and `Turns`; the
//! executor's zero-copy presents, docs/designs/present-zerocopy.md).

use crate::cmd::present_flags::parity::{CASES, Call};
use crate::cmd::present_flags::*;

#[test]
fn only_flip_discard_renames_and_sequential_keeps_the_copy() {
    let m = |effect, count| model(false, false, true, effect, count);
    assert_eq!(m(EFFECT_FLIP_DISCARD, 2), FLIP_RENAME);
    assert_eq!(m(EFFECT_FLIP_DISCARD, 3), FLIP_RENAME);
    // FLIP_SEQUENTIAL promises each buffer's contents in BufferCount order
    assert_eq!(m(EFFECT_FLIP_SEQUENTIAL, 2), FLIP_NONE);
    assert_eq!(m(EFFECT_FLIP_SEQUENTIAL, 3), FLIP_NONE);
    assert_eq!(m(EFFECT_SEQUENTIAL, 2), FLIP_NONE);
    assert_eq!(m(EFFECT_DISCARD, 1), FLIP_DISCARD_BLT);
}

#[test]
fn d3d12_is_distinct_and_partial_or_shared_buffers_copy() {
    let fd = (EFFECT_FLIP_DISCARD, 2);
    assert_eq!(model(true, false, true, fd.0, fd.1), FLIP_DISTINCT);
    assert_eq!(model(true, true, false, fd.0, fd.1), FLIP_DISTINCT);
    // dirty rectangles or a composition swap chain: one texture, copied
    assert_eq!(model(false, true, true, fd.0, fd.1), FLIP_NONE);
    // buffer 1+ handed out: the app holds the other buffers
    assert_eq!(model(false, false, false, fd.0, fd.1), FLIP_NONE);
    assert_eq!(model(false, false, false, EFFECT_DISCARD, 1), FLIP_NONE);
}

#[test]
fn turns_keep_a_partial_present_and_forget_handed_out_buffers_at_resize() {
    let mut t = Turns::default();
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_RENAME);
    assert_eq!(
        t.model(false, true, EFFECT_FLIP_DISCARD, 2),
        FLIP_NONE,
        "composition"
    );
    t.get_buffer(0);
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_RENAME);
    t.get_buffer(1);
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_NONE);
    t.resize();
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_RENAME);
    t.present(false);
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_RENAME);
    t.present(true);
    t.resize();
    assert_eq!(t.model(false, false, EFFECT_FLIP_DISCARD, 2), FLIP_NONE);
    assert_eq!(t.model(true, false, EFFECT_FLIP_DISCARD, 2), FLIP_DISTINCT);
}

/// The parity cases replayed against Turns the way both producers drive it: a blt DISCARD
/// swap chain's dirty rectangles are dropped (its contents are undefined after a Present), and
/// only a GetBuffer that succeeds hands a buffer out.
#[test]
fn parity_cases_hold_for_turns() {
    for (n, &(effect, count, calls)) in CASES.iter().enumerate() {
        let mut t = Turns::default();
        for (k, c) in calls.iter().enumerate() {
            let want = match *c {
                Call::Present(want) => {
                    t.present(false);
                    want
                }
                Call::Dirty(want) => {
                    t.present(effect != EFFECT_DISCARD);
                    want
                }
                Call::GetBuffer(i, ok) => {
                    if ok {
                        t.get_buffer(i);
                    }
                    continue;
                }
                Call::Resize => {
                    t.resize();
                    continue;
                }
            };
            assert_eq!(
                t.model(false, false, effect, count),
                want,
                "case {n} call {k}"
            );
        }
    }
}
