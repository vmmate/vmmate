//! D9N §6f S2 group 2: the copies on the mock guest, with com.rs's refusals.
use super::*;
use crate::d3d9::core::{ImageDesc, create_image, pool, usage};
use crate::d9dev::{Surf9, Tex9};
use crate::d9state::tests::{BUF, T};
use vmmate_d3d9::format::d3dfmt;

fn image_fmt(t: &T, kind: ImageKind, fmt: u32, usage_: u32, pool_: u32, w: u32) -> Arc<Image> {
    t.with(|guard| {
        let (d, _) = parts(guard).unwrap();
        let desc = ImageDesc {
            kind,
            d3dfmt: fmt,
            width: w,
            height: w,
            depth: 1,
            levels: 1,
            usage: usage_,
            pool: pool_,
            samples: 1,
            lockable: true,
        };
        Arc::new(create_image(d.recorder.as_mut(), &d.core.graveyard, desc).unwrap())
    })
}

fn image(t: &T, kind: ImageKind, usage_: u32, pool_: u32, w: u32) -> Arc<Image> {
    image_fmt(t, kind, d3dfmt::A8R8G8B8, usage_, pool_, w)
}

fn surf_fmt(t: &T, kind: ImageKind, fmt: u32, usage_: u32, pool_: u32, w: u32) -> u32 {
    let img = image_fmt(t, kind, fmt, usage_, pool_, w);
    t.object(
        Kind::Surface9,
        Obj9::Surface(Box::new(Surf9::new(img, 0, false))),
    )
    .1
}

fn surf(t: &T, kind: ImageKind, usage_: u32, pool_: u32, w: u32) -> u32 {
    surf_fmt(t, kind, d3dfmt::A8R8G8B8, usage_, pool_, w)
}

fn tex(t: &T, pool_: u32, w: u32) -> (Arc<Image>, u32) {
    let img = image(t, ImageKind::Texture, 0, pool_, w);
    let face = t
        .object(
            Kind::Texture9,
            Obj9::Texture(Box::new(Tex9::new(img.clone()))),
        )
        .1;
    (img, face)
}

#[test]
fn stretch_rect_follows_the_pool_kind_and_filter_rules() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let rt = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    let rt2 = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    let off = surf(&t, ImageKind::Offscreen, 0, pool::DEFAULT, 64);
    let sys = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 64);
    assert_eq!(t.call("StretchRect", &[0, 0, rt2, 0, 0]), hr::E_POINTER);
    assert_eq!(
        t.call("StretchRect", &[rt, 0, rt2, 0, 0]),
        0,
        "a whole copy"
    );
    assert_eq!(
        t.call("StretchRect", &[rt, 0, rt2, 0, 3]),
        ic,
        "OS-2 filter"
    );
    assert_eq!(t.call("StretchRect", &[sys, 0, rt2, 0, 0]), ic, "SYSTEMMEM");
    assert_eq!(
        t.call("StretchRect", &[rt, 0, off, 0, 0]),
        ic,
        "RT to offscreen"
    );
    assert_eq!(t.call("StretchRect", &[off, 0, rt, 0, 0]), 0);
    t.poke(BUF, &[0, 0, 32, 32]);
    assert_eq!(
        t.call("StretchRect", &[rt, BUF, rt2, 0, 2]),
        0,
        "a scaled draw"
    );
    assert_eq!(
        t.call("StretchRect", &[off, BUF, off, 0, 0]),
        ic,
        "OS-1 offscreen stretch"
    );
    t.poke(BUF, &[0, 0, 65, 32]);
    assert_eq!(
        t.call("StretchRect", &[rt, BUF, rt2, 0, 0]),
        ic,
        "past the level"
    );
    t.poke(BUF, &[(-1i32) as u32, 0, 8, 8]);
    assert_eq!(
        t.call("StretchRect", &[rt, BUF, rt2, 0, 0]),
        ic,
        "negative origin"
    );
    let (_, tx) = tex(&t, pool::DEFAULT, 64);
    assert_eq!(
        t.call("StretchRect", &[tx, 0, rt2, 0, 0]),
        hr::E_NOINTERFACE
    );
}

