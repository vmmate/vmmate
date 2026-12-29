//! Host tests of the Direct3D 9 rules com.rs and the native device share (rules9.rs, D9N W0c).

use std::cell::Cell;
use std::sync::Arc;

use super::*;
use crate::d3d9::core::{Graveyard, ImageDesc, create_image};

const IC: i32 = c::D3DERR_INVALIDCALL;

fn image(kind: ImageKind, f: u32, size: (u32, u32, u32), levels: u32, pool: u32) -> Image {
    let g = Arc::new(Graveyard::default());
    let desc = ImageDesc {
        kind,
        d3dfmt: f,
        width: size.0,
        height: size.1,
        depth: size.2,
        levels,
        usage: 0,
        pool,
        samples: 1,
        lockable: false,
    };
    create_image(None, &g, desc).expect("image")
}

fn fullscreen(width: u32, height: u32) -> PresentParams {
    PresentParams {
        width,
        height,
        count: 1,
        swap_effect: 1,
        ..PresentParams::default()
    }
}

/// NR-7a: the mode argument against windowed and fullscreen parameters.
#[test]
fn nr_7a_reset_ex_mode() {
    let windowed = PresentParams {
        windowed: true,
        ..fullscreen(640, 480)
    };
    let mode = ModeArg {
        width: 640,
        height: 480,
        format: d3dfmt::X8R8G8B8,
        refresh: 60,
    };
    assert_eq!(reset_ex_mode(&windowed, None), Ok(None));
    assert_eq!(reset_ex_mode(&windowed, Some(mode)), Err(IC));
    assert_eq!(reset_ex_mode(&fullscreen(640, 480), None), Err(IC));
    for (w, h) in [(800, 480), (640, 600)] {
        assert_eq!(
            reset_ex_mode(&fullscreen(w, h), Some(mode)),
            Err(IC),
            "{w}x{h}"
        );
    }
    let m = reset_ex_mode(&fullscreen(640, 480), Some(mode))
        .unwrap()
        .expect("a mode");
    assert_eq!(
        (m.width, m.height, m.hz),
        (640, 480, 60),
        "the mode's size and refresh rate"
    );
    assert_eq!(
        m.bpp,
        crate::modes::d3d9_depth(d3dfmt::X8R8G8B8).unwrap_or(32)
    );
}

/// NL-4, NL-3a (a), NR-5: Present's refusal by device kind and state; the window is asked only
/// for an operational Direct3D 9Ex device.
#[test]
fn nl_4_present_refusal() {
    let asked = Cell::new(0);
    let ask = |answer: bool| {
        asked.set(asked.get() + 1);
        answer
    };
    assert_eq!(present_refusal(true, STATE_OK, || ask(false)), None);
    assert_eq!(
        present_refusal(true, STATE_OK, || ask(true)),
        Some(S_PRESENT_OCCLUDED)
    );
    assert_eq!(asked.get(), 2);
    for state in [STATE_LOST, 2, STATE_FAILED] {
        assert_eq!(
            present_refusal(true, state, || ask(false)),
            Some(S_PRESENT_OCCLUDED)
        );
    }
    assert_eq!(present_refusal(false, STATE_OK, || ask(true)), None);
    assert_eq!(
        present_refusal(false, STATE_LOST, || ask(true)),
        Some(D3DERR_DEVICELOST)
    );
    assert_eq!(
        present_refusal(false, 2, || ask(true)),
        Some(D3DERR_DEVICELOST)
    );
    assert_eq!(present_refusal(false, STATE_FAILED, || ask(true)), Some(IC));
    assert_eq!(
        asked.get(),
        2,
        "the window is asked only for 9Ex, operational"
    );
}

