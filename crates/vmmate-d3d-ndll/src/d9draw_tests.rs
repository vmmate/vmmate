//! D9N §6f S2 group 2: draws, Clear and ColorFill on the mock guest against the core's answers.
use super::*;
use crate::d3d9::core::usage;
use crate::d9state::tests::{BUF, T, oracle};

fn rec_of(t: &T, f: impl FnOnce(&mut c::Core, &mut crate::recorder::Recorder) -> c::Hr<()>) -> u32 {
    t.with(|guard| with_rec(guard, f))
}

#[test]
fn draws_answer_what_the_core_answers() {
    let t = T::new();
    let mut o = oracle();
    let ic = D3DERR_INVALIDCALL;
    assert_eq!(t.call("DrawPrimitive", &[4, 0, MAX_PRIMITIVES + 1]), ic);
    let want = rec_of(&t, |_, r| o.draw(r, 4, 0, 1));
    assert_eq!(t.call("DrawPrimitive", &[4, 0, 1]), want, "no declaration");
    assert_eq!(
        t.call("DrawIndexedPrimitive", &[4, 0, 0, 3, 0, MAX_PRIMITIVES + 1]),
        ic
    );
    assert_eq!(t.call("DrawPrimitiveUP", &[4, 1, 0, 12]), ic, "NULL data");
    assert_eq!(
        t.call("DrawPrimitiveUP", &[4, 0, BUF, 12]),
        ic,
        "no vertices"
    );
    assert_eq!(
        t.call("DrawPrimitiveUP", &[4, 0x0055_5555, BUF, 0x1_0000]),
        ic,
        "stride x vertices past u32: refused before any read"
    );
    assert_eq!(
        t.call(
            "DrawIndexedPrimitiveUP",
            &[4, 0xffff_fff0, 0x20, 1, BUF, 101, BUF, 12]
        ),
        ic,
        "min + num overflows"
    );
    assert_eq!(t.call("SetFVF", &[0x002]), 0);
    let (vb, face) = t.vertex_buffer();
    assert_eq!(t.call("SetStreamSource", &[0, face, 0, 12]), 0);
    assert_eq!(t.holds(vb), Some(1));
    let tri: Vec<u32> = (0..9).map(|i| (i as f32).to_bits()).collect();
    t.poke(BUF, &tri);
    assert_eq!(t.call("DrawPrimitiveUP", &[4, 1, BUF, 12]), 0);
    assert_eq!(t.holds(vb), Some(0), "the UP draw drops stream 0");
    t.with(|guard| assert!(parts(guard).unwrap().0.bound.streams[0].is_none()));
    t.poke(BUF + 0x100, &[0x0001_0000, 0x2]);
    assert_eq!(
        t.call(
            "DrawIndexedPrimitiveUP",
            &[4, 0, 3, 1, BUF + 0x100, 101, BUF, 12]
        ),
        0
    );
}

#[test]
fn clear_reads_its_rectangles_and_color_fill_its_surface() {
    let t = T::new();
    t.poke(BUF, &[0, 0, 16, 16, 4, 4, 8, 8]);
    let mut o = oracle();
    let want = rec_of(&t, |c, r| {
        assert!(c.rts[0].is_some(), "the implicit back buffer");
        o.set_render_target(0, c.rts[0].clone());
        o.clear(r, &[[0, 0, 16, 16], [4, 4, 8, 8]], 1, 0xff00_ff00, 1.0, 0)
    });
    assert_eq!(
        t.call("Clear", &[2, BUF, 1, 0xff00_ff00, 1f32.to_bits(), 0]),
        want
    );
    assert_eq!(t.call("Clear", &[0, 0, 1, 0, 1f32.to_bits(), 0]), want);
    assert_eq!(t.call("ColorFill", &[0, 0, 0]), hr::E_POINTER);
    let (_, s) = t.surface(usage::RENDERTARGET, false);
    t.poke(BUF, &[0, 0, 8, 8]);
    assert_eq!(t.call("ColorFill", &[s, BUF, 0xffff_ffff]), 0);
    let (_, tex) = t.texture();
    assert_eq!(t.call("ColorFill", &[tex, 0, 0]), hr::E_NOINTERFACE);
}