#[test]
fn update_surface_and_read_backs_copy_through_the_core() {
    let t = T::new();
    let sys = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 64);
    let sys2 = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 64);
    let rt = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    assert_eq!(t.call("UpdateSurface", &[sys, 0, rt, 0]), 0);
    t.poke(BUF, &[0, 0, 16, 16]);
    t.poke(BUF + 0x20, &[8, 8]);
    assert_eq!(t.call("UpdateSurface", &[sys, BUF, rt, BUF + 0x20]), 0);
    t.poke(BUF, &[4, 4, 4, 16]);
    assert_eq!(
        t.call("UpdateSurface", &[sys, BUF, rt, 0]),
        D3DERR_INVALIDCALL,
        "an empty rectangle"
    );
    assert_eq!(t.call("UpdateSurface", &[sys, 0, 0, 0]), hr::E_POINTER);
    assert_eq!(t.call("GetRenderTargetData", &[rt, sys2]), 0);
    assert_eq!(
        t.call("GetFrontBufferData", &[0, sys2]),
        D3DERR_INVALIDCALL,
        "64x64 vs the 640x480 front"
    );
    assert_eq!(t.call("GetFrontBufferData", &[0, 0]), hr::E_POINTER);
}

#[test]
fn update_surface_refuses_bad_pools_formats_and_rects() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let sys = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 64);
    let sys_xrgb = surf_fmt(
        &t,
        ImageKind::Offscreen,
        d3dfmt::X8R8G8B8,
        0,
        pool::SYSTEMMEM,
        64,
    );
    let big = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 128);
    let small = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 32);
    let rt = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    let rt2 = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    let off_def = surf(&t, ImageKind::Offscreen, 0, pool::DEFAULT, 64);
    assert_eq!(
        t.call("UpdateSurface", &[sys_xrgb, 0, rt, 0]),
        ic,
        "format mismatch with NULL rects"
    );
    t.poke(BUF, &[0, 0, 65, 16]);
    assert_eq!(
        t.call("UpdateSurface", &[sys, BUF, rt, 0]),
        ic,
        "rect past the source"
    );
    t.poke(BUF, &[0, 0, 16, 16]);
    t.poke(BUF + 0x20, &[(-1i32) as u32, 0]);
    assert_eq!(
        t.call("UpdateSurface", &[sys, BUF, rt, BUF + 0x20]),
        ic,
        "negative destination point"
    );
    assert_eq!(
        t.call("UpdateSurface", &[big, 0, rt, 0]),
        ic,
        "larger source with NULL rects"
    );
    assert_eq!(
        t.call("UpdateSurface", &[small, 0, rt, 0]),
        0,
        "smaller source with NULL rects"
    );
    assert_eq!(
        t.call("UpdateSurface", &[rt, 0, rt2, 0]),
        ic,
        "DEFAULT render target source"
    );
    assert_eq!(
        t.call("UpdateSurface", &[off_def, 0, rt, 0]),
        ic,
        "DEFAULT offscreen source"
    );
    let ds_sys = surf_fmt(
        &t,
        ImageKind::Offscreen,
        d3dfmt::D24S8,
        0,
        pool::SYSTEMMEM,
        64,
    );
    let ds_def = surf_fmt(
        &t,
        ImageKind::DepthStencil,
        d3dfmt::D24S8,
        usage::DEPTHSTENCIL,
        pool::DEFAULT,
        64,
    );
    assert_eq!(
        t.call("UpdateSurface", &[ds_sys, 0, ds_def, 0]),
        ic,
        "depth format"
    );
    let sys2 = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 64);
    assert_eq!(
        t.call("UpdateSurface", &[sys, 0, sys2, 0]),
        ic,
        "SYSTEMMEM destination"
    );
    let dxt_sys = surf_fmt(
        &t,
        ImageKind::Offscreen,
        d3dfmt::DXT1,
        0,
        pool::SYSTEMMEM,
        64,
    );
    let dxt_def = surf_fmt(&t, ImageKind::Offscreen, d3dfmt::DXT1, 0, pool::DEFAULT, 64);
    t.poke(BUF, &[1, 0, 8, 8]);
    assert_eq!(
        t.call("UpdateSurface", &[dxt_sys, BUF, dxt_def, 0]),
        ic,
        "DXT rect off 4x4 grid"
    );
    let yuv_sys = surf_fmt(
        &t,
        ImageKind::Offscreen,
        d3dfmt::YUY2,
        0,
        pool::SYSTEMMEM,
        64,
    );
    let yuv_def = surf_fmt(&t, ImageKind::Offscreen, d3dfmt::YUY2, 0, pool::DEFAULT, 64);
    t.poke(BUF, &[1, 0, 8, 8]);
    assert_eq!(
        t.call("UpdateSurface", &[yuv_sys, BUF, yuv_def, 0]),
        ic,
        "YUY2 rect off 2x1 grid"
    );
}