/// NP-5: the swap chain shape first, then the presentation interval (resource.rs), for
/// Direct3D 9 and 9Ex, windowed and fullscreen; the multisample settings only with
/// VMMATE_D3D9_MSAA.
#[test]
fn np_5_check_present_params() {
    for ex in [false, true] {
        for windowed in [false, true] {
            for swap_effect in 0..=6 {
                for count in [0, 1, 2, 3, 4] {
                    for interval in [0, 1, 2, 4, 8, 0x8000_0000, 3] {
                        let pp = PresentParams {
                            windowed,
                            swap_effect,
                            count,
                            interval,
                            ..fullscreen(64, 64)
                        };
                        let want = rules::check_swap_chain(swap_effect, count, ex)
                            .and_then(|()| rules::check_present_interval(interval, windowed));
                        assert_eq!(check_present_params(&pp, ex), want, "{pp:?} ex {ex}");
                    }
                }
            }
        }
    }
    let ms = PresentParams {
        windowed: true,
        multisample: 99,
        auto_depth_stencil: true,
        auto_depth_stencil_format: d3dfmt::D24S8,
        ..fullscreen(64, 64)
    };
    let with = |on: bool| {
        crate::d3d9::MSAA_TEST.with(|c| c.set(Some(on)));
        let r = check_present_params(&ms, false);
        crate::d3d9::MSAA_TEST.with(|c| c.set(None));
        r
    };
    assert_eq!(with(false), Ok(()), "no multisample checks");
    let want = vmmate_d3d9::msaa::swap_chain_samples(d3dfmt::X8R8G8B8, 99, 0, 0, 1)
        .and_then(|_| vmmate_d3d9::msaa::swap_chain_samples(d3dfmt::D24S8, 99, 0, 0, 1));
    assert_eq!(with(true), want.map(|_| ()));
    assert!(with(true).is_err(), "99 samples are no D3DMULTISAMPLE_TYPE");
}

/// NS-3, NP-5: the fills; the client rectangle is asked only for a zero size.
#[test]
fn ns_3_fill_present_params() {
    let asked = Cell::new(0);
    let client = |r: [i32; 4]| {
        asked.set(asked.get() + 1);
        r
    };
    let mut pp = PresentParams::default();
    fill_present_params(&mut pp, || client([10, 20, 330, 260]));
    assert_eq!(
        (pp.width, pp.height, pp.format, pp.count),
        (320, 240, d3dfmt::X8R8G8B8, 1)
    );
    let mut pp = PresentParams {
        height: 100,
        ..PresentParams::default()
    };
    fill_present_params(&mut pp, || client([0, 0, 0, 0]));
    assert_eq!(
        (pp.width, pp.height),
        (1, 100),
        "an empty window: at least 1"
    );
    let mut pp = PresentParams {
        width: 7,
        height: 9,
        format: d3dfmt::R5G6B5,
        count: 2,
        ..PresentParams::default()
    };
    let kept = pp;
    fill_present_params(&mut pp, || client([0, 0, 800, 600]));
    assert_eq!(pp, kept, "nothing to fill");
    assert_eq!(asked.get(), 2, "not asked without a zero size");
}

/// NR-2 and NR-1a (2): a Direct3D 9 Reset fails with DEVICELOST when the device was lost before
/// the call or NL-2 acted during the give-up, and only then.
#[test]
fn nr_2_reset_lost() {
    for (state, acted, lost) in [
        (STATE_OK, false, false),
        (STATE_OK, true, true),
        (STATE_LOST, false, true),
        (2, false, false),
        (STATE_FAILED, false, false),
        (STATE_FAILED, true, true),
    ] {
        assert_eq!(
            reset_lost(state, acted),
            lost.then_some(D3DERR_DEVICELOST),
            "state {state} acted {acted}"
        );
    }
}

/// NL-5a: only a Direct3D 9Ex Reset from fullscreen to windowed answers mode-changed after it.
#[test]
fn nl_5a_reset_mode_changed() {
    assert!(reset_mode_changed(true, false));
    assert!(!reset_mode_changed(true, true));
    assert!(!reset_mode_changed(false, true));
    assert!(!reset_mode_changed(false, false));
}

/// OP-1, OP-1b: managed resources keep a priority, default-pool ones on 9Ex.
#[test]
fn op_1_keeps_priority() {
    for ex in [false, true] {
        assert!(keeps_priority(c::pool::MANAGED, ex));
        assert_eq!(keeps_priority(c::pool::DEFAULT, ex), ex);
        assert!(!keeps_priority(c::pool::SYSTEMMEM, ex));
        assert!(!keeps_priority(c::pool::SCRATCH, ex));
        assert!(!keeps_priority(u32::MAX, ex));
    }
}

