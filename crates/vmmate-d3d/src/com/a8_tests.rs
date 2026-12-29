//! A8_UNORM stored as R8_UNORM (crate::format::a8_as_r8, docs/designs/d3d11-a8.md) through
//! the COM device under Wine (scripts/d3d-wine-tests.py), on by default since lane
//! a8r8-default: the caps answer, FFXV's SRV | RTV | UAV texture and its views, clears that
//! take the alpha value, and the exposure counters. No GPU executor is needed: what the
//! recorder is asked to do is checked, not pixels (vmmate-gpu tests/blend.rs draws them).

use super::release_tests::device;
use super::*;
use crate::recorder::TestOp;

/// The clears `f` makes the immediate context's recorder do.
fn recorded(c: &ID3D11DeviceContext, f: impl FnOnce()) -> Vec<TestOp> {
    let cx = c.cast_object_ref::<Context>().expect("our context");
    cx.gpu.lock().unwrap().test_ops.clear();
    f();
    std::mem::take(&mut cx.gpu.lock().unwrap().test_ops)
}

/// The switch as this process reads it: on unless the test run sets `VMMATE_D3D_A8_R8=0`.
fn on() -> bool {
    let on = crate::format::a8_as_r8();
    assert!(
        on || vmmate_brand::var("VMMATE_D3D_A8_R8").as_deref() == Ok("0"),
        "A8-as-R8 is on by default"
    );
    on
}

#[test]
fn a8_render_targets_are_advertised_by_default() {
    if !on() {
        return;
    }
    let _devices = crate::com::test_devices::shared();
    let (d, _c) = device();
    // SAFETY: a plain COM call on a live device.
    let s = unsafe { d.CheckFormatSupport(DXGI_FORMAT_A8_UNORM) }.expect("A8 supported");
    for bit in [
        D3D11_FORMAT_SUPPORT_TEXTURE2D,
        D3D11_FORMAT_SUPPORT_SHADER_SAMPLE,
        D3D11_FORMAT_SUPPORT_RENDER_TARGET,
        D3D11_FORMAT_SUPPORT_BLENDABLE,
    ] {
        assert_ne!(s & bit.0 as u32, 0, "{bit:?} in {s:#x}");
    }
    for bit in [
        D3D11_FORMAT_SUPPORT_MULTISAMPLE_RENDERTARGET,
        D3D11_FORMAT_SUPPORT_TYPED_UNORDERED_ACCESS_VIEW,
    ] {
        assert_eq!(s & bit.0 as u32, 0, "{bit:?} in {s:#x}");
    }
    // SAFETY: plain COM calls on a live device.
    let levels = |n| unsafe { d.CheckMultisampleQualityLevels(DXGI_FORMAT_A8_UNORM, n) };
    assert_eq!(levels(1).expect("one sample"), 1);
    assert_eq!(levels(4).expect("four samples"), 0, "A8 MSAA stays refused");
}

/// FFXV's cloud shadows: a 512x512 A8_UNORM SRV | RTV | UAV texture and its three
/// views are created (the null a refusal gave crashed it), its clears write the alpha value
/// into the R8 texture's only channel, and the device counts the texture once by bind flag.
#[test]
fn an_a8_texture_takes_every_view_and_clears_with_its_alpha() {
    if !on() {
        return;
    }
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let bind = (D3D11_BIND_SHADER_RESOURCE.0
        | D3D11_BIND_RENDER_TARGET.0
        | D3D11_BIND_UNORDERED_ACCESS.0) as u32;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 512,
        Height: 512,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let cx = c.cast_object_ref::<Context>().expect("our context");
    let before = cx.gpu.lock().unwrap().a8_exposure;
    let (mut t, mut rtv, mut uav, mut srv) = (None, None, None, None);
    // SAFETY: a valid description, no initial data; default views of a live texture.
    unsafe {
        d.CreateTexture2D(&desc, None, Some(&mut t))
            .expect("A8 SRV | RTV | UAV texture");
        let t = t.as_ref().expect("texture");
        d.CreateRenderTargetView(t, None, Some(&mut rtv))
            .expect("rtv");
        d.CreateUnorderedAccessView(t, None, Some(&mut uav))
            .expect("uav");
        d.CreateShaderResourceView(t, None, Some(&mut srv))
            .expect("srv");
    }
    let (rtv, uav) = (rtv.expect("rtv"), uav.expect("uav"));
    assert!(srv.is_some());
    let e = cx.gpu.lock().unwrap().a8_exposure;
    assert_eq!(
        (
            e.textures - before.textures,
            e.rt - before.rt,
            e.uav - before.uav,
            e.srv - before.srv
        ),
        (1, 1, 1, 1),
        "{e:?}"
    );
    let rid = rtv.cast_object_ref::<Rtv>().expect("our rtv").id;
    let uid = uav.cast_object_ref::<Uav>().expect("our uav").id;
    let colour = [0.1f32, 0.2, 0.3, 0.75];
    // SAFETY: plain COM calls on live objects.
    let ops = recorded(&c, || unsafe {
        c.ClearRenderTargetView(&rtv, &colour);
        c.ClearUnorderedAccessViewFloat(&uav, &colour);
        c.ClearUnorderedAccessViewUint(&uav, &[1, 2, 3, 200]);
    });
    assert_eq!(
        ops,
        [
            TestOp::ClearRtv(rid, [0.75; 4]),
            TestOp::ClearUav(uid, true, [0.75f32.to_bits(); 4]),
            TestOp::ClearUav(uid, false, [200; 4]),
        ]
    );
}