#[test]
fn update_surface_refuses_locked_or_dc_subresource() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let make_tex = |pool_: u32, usage_: u32| {
        let img = t.with(|guard| {
            let (d, _) = parts(guard).unwrap();
            let desc = ImageDesc {
                kind: ImageKind::Texture,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 64,
                height: 64,
                depth: 1,
                levels: 2,
                usage: usage_,
                pool: pool_,
                samples: 1,
                lockable: true,
            };
            Arc::new(create_image(d.recorder.as_mut(), &d.core.graveyard, desc).unwrap())
        });
        let face = t
            .object(
                Kind::Surface9,
                Obj9::Surface(Box::new(Surf9::new(img.clone(), 0, false))),
            )
            .1;
        (img, face)
    };
    let (s_img, src) = make_tex(pool::SYSTEMMEM, 0);
    let (d_img, dst) = make_tex(pool::DEFAULT, usage::DYNAMIC);
    let len = 64 * 64 * 4;
    assert!(s_img.cpu.lock().unwrap().put(0, &vec![0x55; len]));
    let reset_dst = || assert!(d_img.cpu.lock().unwrap().put(0, &vec![0xAA; len]));
    let dst_unchanged = || {
        assert!(
            d_img
                .cpu
                .lock()
                .unwrap()
                .get(0)
                .unwrap()
                .iter()
                .all(|&b| b == 0xAA)
        );
    };
    t.poke(BUF, &[0, 0, 16, 16]);
    t.poke(BUF + 0x20, &[4, 4]);

    s_img.lock(None, 1, None, 0).unwrap();
    d_img.lock(None, 1, None, 0).unwrap();
    assert_eq!(t.call("UpdateSurface", &[src, 0, dst, 0]), 0);
    assert_eq!(t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]), 0);
    assert_eq!(t.with(|g| with_rec(g, |_, r| s_img.unlock(r, 1, None))), 0);
    assert_eq!(t.with(|g| with_rec(g, |_, r| d_img.unlock(r, 1, None))), 0);

    reset_dst();
    s_img.lock(None, 0, None, 0).unwrap();
    assert_eq!(
        t.call("UpdateSurface", &[src, 0, dst, 0]),
        ic,
        "locked src whole"
    );
    assert_eq!(
        t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]),
        ic,
        "locked src rect"
    );
    dst_unchanged();
    assert_eq!(t.with(|g| with_rec(g, |_, r| s_img.unlock(r, 0, None))), 0);
    assert_eq!(t.call("UpdateSurface", &[src, 0, dst, 0]), 0);
    assert!(
        d_img
            .cpu
            .lock()
            .unwrap()
            .get(0)
            .unwrap()
            .iter()
            .all(|&b| b == 0x55)
    );

    reset_dst();
    d_img.lock(None, 0, None, 0).unwrap();
    assert_eq!(
        t.call("UpdateSurface", &[src, 0, dst, 0]),
        ic,
        "locked dst whole"
    );
    assert_eq!(
        t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]),
        ic,
        "locked dst rect"
    );
    dst_unchanged();
    assert_eq!(t.with(|g| with_rec(g, |_, r| d_img.unlock(r, 0, None))), 0);
    assert_eq!(t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]), 0);
    assert!(d_img.cpu.lock().unwrap().get(0).unwrap().contains(&0x55));

    reset_dst();
    *s_img.dc.lock().unwrap() = Some((0, 1, 1));
    assert_eq!(
        t.call("UpdateSurface", &[src, 0, dst, 0]),
        ic,
        "dc src whole"
    );
    assert_eq!(
        t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]),
        ic,
        "dc src rect"
    );
    dst_unchanged();
    *s_img.dc.lock().unwrap() = None;

    reset_dst();
    *d_img.dc.lock().unwrap() = Some((0, 1, 1));
    assert_eq!(
        t.call("UpdateSurface", &[src, 0, dst, 0]),
        ic,
        "dc dst whole"
    );
    assert_eq!(
        t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]),
        ic,
        "dc dst rect"
    );
    dst_unchanged();
    *d_img.dc.lock().unwrap() = None;

    assert_eq!(t.call("UpdateSurface", &[src, 0, dst, 0]), 0);
    assert_eq!(t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]), 0);

    let level1 = |img: &Arc<Image>| {
        t.object(
            Kind::Surface9,
            Obj9::Surface(Box::new(Surf9::new(img.clone(), 1, false))),
        )
        .1
    };
    let (src1, dst1) = (level1(&s_img), level1(&d_img));
    for img in [&s_img, &d_img] {
        *img.dc.lock().unwrap() = Some((1, 1, 1));
        reset_dst();
        assert_eq!(t.call("UpdateSurface", &[src, 0, dst, 0]), 0);
        assert_eq!(t.call("UpdateSurface", &[src, BUF, dst, BUF + 0x20]), 0);
        assert_eq!(t.call("UpdateSurface", &[src1, 0, dst1, 0]), ic);
        assert_eq!(t.call("UpdateSurface", &[src1, BUF, dst1, BUF + 0x20]), ic);
        *img.dc.lock().unwrap() = None;
    }
}