/// OL-3, OL-3a: GetDC refuses a format GDI does not take and an image that cannot be locked.
#[test]
fn ol_3_dc_refused() {
    let ok = image(
        ImageKind::Texture,
        d3dfmt::X8R8G8B8,
        (8, 8, 1),
        1,
        c::pool::MANAGED,
    );
    assert!(!dc_refused(&ok));
    let dxt = image(
        ImageKind::Texture,
        d3dfmt::DXT1,
        (8, 8, 1),
        1,
        c::pool::MANAGED,
    );
    assert!(dc_refused(&dxt), "no GDI format");
    let default = image(
        ImageKind::Texture,
        d3dfmt::X8R8G8B8,
        (8, 8, 1),
        1,
        c::pool::DEFAULT,
    );
    assert!(!default.lock_ok);
    assert!(
        dc_refused(&default),
        "a default-pool texture that cannot be locked"
    );
}

/// OL-4: a context out on level 0 blocks LockRect there and, until an UnlockRect frees it, on
/// level 1; the first UnlockRect of the context's level succeeds, the second is OL-1's answer.
#[test]
fn ol_4_dc_unlock_and_lock() {
    let img = image(
        ImageKind::Texture,
        d3dfmt::X8R8G8B8,
        (8, 8, 1),
        2,
        c::pool::MANAGED,
    );
    assert!(!dc_blocks_lock(&img, 0), "no context out");
    assert_eq!(dc_unlock(&img, 0, false), None);
    *img.dc.lock().unwrap() = Some((0, 0, 0));
    img.dc_unlocked.store(false, Ordering::Relaxed);
    assert!(dc_blocks_lock(&img, 0));
    assert!(dc_blocks_lock(&img, 1));
    assert_eq!(dc_unlock(&img, 1, false), Some(Ok(())), "frees level 1");
    assert!(!dc_blocks_lock(&img, 1));
    assert_eq!(dc_unlock(&img, 1, false), None, "as usual from then on");
    assert!(dc_blocks_lock(&img, 0), "the context's own level");
    assert_eq!(dc_unlock(&img, 0, false), Some(Ok(())));
    assert_eq!(dc_unlock(&img, 0, false), Some(img.unlocked_answer(false)));
    let plain = image(
        ImageKind::Offscreen,
        d3dfmt::X8R8G8B8,
        (8, 8, 1),
        1,
        c::pool::DEFAULT,
    );
    *plain.dc.lock().unwrap() = Some((0, 0, 0));
    plain.dc_unlocked.store(true, Ordering::Relaxed);
    assert_eq!(
        dc_unlock(&plain, 0, false),
        Some(Ok(())),
        "a default-pool offscreen surface keeps D3D_OK"
    );
}

/// OL-5b: the part of a level a lock's rectangle or box covers.
#[test]
fn ol_5b_locked_region() {
    let tex = image(
        ImageKind::Texture,
        d3dfmt::X8R8G8B8,
        (16, 8, 1),
        2,
        c::pool::MANAGED,
    );
    assert_eq!(locked_region(&tex, 0, None), None, "the whole level");
    assert_eq!(
        locked_region(&tex, 0, Some([2, 1, 0, 6, 4, 1])),
        Some([2, 1, 0, 6, 4, 1])
    );
    assert_eq!(
        locked_region(&tex, 1, Some([-4, 2, 0, 100, 100, 1])),
        Some([0, 2, 0, 8, 4, 1]),
        "clamped to level 1 (8x4)"
    );
    assert_eq!(
        locked_region(&tex, 0, Some([5, 0, 0, 5, 8, 1])),
        None,
        "no texel inside"
    );
    assert_eq!(
        locked_region(&tex, 1, Some([9, 0, 0, 12, 4, 1])),
        None,
        "outside level 1"
    );
    let vol = image(
        ImageKind::Volume,
        d3dfmt::A8R8G8B8,
        (4, 4, 4),
        1,
        c::pool::MANAGED,
    );
    assert_eq!(
        locked_region(&vol, 0, Some([0, 0, 1, 4, 4, 9])),
        Some([0, 0, 1, 4, 4, 4])
    );
}