/// The A8 texture of FFXV's cloud shadows (SRV | RTV | UAV) or an SRV-only one.
fn a8_desc(bind: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

/// The lines `f` logs on this thread.
fn logged(f: impl FnOnce()) -> Vec<String> {
    LOG_CAPTURE.with_borrow_mut(|c| *c = Some(Vec::new()));
    f();
    LOG_CAPTURE
        .with_borrow_mut(|c| c.take())
        .unwrap_or_default()
}

/// A texture with the UAV bind flag logs its shape at creation (FFXV exits without releasing
/// its device, so the summary may never come); an SRV-only one logs none.
#[test]
fn a8_textures_with_uav_binding_log_their_shape_at_creation() {
    if !on() {
        return;
    }
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let cx = c.cast_object_ref::<Context>().expect("our context");
    let create = |bind: u32| {
        let mut t = None;
        // SAFETY: a valid description, no initial data.
        unsafe { d.CreateTexture2D(&a8_desc(bind), None, Some(&mut t)) }.expect("A8 texture");
        t.expect("texture")
    };
    let srv = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    let all = srv | (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32;
    let mut keep = Vec::new();
    let lines = logged(|| keep.push(create(srv)));
    assert!(
        !lines.iter().any(|l| l.contains("UAV binding")),
        "SRV only: {lines:?}"
    );
    let lines = logged(|| keep.push(create(all)));
    let n = cx.gpu.lock().unwrap().a8_exposure.device;
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("UAV binding"))
            .collect::<Vec<_>>(),
        [&format!(
            "a8-r8 device={n} A8_UNORM texture with UAV binding: bind 0xa8, 64x32, mips 1, array 1, misc 0x0"
        )]
    );
}

/// The summary of a device the app never releases comes at process detach, once: the
/// detach path prints it, a second detach and the device's later release print nothing. A
/// device released first prints it at release, and detach then has nothing for it.
#[test]
fn a8_summary_prints_once_at_detach_or_release() {
    if !on() {
        return;
    }
    // (detach takes every registered device: no other device-creating test runs meanwhile)
    let _devices = crate::com::test_devices::exclusive();
    let summary_of = |lines: &[String], n: u32| {
        let head = format!("a8-r8 summary device={n} ");
        lines.iter().filter(|l| l.starts_with(&head)).count()
    };
    let detach = || {
        let mut lines = Vec::new();
        super::a8_detach::summaries(&mut |l| lines.push(l.to_owned()));
        lines
    };
    // never released before detach
    let (d, c) = device();
    let mut t = None;
    // SAFETY: a valid description, no initial data.
    unsafe { d.CreateTexture2D(&a8_desc(0x8 | 0x80), None, Some(&mut t)) }.expect("A8 texture");
    let n = c
        .cast_object_ref::<Context>()
        .expect("our context")
        .gpu
        .lock()
        .unwrap()
        .a8_exposure
        .device;
    assert_ne!(n, 0);
    let first = detach();
    assert_eq!(summary_of(&first, n), 1, "{first:?}");
    assert!(
        first.iter().any(|l| l
            == &format!("a8-r8 summary device={n} textures=1 rt=0 uav=1 srv=1 derived_blends=0 refused_draws=0")),
        "{first:?}"
    );
    assert_eq!(summary_of(&detach(), n), 0, "a second detach");
    let released = logged(|| drop((t, d, c)));
    assert_eq!(
        summary_of(&released, n),
        0,
        "release after detach: {released:?}"
    );
    // released before detach
    let (d, c) = device();
    let mut t = None;
    // SAFETY: as above.
    unsafe { d.CreateTexture2D(&a8_desc(0x8), None, Some(&mut t)) }.expect("A8 texture");
    let m = c
        .cast_object_ref::<Context>()
        .expect("our context")
        .gpu
        .lock()
        .unwrap()
        .a8_exposure
        .device;
    let released = logged(|| drop((t, d, c)));
    assert_eq!(summary_of(&released, m), 1, "release: {released:?}");
    assert_eq!(summary_of(&detach(), m), 0, "detach after release");
    // the writer DllMain gives it (stderr; the log file only with VMMATE_D3D_LOG set)
    super::a8_detach::write_raw("a8-r8 detach writer test line");
}
