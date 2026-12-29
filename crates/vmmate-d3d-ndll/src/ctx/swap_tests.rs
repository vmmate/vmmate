//! SwapDeviceContextState on an arena guest (com/swapstate_tests.rs and ctxstate_tests.rs's cases
//! that do not need views): the state moves by exchange, Get* answers the active one, the context
//! holds the active object, a parked state keeps its objects, a deferred context only resets.

use super::deferred_tests::{ARGS, OUT, Rig, SCRATCH, bufs};
use crate::table::TABLE;

const LEVELS: u32 = SCRATCH + 0x600;
const IID: u32 = SCRATCH + 0x610;
const CHOSEN: u32 = SCRATCH + 0x620;
const PREV: u32 = SCRATCH + 0x700;

/// ID3D11Device1::CreateDeviceContextState at 11_0.
fn state(r: &Rig) -> u32 {
    r.words(LEVELS, &[0xb000]);
    r.g.poke(IID, &[0x5a; 16]);
    let hr = crate::queries::create_device_context_state(
        &TABLE,
        &r.g,
        r.dev.device,
        0,
        LEVELS,
        1,
        7,
        IID,
        CHOSEN,
        OUT,
    );
    assert_eq!(hr, Ok(0));
    r.g.peek_u32(OUT)
}

/// SwapDeviceContextState(s, &prev) on the context behind face: prev.
fn swap(r: &Rig, face: u32, s: u32) -> u32 {
    r.words(PREV, &[0xdead]);
    r.call(face, "SwapDeviceContextState", &[s, PREV]);
    r.g.peek_u32(PREV)
}

fn topology(r: &Rig, face: u32) -> u32 {
    r.call(face, "IAGetPrimitiveTopology", &[OUT]);
    r.g.peek_u32(OUT)
}

/// VSGetConstantBuffers slot 2 (its reference given back).
fn vs_cb2(r: &Rig) -> u32 {
    r.call(r.imm(), "VSGetConstantBuffers", &[2, 1, OUT]);
    let f = r.g.peek_u32(OUT);
    if f != 0 {
        r.release(f);
    }
    f
}

fn viewports(r: &Rig) -> u32 {
    r.words(OUT, &[0]);
    r.call(r.imm(), "RSGetViewports", &[OUT, 0]);
    r.g.peek_u32(OUT)
}

fn blend(r: &Rig) -> (u32, u32) {
    r.call(r.imm(), "OMGetBlendState", &[0, OUT, OUT + 16]);
    (r.g.peek_u32(OUT + 4), r.g.peek_u32(OUT + 16))
}

/// The app's state: a constant buffer, a topology, a viewport and a blend factor.
fn app_state(r: &Rig, cb: u32) {
    let i = r.imm();
    r.words(ARGS, &[cb]);
    r.call(i, "VSSetConstantBuffers", &[2, 1, ARGS]);
    r.call(i, "IASetPrimitiveTopology", &[4]);
    let vp = [0.0f32, 0.0, 4.0, 4.0, 0.0, 1.0].map(f32::to_bits);
    r.words(ARGS + 0x40, &vp);
    r.call(i, "RSSetViewports", &[1, ARGS + 0x40]);
    r.words(ARGS + 0x80, &[0.5f32, 0.25, 0.0, 1.0].map(f32::to_bits));
    r.call(i, "OMSetBlendState", &[0, ARGS + 0x80, 0xff]);
}

#[test]
fn swap_moves_the_state_and_get_answers_the_active_one() {
    let r = Rig::new();
    let b = bufs(&r);
    app_state(&r, b.cb);
    let d2d = state(&r);
    let app = swap(&r, r.imm(), d2d);
    assert_ne!(app, 0, "the object made for the initial state");
    // a fresh object: the cleared state
    assert_eq!(vs_cb2(&r), 0);
    assert_eq!(topology(&r, r.imm()), 0);
    assert_eq!(viewports(&r), 0);
    assert_eq!(blend(&r), (1.0f32.to_bits(), u32::MAX));
    // d2d's own state
    r.call(r.imm(), "IASetPrimitiveTopology", &[2]);
    let back = swap(&r, r.imm(), app);
    assert_eq!(back, d2d);
    assert_eq!(vs_cb2(&r), b.cb);
    assert_eq!(topology(&r, r.imm()), 4);
    assert_eq!(viewports(&r), 1);
    assert_eq!(blend(&r), (0.25f32.to_bits(), 0xff));
    // and d2d's state comes back as it left it
    assert_eq!(swap(&r, r.imm(), d2d), app);
    assert_eq!(topology(&r, r.imm()), 2);
    assert_eq!(swap(&r, r.imm(), app), d2d);
    // the previous states are the caller's references: d2d's own and two prevs
    assert_eq!(r.release(d2d), 2);
    assert_eq!(r.release(d2d), 1);
    assert_eq!(r.release(d2d), 0);
    assert_eq!(r.release(app), 1);
    assert_eq!(r.release(app), 0, "the active object is the context's hold");
    assert!(r.live(app) && !r.live(d2d));
}