#[test]
fn update_surface_from_a_never_written_source_writes_zeros() {
    let t = T::new();
    let dst_img = image(&t, ImageKind::Offscreen, 0, pool::DEFAULT, 16);
    let dst = t
        .object(
            Kind::Surface9,
            Obj9::Surface(Box::new(Surf9::new(dst_img.clone(), 0, false))),
        )
        .1;
    t.poke(BUF, &[0, 0, 8, 8]);
    t.poke(BUF + 0x20, &[4, 4]);
    for (rect, point, at) in [(0, 0, 0), (BUF, BUF + 0x20, 4)] {
        let red = 0xFFFF_0000u32.to_le_bytes().repeat(16 * 16);
        assert!(dst_img.cpu.lock().unwrap().put(0, &red));
        let src = surf(&t, ImageKind::Offscreen, 0, pool::SYSTEMMEM, 8);
        assert_eq!(t.call("UpdateSurface", &[src, rect, dst, point]), 0);
        let cpu = dst_img.cpu.lock().unwrap();
        for (i, px) in cpu.get(0).unwrap().as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i % 16, i / 16);
            let copied = (at..at + 8).contains(&x) && (at..at + 8).contains(&y);
            let want = if copied { 0 } else { 0xFFFF_0000u32 };
            assert_eq!(*px, want.to_le_bytes(), "({x}, {y})");
        }
    }
}

#[test]
fn update_texture_copies_systemmem_into_default_and_cleans_the_source() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let (s, sf) = tex(&t, pool::SYSTEMMEM, 64);
    let (_, df) = tex(&t, pool::DEFAULT, 64);
    let (_, small) = tex(&t, pool::DEFAULT, 16);
    assert_eq!(
        t.call("UpdateTexture", &[df, sf]),
        ic,
        "DEFAULT into SYSTEMMEM"
    );
    assert_eq!(
        t.call("UpdateTexture", &[sf, small]),
        ic,
        "no source level of that size"
    );
    assert_eq!(t.call("UpdateTexture", &[0, df]), hr::E_POINTER);
    let rt = surf(
        &t,
        ImageKind::RenderTarget,
        usage::RENDERTARGET,
        pool::DEFAULT,
        64,
    );
    assert_eq!(
        t.call("UpdateTexture", &[rt, df]),
        ic,
        "a surface is no texture"
    );
    s.add_dirty(0, None);
    assert!(!s.dirty_boxes(0).is_empty());
    assert_eq!(t.call("UpdateTexture", &[sf, df]), 0);
    assert!(s.dirty_boxes(0).is_empty(), "OL-5b");
}
