//! Recorder-level tests of the D3D9 multisampling paths (block M9, `VMMATE_D3D9_MSAA`):
//! what the core records, decoded from the ring, with no executor (they run wherever the
//! crate's tests run). docs/designs/d3d9-msaa.md.

use std::sync::{Arc, Mutex};

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource::{pool, usage};
use vmmate_gpucmd::cmd::ViewKind;
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext, decode_any_record, encode_record};

use super::*;

type Log = Arc<Mutex<Vec<Vec<u8>>>>;

fn recorder() -> (Recorder, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let log: Log = Arc::default();
    let l = log.clone();
    r.set_kick(Box::new(move || {
        while let Some(cmd) = c.next_any() {
            let cmd = cmd.expect("valid command");
            let fence = match cmd {
                Any::Core(Cmd::Fence { value }) => Some(value),
                _ => None,
            };
            l.lock().unwrap().push(encode_record(&cmd));
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    }));
    (r, log)
}

fn records(r: &mut Recorder, log: &Log) -> Vec<Vec<u8>> {
    r.flush();
    std::mem::take(&mut *log.lock().unwrap())
}

/// Runs `f` with the switch set for this test thread.
fn with_switch<T>(on: bool, f: impl FnOnce() -> T) -> T {
    crate::d3d9::MSAA_TEST.with(|c| c.set(Some(on)));
    let out = f();
    crate::d3d9::MSAA_TEST.with(|c| c.set(None));
    out
}

fn image(
    r: &mut Recorder,
    g: &Arc<Graveyard>,
    kind: ImageKind,
    fmt: u32,
    samples: u32,
) -> Arc<Image> {
    let usage = if kind == ImageKind::DepthStencil {
        usage::DEPTHSTENCIL
    } else {
        usage::RENDERTARGET
    };
    Arc::new(
        create_image(
            Some(r),
            g,
            ImageDesc {
                kind,
                d3dfmt: fmt,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                usage,
                pool: pool::DEFAULT,
                samples,
                lockable: false,
            },
        )
        .expect("image"),
    )
}

/// One XYZRHW triangle through the fixed-function pipeline.
fn triangle(core: &mut Core, r: &mut Recorder) {
    let v: [f32; 12] = [0.0, 0.0, 0.5, 1.0, 16.0, 0.0, 0.5, 1.0, 0.0, 16.0, 0.5, 1.0];
    let bytes: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
    core.draw_up(r, 4, 1, &bytes, 16).expect("draw");
}

fn views(recs: &[Vec<u8>]) -> Vec<(ViewKind, u32, u32)> {
    recs.iter()
        .filter_map(|b| match decode_any_record(b) {
            Ok(Any::Core(Cmd::CreateView { kind, desc, .. })) => {
                Some((kind, desc.resource, desc.dimension))
            }
            _ => None,
        })
        .collect()
}

fn resolves_and_discards(recs: &[Vec<u8>]) -> (usize, usize) {
    recs.iter()
        .fold((0, 0), |(res, dis), b| match decode_any_record(b) {
            Ok(Any::Ext(Ext::ResolveSubresource { .. })) => (res + 1, dis),
            Ok(Any::Ext(Ext::Discard { .. })) => (res, dis + 1),
            _ => (res, dis),
        })
}

/// Multisampled render targets and depth surfaces are created with their count and get the
/// multisampled view dimensions (RTV 6, DSV 5), which the executor requires; an sRGB write
/// to one uses the plain view (the executor takes no format views of multisampled images).
#[test]
fn multisampled_images_get_multisampled_views() {
    with_switch(true, || {
        let (mut r, log) = recorder();
        let g = Arc::new(Graveyard::default());
        let rt = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 4);
        let ds = image(&mut r, &g, ImageKind::DepthStencil, d3dfmt::D24S8, 4);
        let one = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 1);
        let counts: Vec<u32> = records(&mut r, &log)
            .iter()
            .filter_map(|b| match decode_any_record(b) {
                Ok(Any::Core(Cmd::CreateTexture2D { desc, .. })) => Some(desc.sample_count),
                _ => None,
            })
            .collect();
        assert_eq!(counts, [4, 4, 1]);
        let (rv, dv, ov) = (
            rt.target_view(&mut r, 0),
            ds.target_view(&mut r, 0),
            one.target_view(&mut r, 0),
        );
        assert!(rv != 0 && dv != 0 && ov != 0);
        assert_eq!(
            rt.srgb_target(&mut r, 0).view,
            rv,
            "sRGB write to a multisampled target"
        );
        let v = views(&records(&mut r, &log));
        assert!(v.contains(&(ViewKind::RenderTarget, rt.id, 6)), "{v:?}");
        assert!(v.contains(&(ViewKind::DepthStencil, ds.id, 5)), "{v:?}");
        assert!(v.contains(&(ViewKind::RenderTarget, one.id, 4)), "{v:?}");
        assert_eq!(v.len(), 3, "no sRGB view of the multisampled target: {v:?}");
    });
}