#[test]
fn null_same_and_wrong_kind_state_objects() {
    let r = Rig::new();
    let b = bufs(&r);
    app_state(&r, b.cb);
    // null: no effect, no previous state
    assert_eq!(swap(&r, r.imm(), 0), 0);
    assert_eq!(topology(&r, r.imm()), 4);
    let s = state(&r);
    let app = swap(&r, r.imm(), s);
    assert_ne!(app, 0);
    // the active object again: nothing changes, it is the previous one
    r.call(r.imm(), "IASetPrimitiveTopology", &[3]);
    assert_eq!(swap(&r, r.imm(), s), s);
    assert_eq!(topology(&r, r.imm()), 3);
    assert_eq!(r.release(s), 1, "prev was AddRef'd");
    // an object that is not a state: no effect
    assert_eq!(swap(&r, r.imm(), b.vb), 0);
    assert_eq!(topology(&r, r.imm()), 3);
    assert_eq!(swap(&r, r.imm(), app), s);
    assert_eq!(topology(&r, r.imm()), 4);
    assert_eq!(r.release(s), 1);
    // without ppPreviousState
    r.call(r.imm(), "SwapDeviceContextState", &[s, 0]);
    assert_eq!(topology(&r, r.imm()), 3);
    assert_eq!(swap(&r, r.imm(), app), s);
    assert_eq!(topology(&r, r.imm()), 4);
}

#[test]
fn swaps_leave_counts_alone_and_a_parked_state_keeps_its_objects() {
    let r = Rig::new();
    let b = bufs(&r);
    app_state(&r, b.cb);
    let before = r.count(b.cb);
    let s = state(&r);
    let app = swap(&r, r.imm(), s);
    assert_eq!(swap(&r, r.imm(), app), s);
    let counts = (r.count(s), r.count(app));
    for _ in 0..200 {
        let a = swap(&r, r.imm(), s);
        assert_eq!(r.count(b.cb), before, "parked in the app's state object");
        assert_eq!(swap(&r, r.imm(), a), s);
        r.release(s);
        r.release(a);
    }
    assert_eq!((r.count(s), r.count(app)), counts, "no reference leaked");
    // park the app's state, drop the app's own buffer reference: the parked state keeps it
    assert_eq!(swap(&r, r.imm(), s), app);
    r.release(app);
    assert_eq!(r.release(b.cb), 0);
    assert!(r.live(b.cb));
    assert_eq!(swap(&r, r.imm(), app), s);
    r.release(s);
    assert_eq!(vs_cb2(&r), b.cb);
    // the app's object released while parked: its state's objects go with it
    assert_eq!(swap(&r, r.imm(), s), app);
    assert_eq!(r.release(app), 1);
    assert_eq!(r.release(app), 0);
    assert!(!r.live(app));
    assert!(!r.live(b.cb));
}

#[test]
fn without_prev_the_initial_state_is_given_back() {
    let r = Rig::new();
    let b = bufs(&r);
    app_state(&r, b.cb);
    assert_eq!(r.release(b.cb), 0);
    assert!(r.live(b.cb), "bound");
    let s = state(&r);
    r.call(r.imm(), "SwapDeviceContextState", &[s, 0]);
    // the outgoing initial state had no object to park in: its holds are given back, and the
    // buffer, which the app no longer holds, is destroyed (W3b's ctx::world::set_destroy hook)
    assert!(!r.live(b.cb));
    assert_eq!(topology(&r, r.imm()), 0);
}

#[test]
fn a_deferred_context_has_no_state_object() {
    let r = Rig::new();
    let d = r.deferred();
    let s = state(&r);
    r.call(d, "IASetPrimitiveTopology", &[4]);
    assert_eq!(swap(&r, d, s), 0);
    assert_eq!(topology(&r, d), 0, "a given state resets it");
    r.call(d, "IASetPrimitiveTopology", &[4]);
    assert_eq!(swap(&r, d, 0), 0);
    assert_eq!(topology(&r, d), 4, "null: no effect");
}

#[test]
fn a_restoring_list_runs_beside_an_active_state_object() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    r.call(d, "IASetPrimitiveTopology", &[1]);
    assert_eq!(r.call(d, "FinishCommandList", &[0, OUT]), 0);
    let l = r.g.peek_u32(OUT);
    app_state(&r, b.cb);
    let s = state(&r);
    let app = swap(&r, r.imm(), s);
    r.call(r.imm(), "IASetPrimitiveTopology", &[2]);
    r.call(r.imm(), "ExecuteCommandList", &[l, 1]);
    assert_eq!(topology(&r, r.imm()), 2);
    assert_eq!(swap(&r, r.imm(), app), s);
    assert_eq!(topology(&r, r.imm()), 4);
}

/// A Get* hand-out from 0 takes back the device's public count that the child gave up
/// at 0, so bind, Release, Get, Release cycles (an app's state backup) leave the device count alone.
#[test]
fn a_get_from_zero_takes_back_the_device_count() {
    let r = Rig::new();
    let b = bufs(&r);
    r.words(ARGS, &[b.cb]);
    r.call(r.imm(), "VSSetConstantBuffers", &[2, 1, ARGS]);
    let bound = r.count(r.dev.device_face);
    assert_eq!(r.release(b.cb), 0);
    let dev = r.count(r.dev.device_face);
    assert_eq!(dev + 1, bound, "the child gave its device count back at 0");
    for _ in 0..3 {
        assert_eq!(vs_cb2(&r), b.cb);
        assert_eq!(r.count(r.dev.device_face), dev);
    }
}