/// One sample count per pass: a depth surface of another count than render target 0 is not
/// bound, and binding a matching render target 0 again rebinds it with the depth state that
/// has depth (set_render_target dirties the depth state). MULTISAMPLEMASK reaches the blend
/// state only on a multisampled pass; a Clear of the unbound depth surface clears nothing.
#[test]
fn pass_sample_count_binds_depth_and_mask() {
    with_switch(true, || {
        let (mut r, log) = recorder();
        let g = Arc::new(Graveyard::default());
        let ms_rt = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 4);
        let ms_ds = image(&mut r, &g, ImageKind::DepthStencil, d3dfmt::D24S8, 4);
        let one = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 1);
        let mut core = Core::new(g.clone(), 16, 16, false);
        core.set_fvf(0x4);
        core.set_render_state(d3drs::ZENABLE as u32, 1);
        core.set_render_state(d3drs::MULTISAMPLEMASK as u32, 0x5);
        core.set_render_target(0, Some((ms_rt.clone(), 0)));
        core.set_depth_stencil(Some((ms_ds.clone(), 0)));
        triangle(&mut core, &mut r);
        let with_depth = r.depth_stencil_state().0;
        assert_ne!(r.render_targets().1.view, 0, "4x depth with a 4x target");
        assert_eq!(r.blend_state().2, 0x5);

        core.set_render_target(0, Some((one.clone(), 0)));
        triangle(&mut core, &mut r);
        assert_eq!(
            r.render_targets().1.view,
            0,
            "4x depth with a 1-sample target"
        );
        assert_ne!(
            r.depth_stencil_state().0,
            with_depth,
            "depth off without a depth target"
        );
        assert_eq!(
            r.blend_state().2,
            u32::MAX,
            "no sample mask on a 1-sample pass"
        );
        records(&mut r, &log);
        core.clear(&mut r, &[], 2, 0, 1.0, 0).expect("clear");
        let ds_views = views(&records(&mut r, &log));
        assert!(
            !ds_views.iter().any(|v| v.0 == ViewKind::DepthStencil),
            "the unbound depth surface is not cleared: {ds_views:?}"
        );

        core.set_render_target(0, Some((ms_rt.clone(), 0)));
        triangle(&mut core, &mut r);
        assert_ne!(r.render_targets().1.view, 0);
        assert_eq!(r.depth_stencil_state().0, with_depth, "depth state rebuilt");
        assert_eq!(r.blend_state().2, 0x5);
    });
}

/// A multisampled image resolves into the scratch (and Present discards only when asked);
/// a 1-sample one records neither, with the switch on or off.
#[test]
fn resolves_and_discards_only_for_multisampled_images() {
    for on in [false, true] {
        with_switch(on, || {
            let (mut r, log) = recorder();
            let g = Arc::new(Graveyard::default());
            let one = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 1);
            let mut core = Core::new(g.clone(), 16, 16, false);
            core.present_discard = true;
            records(&mut r, &log);
            assert!(core.resolved(&mut r, &one, 0).is_none());
            core.present(&mut r, &one, 0, 1, None, true);
            assert_eq!(
                resolves_and_discards(&records(&mut r, &log)),
                (0, 0),
                "on={on}"
            );
        });
    }
    with_switch(true, || {
        let (mut r, log) = recorder();
        let g = Arc::new(Graveyard::default());
        let ms = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 4);
        let mut core = Core::new(g.clone(), 16, 16, false);
        records(&mut r, &log);
        let scratch = core.resolved(&mut r, &ms, 0).expect("resolved");
        assert_eq!(scratch.samples, 1);
        assert_eq!(resolves_and_discards(&records(&mut r, &log)), (1, 0));
        core.present(&mut r, &ms, 0, 1, None, true);
        assert_eq!(
            resolves_and_discards(&records(&mut r, &log)),
            (1, 0),
            "no discard by default"
        );
        core.present_discard = true;
        core.present(&mut r, &ms, 0, 1, None, true);
        assert_eq!(resolves_and_discards(&records(&mut r, &log)), (1, 1));
    });
}

/// D3DMULTISAMPLE_NONMASKABLE surfaces ignore D3DRS_MULTISAMPLEMASK (an explicit 4x one
/// takes it); Reset drops the resolve scratch.
#[test]
fn nonmaskable_ignores_the_mask_and_reset_drops_the_scratch() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let g = Arc::new(Graveyard::default());
        let mut nonmaskable = create_image(
            Some(&mut r),
            &g,
            ImageDesc {
                kind: ImageKind::RenderTarget,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                usage: usage::RENDERTARGET,
                pool: pool::DEFAULT,
                samples: 4,
                lockable: false,
            },
        )
        .expect("image");
        nonmaskable.ms = (1, 1);
        let nonmaskable = Arc::new(nonmaskable);
        let explicit = image(&mut r, &g, ImageKind::RenderTarget, d3dfmt::A8R8G8B8, 4);
        let mut core = Core::new(g.clone(), 16, 16, false);
        core.set_fvf(0x4);
        core.set_render_state(d3drs::MULTISAMPLEMASK as u32, 0x5);
        core.set_render_target(0, Some((nonmaskable.clone(), 0)));
        triangle(&mut core, &mut r);
        assert_eq!(r.blend_state().2, u32::MAX, "NONMASKABLE");
        core.set_render_target(0, Some((explicit.clone(), 0)));
        triangle(&mut core, &mut r);
        assert_eq!(r.blend_state().2, 0x5, "4 samples");

        assert!(core.resolved(&mut r, &explicit, 1).is_some());
        assert!(core.resolves.iter().any(Option::is_some));
        core.drop_bindings([false; 4], false);
        assert!(core.resolves.iter().all(Option::is_none));
    });
}
