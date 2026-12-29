//! Direct3D 11 views and their resources (lane D11REF; docs/designs/d3d11-view-refs.md):
//! by default (`VMMATE_D3D11_VIEW_REFS=0` turns it off) a view keeps its resource object with
//! a reference the app does not see, as Windows does. Windows target, run under Wine (both arches) by
//! scripts/linux-pregate.sh.
//!
//! The sequences come from FFXV's crash (a Release on a texture already freed): the creation
//! pointer used after the app's last Release while a view lives, and a Release past the app's
//! count. On main both reach freed memory (the second panics with windows-core's
//! "Object has been over-released.").

use super::release_tests::{device, release};
use super::*;
use std::sync::Weak as ArcWeak;

/// This thread's `VMMATE_D3D11_VIEW_REFS` for the guard's life.
struct Switch;

impl Switch {
    fn set(on: bool) -> Switch {
        refs::set_view_refs_for_test(Some(on));
        Switch
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        refs::set_view_refs_for_test(None);
    }
}

/// AddRef through the interface pointer's own vtable.
///
/// # Safety
/// `p` is a live interface pointer.
unsafe fn add_ref(p: usize) -> u32 {
    let p = p as *mut c_void;
    // SAFETY: per the contract.
    unsafe {
        let u = IUnknown::from_raw_borrowed(&p).expect("non-null");
        (Interface::vtable(u).AddRef)(p)
    }
}

/// The count the app sees (Wine's tests' get_refcount: AddRef, then what Release reports).
///
/// # Safety
/// `p` is a live interface pointer.
unsafe fn count(p: usize) -> u32 {
    // SAFETY: per the contract; the pair leaves the count as it was.
    unsafe {
        add_ref(p);
        release(p)
    }
}

fn desc2(bind: D3D11_BIND_FLAG, format: DXGI_FORMAT) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    }
}

const COLOUR: D3D11_BIND_FLAG = D3D11_BIND_FLAG(
    D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_UNORDERED_ACCESS.0,
);

fn texture2d(dev: &ID3D11Device) -> ID3D11Texture2D {
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe {
        dev.CreateTexture2D(
            &desc2(COLOUR, DXGI_FORMAT_R8G8B8A8_UNORM),
            None,
            Some(&mut t),
        )
    }
    .unwrap();
    t.unwrap()
}

fn depth2d(dev: &ID3D11Device) -> ID3D11Texture2D {
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe {
        dev.CreateTexture2D(
            &desc2(D3D11_BIND_DEPTH_STENCIL, DXGI_FORMAT_D24_UNORM_S8_UINT),
            None,
            Some(&mut t),
        )
    }
    .unwrap();
    t.unwrap()
}

fn texture1d(dev: &ID3D11Device) -> ID3D11Texture1D {
    let desc = D3D11_TEXTURE1D_DESC {
        Width: 64,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: COLOUR.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture1D(&desc, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

fn texture3d(dev: &ID3D11Device) -> ID3D11Texture3D {
    let desc = D3D11_TEXTURE3D_DESC {
        Width: 16,
        Height: 16,
        Depth: 4,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: COLOUR.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture3D(&desc, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

/// A structured buffer the shader stages and UAVs can view.
fn buffer(dev: &ID3D11Device) -> ID3D11Buffer {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: 16,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&desc, None, Some(&mut b)) }.unwrap();
    b.unwrap()
}

/// A view of `res` of each kind it takes (whole-resource descriptions).
fn views(dev: &ID3D11Device, res: &ID3D11Resource, depth: bool) -> Vec<ID3D11View> {
    let mut out: Vec<ID3D11View> = Vec::new();
    // SAFETY: plain COM calls; a kind the resource does not take is skipped.
    unsafe {
        if depth {
            let mut v = None;
            dev.CreateDepthStencilView(res, None, Some(&mut v)).unwrap();
            out.push(v.unwrap().cast().unwrap());
            return out;
        }
        let mut s = None;
        dev.CreateShaderResourceView(res, None, Some(&mut s))
            .unwrap();
        out.push(s.unwrap().cast().unwrap());
        let mut u = None;
        dev.CreateUnorderedAccessView(res, None, Some(&mut u))
            .unwrap();
        out.push(u.unwrap().cast().unwrap());
        if res.cast::<ID3D11Buffer>().is_err() {
            let mut r = None;
            dev.CreateRenderTargetView(res, None, Some(&mut r)).unwrap();
            out.push(r.unwrap().cast().unwrap());
        }
    }
    out
}

/// One resource of each kind, with whether it is a depth texture.
fn resources(dev: &ID3D11Device) -> Vec<(ID3D11Resource, bool)> {
    vec![
        (texture1d(dev).cast().unwrap(), false),
        (texture2d(dev).cast().unwrap(), false),
        (depth2d(dev).cast().unwrap(), true),
        (texture3d(dev).cast().unwrap(), false),
        (buffer(dev).cast().unwrap(), false),
    ]
}

/// The data behind one of our resources, weakly: dead once the object and every view are
/// gone (each holds it).
fn data_of(res: &ID3D11Resource) -> Box<dyn Fn() -> bool> {
    fn alive<T: 'static>(w: ArcWeak<T>) -> Box<dyn Fn() -> bool> {
        Box::new(move || w.strong_count() > 0)
    }
    if let Ok(t) = res.cast_object_ref::<Texture2D>() {
        return alive(Arc::downgrade(&t.0));
    }
    if let Ok(t) = res.cast_object_ref::<Texture1D>() {
        return alive(Arc::downgrade(&t.0));
    }
    if let Ok(t) = res.cast_object_ref::<Texture3D>() {
        return alive(Arc::downgrade(&t.0));
    }
    alive(Arc::downgrade(&res.cast_object_ref::<Buffer>().unwrap().0))
}

/// Wine's d3d11 tests (test_create_rendertarget_view, ..._depthstencil_view,
/// ..._shader_resource_view, ..._unordered_access_view), which pass on Windows: creating a
/// view leaves its resource's count as it was, and the device's count grows. Every resource
/// kind and view kind, the switch on and off.
#[test]
fn view_creation_leaves_the_resource_count() {
    let _devices = crate::com::test_devices::shared();
    for on in [true, false] {
        let _s = Switch::set(on);
        let (dev, _ctx) = device();
        for (res, depth) in resources(&dev) {
            let p = res.as_raw() as usize;
            // SAFETY: `res` holds a reference.
            let before = unsafe { count(p) };
            // SAFETY: as above.
            let dev_before = unsafe { count(dev.as_raw() as usize) };
            let vs = views(&dev, &res, depth);
            // SAFETY: as above.
            let with_views = unsafe { count(p) };
            assert_eq!(with_views, before, "on={on}: views counted on the resource");
            // SAFETY: as above.
            let dev_after = unsafe { count(dev.as_raw() as usize) };
            assert!(
                dev_after > dev_before,
                "on={on}: device {dev_after} <= {dev_before}"
            );
            drop(vs);
            // SAFETY: as above.
            assert_eq!(unsafe { count(p) }, before, "on={on}: after the views went");
        }
    }
}

/// The app's last Release of each kind of resource while views of it live: it reports 0, the
/// object keeps its address, GetResource answers that same pointer (count 1 again, Windows'
/// revival), the views still bind and clear, and the data goes with the last view.
#[test]
fn views_keep_the_object_past_its_last_public_release() {
    let _devices = crate::com::test_devices::shared();
    let _s = Switch::set(true);
    let (dev, ctx) = device();
    for (res, depth) in resources(&dev) {
        let alive = data_of(&res);
        let buffer = res.cast::<ID3D11Buffer>().is_ok();
        let vs = views(&dev, &res, depth);
        let p = res.into_raw() as usize;
        // SAFETY: the app's only reference.
        assert_eq!(unsafe { release(p) }, 0, "the app's last Release");
        assert!(alive(), "the views keep the data");
        for v in &vs {
            // SAFETY: plain COM call.
            let r = unsafe { v.GetResource() }.unwrap();
            assert_eq!(
                r.as_raw() as usize,
                p,
                "GetResource answers the creation pointer"
            );
            // SAFETY: the reference GetResource took is the app's only one.
            assert_eq!(unsafe { count(p) }, 1, "revived at 1");
            if !buffer {
                // a texture's AddRef reports the app's count too (a buffer's, a bindable
                // kind's, the raw one, as for a bound buffer on main)
                // SAFETY: a live pointer; the pair leaves the count as it was.
                unsafe {
                    assert_eq!(add_ref(p), 2, "AddRef: the app's count");
                    assert_eq!(release(p), 1);
                }
            }
            drop(r);
        }
        // SAFETY: plain COM calls on live views.
        unsafe {
            for v in &vs {
                if let Ok(rtv) = v.cast::<ID3D11RenderTargetView>() {
                    ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                    ctx.ClearRenderTargetView(&rtv, &[0.25, 0.5, 0.75, 1.0]);
                } else if let Ok(dsv) = v.cast::<ID3D11DepthStencilView>() {
                    ctx.OMSetRenderTargets(None, &dsv);
                    ctx.ClearDepthStencilView(&dsv, D3D11_CLEAR_DEPTH.0, 1.0, 0);
                } else if let Ok(srv) = v.cast::<ID3D11ShaderResourceView>() {
                    ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                }
            }
            ctx.ClearState();
            ctx.Flush();
        }
        drop(vs);
        assert!(!alive(), "the last view freed the object and its data");
    }
}

/// A view of each kind holding the resource alone, and the app's Releases past its count
/// (FFXV's call): each reports 0 and frees nothing; the view still answers the same live
/// object, and everything is freed once the view goes. On main the second Release panics.
#[test]
fn releases_past_the_app_count_are_ignored_while_a_view_keeps_it() {
    let _devices = crate::com::test_devices::shared();
    let _s = Switch::set(true);
    let (dev, _ctx) = device();
    for (res, depth) in resources(&dev) {
        let alive = data_of(&res);
        let vs = views(&dev, &res, depth);
        let p = res.into_raw() as usize;
        for _ in 0..3 {
            // SAFETY: deliberately past the app's count; the views' references keep it.
            assert_eq!(unsafe { release(p) }, 0);
        }
        assert!(alive());
        // SAFETY: plain COM call.
        let r = unsafe { vs[0].GetResource() }.unwrap();
        assert_eq!(r.as_raw() as usize, p);
        // SAFETY: `r` holds a reference.
        assert_eq!(unsafe { count(p) }, 1);
        drop(r);
        drop(vs);
        assert!(!alive(), "nothing kept past the last view");
    }
}

/// Release while bound: the app lets go of an SRV bound to the pixel stage and of its
/// texture; the binding answers both (the same pointers), and ClearState frees them.
#[test]
fn release_while_bound() {
    let _devices = crate::com::test_devices::shared();
    let _s = Switch::set(true);
    let (dev, ctx) = device();
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateShaderResourceView(&t, None, Some(&mut v))
            .unwrap();
        ctx.PSSetShaderResources(0, Some(&[v.clone()]));
    }
    let (tp, vp) = (t.into_raw() as usize, v.unwrap().into_raw() as usize);
    // SAFETY: the app's references, released (the view first, then its texture, and the
    // other order on a second texture below).
    unsafe {
        assert_eq!(release(vp), 0);
        assert_eq!(release(tp), 0);
    }
    let mut got = [None];
    // SAFETY: plain COM calls.
    unsafe { ctx.PSGetShaderResources(0, Some(&mut got)) };
    let got = got[0].take().expect("still bound");
    assert_eq!(got.as_raw() as usize, vp);
    // SAFETY: plain COM call.
    let r = unsafe { got.GetResource() }.unwrap();
    assert_eq!(r.as_raw() as usize, tp);
    drop((r, got));
    assert!(alive());
    // SAFETY: plain COM call.
    unsafe { ctx.ClearState() };
    assert!(!alive(), "ClearState gave back the last references");
}

/// Runs test `name` of this module alone in a process of its own (this executable again) with
/// `VMMATE_D3D11_VIEW_REFS` set to `switch` (None: unset, the default) and no test override, and
/// asserts that it passed. The switch is read once and texture hooks are process-wide, so a
/// test of the process's own setting needs a fresh process. True in that process.
fn alone(name: &str, switch: Option<&str>) -> bool {
    if std::env::var_os("VMMATE_VIEW_REFS_TEST_CHILD").is_some() {
        return true;
    }
    let name = format!("com::view_refs_tests::{name}");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([name.as_str(), "--exact", "--test-threads=1"])
        .env("VMMATE_VIEW_REFS_TEST_CHILD", "1");
    match switch {
        Some(v) => cmd.env("VMMATE_D3D11_VIEW_REFS", v),
        None => cmd.env_remove("VMMATE_D3D11_VIEW_REFS"),
    };
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{name} with VMMATE_D3D11_VIEW_REFS={switch:?}: {}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Sequence 1 with nothing set (the default): the app's last Release of a texture
/// while its view lives, then GetResource, and the app's Release through its creation
/// pointer. As on Windows, the view keeps the object: GetResource answers the creation
/// pointer at count 1, that Release balances it, and the data goes with the last view. On
/// 1717e9fcd the default kept the object only weakly: GetResource made a new object and the
/// creation pointer was freed memory (docs/designs/d3d11-view-refs.md), and no texture was
/// hooked.
#[test]
fn repro_identity() {
    if !alone("repro_identity", None) {
        return;
    }
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v)) }.unwrap();
    let v = v.unwrap();
    assert!(
        refs::kept_kinds_hooked(),
        "the view keeps its texture with a hidden reference by default"
    );
    let p = t.into_raw() as usize;
    // SAFETY: the app's only reference.
    assert_eq!(unsafe { release(p) }, 0, "the app's last Release");
    assert!(alive(), "the view keeps the data");
    // SAFETY: plain COM call.
    let r = unsafe { v.GetResource() }.unwrap();
    assert_eq!(
        r.as_raw() as usize,
        p,
        "GetResource answers the creation pointer"
    );
    // SAFETY: GetResource's reference, given back through the creation pointer.
    assert_eq!(unsafe { release(r.into_raw() as usize) }, 0);
    assert!(alive(), "the view still keeps it");
    drop(v);
    assert!(!alive(), "nothing kept past the last view");
}

/// Sequence 2 with nothing set (the default), FFXV's crash: Releases past the app's
/// count on a texture while its view lives each report 0 and free nothing; the view still
/// answers the creation pointer, and the last view frees the object and its data. A texture
/// whose view only the context binds goes with the device: the app's last device reference
/// frees the context, its binding, the view and the texture. On 1717e9fcd the second Release found the
/// freed object and windows-core panicked ("Object has been over-released."), which aborts
/// this process.
#[test]
fn repro_over_release() {
    if !alone("repro_over_release", None) {
        return;
    }
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let (dev, ctx) = device();
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v)) }.unwrap();
    let v = v.unwrap();
    // the old default fails here, by assertion, before any Release past the count
    assert!(
        refs::kept_kinds_hooked(),
        "the view keeps its texture with a hidden reference by default"
    );
    let p = t.into_raw() as usize;
    for _ in 0..3 {
        // SAFETY: the app's reference, then past it; the view's reference keeps the object.
        assert_eq!(unsafe { release(p) }, 0);
    }
    assert!(alive(), "the view keeps the data");
    // SAFETY: plain COM call.
    let r = unsafe { v.GetResource() }.unwrap();
    assert_eq!(r.as_raw() as usize, p, "the same live object");
    drop((r, v));
    assert!(!alive(), "the last view freed the object and its data");
    // a second texture whose only view the context still binds when the app lets go of
    // everything: the device's release frees the context, its binding, the view, then the
    // texture
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateShaderResourceView(&t, None, Some(&mut v))
            .unwrap();
        ctx.PSSetShaderResources(0, Some(&[v.clone()]));
    }
    let p = t.into_raw() as usize;
    for _ in 0..2 {
        // SAFETY: as above.
        assert_eq!(unsafe { release(p) }, 0);
    }
    drop(v);
    assert!(alive(), "the binding keeps the view and the texture");
    drop((ctx, dev));
    assert!(
        !alive(),
        "the device's release freed the binding, the view and the texture"
    );
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "the device freed with the app's last references"
    );
}

/// The kill switch (`VMMATE_D3D11_VIEW_REFS=0`) keeps the behaviour from before the flip: the
/// object goes with the app's last Release, and GetResource makes a live one over the same
/// data. It runs in a process of its own with only the variable set (no test override), where
/// no texture vtable is hooked before or after it, as before.
#[test]
fn switch_off_keeps_main_behaviour() {
    if !alone("switch_off_keeps_main_behaviour", Some("0")) {
        return;
    }
    assert!(
        !refs::view_refs_on(),
        "VMMATE_D3D11_VIEW_REFS=0 turns it off"
    );
    assert!(
        !refs::kept_kinds_hooked(),
        "a fresh process: no texture hooked"
    );
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v)) }.unwrap();
    let v = v.unwrap();
    let w = t.downgrade().unwrap();
    // SAFETY: the app's only reference.
    assert_eq!(unsafe { release(t.into_raw() as usize) }, 0);
    assert!(
        w.upgrade().is_none(),
        "the object went with the app's last Release"
    );
    assert!(alive());
    // SAFETY: plain COM call.
    let r = unsafe { v.GetResource() }.unwrap();
    // SAFETY: `r` holds a reference.
    assert_eq!(unsafe { count(r.as_raw() as usize) }, 1);
    drop((r, v));
    assert!(!alive());
    assert!(
        !refs::kept_kinds_hooked(),
        "the switch off hooks no texture"
    );
}

/// The device's release decision with more view-only resources than it walks
/// (`refs::kept_of_device`'s bound): the device stays usable while the app holds it, its
/// count stays above 0, and the app's last references free it all (no leak).
#[test]
fn many_view_only_resources_and_the_device_decision() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = Switch::set(true);
    let (dev, ctx) = device();
    // SAFETY: `dev` holds a reference.
    let baseline = unsafe { count(dev.as_raw() as usize) };
    let mut vs = Vec::new();
    for _ in 0..100 {
        let t = texture2d(&dev);
        let mut v = None;
        // SAFETY: plain COM call.
        unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v)) }.unwrap();
        vs.push(v.unwrap());
        // the app's last texture reference: only the view keeps it (a device candidate)
        drop(t);
    }
    // SAFETY: `dev` holds a reference (a device decision on every Release; with more
    // candidates than it walks, the count reported is a lower bound of the app's)
    let n = unsafe { count(dev.as_raw() as usize) };
    assert!(n >= 1, "the app still holds the device");
    for _ in 0..10 {
        let t = texture2d(&dev);
        drop(t);
    }
    // SAFETY: plain COM call.
    unsafe {
        ctx.PSSetShaderResources(0, Some(&[Some(vs[0].clone())]));
        ctx.ClearState();
    }
    drop(vs);
    // SAFETY: `dev` holds a reference; the walk is back under the bound.
    let n = unsafe { count(dev.as_raw() as usize) };
    assert_eq!(n, baseline, "exact again");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// Views dropped on one thread while another releases the app's texture references past
/// their count and asks the views for the resource: no panic, no early free, everything
/// freed at the end.
#[test]
fn view_drops_against_app_releases_on_another_thread() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = Switch::set(true);
    let (dev, ctx) = device();
    for _ in 0..200 {
        let t = texture2d(&dev);
        let alive = data_of(&t.cast().unwrap());
        let mut v = (None, None);
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateShaderResourceView(&t, None, Some(&mut v.0))
                .unwrap();
            dev.CreateRenderTargetView(&t, None, Some(&mut v.1))
                .unwrap();
        }
        let (srv, rtv) = (v.0.unwrap(), v.1.unwrap());
        let tp = t.into_raw() as usize;
        let sp = srv.clone().into_raw() as usize;
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let b = barrier.clone();
        let app = std::thread::spawn(move || {
            refs::set_view_refs_for_test(Some(true));
            let sp = sp as *mut c_void;
            // SAFETY: the reference handed over.
            let srv = unsafe { ID3D11ShaderResourceView::from_raw(sp) };
            b.wait();
            for _ in 0..4 {
                // SAFETY: plain COM call.
                let r = unsafe { srv.GetResource() }.unwrap();
                assert_eq!(r.as_raw() as usize, tp);
                drop(r);
            }
            // SAFETY: the app's reference, then one past it.
            unsafe {
                release(tp);
                release(tp);
            }
            drop(srv);
        });
        barrier.wait();
        drop(rtv);
        drop(srv);
        app.join().expect("no panic");
        assert!(!alive(), "freed once every view went");
    }
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A D3D11 swap chain's buffers (a composition swap chain: no window): GetBuffer answers
/// the same object; its count is the app's (Windows: the swap chain's reference is internal),
/// a Release past it frees nothing, and ResizeBuffers refuses while the app holds a buffer
/// and succeeds once it let go. Buffer 1 of a sequential chain the same.
#[test]
fn swap_chain_buffers_count_like_windows() {
    let _devices = crate::com::test_devices::shared();
    let _stand_in = executor_or_stand_in("swap_chain_buffers_count_like_windows");
    let _s = Switch::set(true);
    let (dev, _ctx) = device();
    let sc = swap_chain(&dev);
    let resize = || {
        // SAFETY: plain COM call.
        unsafe { sc.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0)) }
    };
    for i in [0, 1] {
        // SAFETY: plain COM calls.
        unsafe {
            let a: ID3D11Texture2D = sc.GetBuffer(i).unwrap();
            let b: ID3D11Texture2D = sc.GetBuffer(i).unwrap();
            assert_eq!(a.as_raw(), b.as_raw(), "buffer {i}: the same object");
            drop(b);
            let p = a.as_raw() as usize;
            assert_eq!(count(p), 1, "buffer {i}: the app's one reference");
            assert!(resize().is_err(), "buffer {i}: the app still holds it");
            assert_eq!(release(a.into_raw() as usize), 0);
            assert_eq!(release(p), 0, "buffer {i}: past the app's count, ignored");
            let c: ID3D11Texture2D = sc.GetBuffer(i).unwrap();
            assert_eq!(c.as_raw() as usize, p, "buffer {i}: still the swap chain's");
        }
    }
    resize().expect("nothing held");
}

fn swap_chain(dev: &ID3D11Device) -> IDXGISwapChain1 {
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }.unwrap();
    // SAFETY: the reference CreateDXGIFactory1 returned.
    let f = unsafe { IDXGIFactory2::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: 320,
        Height: 240,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    };
    // SAFETY: plain COM call.
    unsafe { f.CreateSwapChainForComposition(dev, &desc, None) }.unwrap()
}

/// A view-kept texture released through each of its interfaces (each vtable's Release is
/// hooked), past the app's count: ignored on every one; two views and a view made from
/// GetResource's pointer share the object; the last view frees it.
#[test]
fn every_interface_of_a_view_kept_texture() {
    let _devices = crate::com::test_devices::shared();
    let _s = Switch::set(true);
    let (dev, _ctx) = device();
    let t = texture2d(&dev);
    let alive = data_of(&t.cast().unwrap());
    let mut v1 = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v1)) }.unwrap();
    let v1 = v1.unwrap();
    let ifaces: Vec<usize> = vec![
        t.cast::<IDXGIResource>().unwrap().into_raw() as usize,
        t.cast::<IDXGISurface1>().unwrap().into_raw() as usize,
        t.cast::<ID3D10Texture2D>().unwrap().into_raw() as usize,
        t.cast::<IUnknown>().unwrap().into_raw() as usize,
    ];
    let p = t.into_raw() as usize;
    for &i in &ifaces {
        // SAFETY: the reference the cast above took.
        unsafe { release(i) };
    }
    // SAFETY: the app's last reference, then one past it through each interface.
    unsafe {
        assert_eq!(release(p), 0);
        for &i in &ifaces {
            assert_eq!(release(i), 0, "through {i:#x}: ignored");
        }
    }
    assert!(alive());
    // SAFETY: plain COM call.
    let r = unsafe { v1.GetResource() }.unwrap();
    assert_eq!(r.as_raw() as usize, p);
    let mut v2 = None;
    // SAFETY: plain COM call on the revived object.
    unsafe { dev.CreateRenderTargetView(&r, None, Some(&mut v2)) }.unwrap();
    // SAFETY: `r` holds the app's one reference.
    assert_eq!(unsafe { count(p) }, 1, "two views, one app reference");
    drop(r);
    drop(v1);
    assert!(alive(), "the second view keeps it");
    drop(v2);
    assert!(!alive());
}

/// ResizeBuffers with a live render-target view of the buffer (the app released the buffer
/// itself) succeeds, as on main (Windows refuses; VMMate never counted views there), and the
/// view keeps the old buffer usable until it goes.
#[test]
fn resize_buffers_with_a_live_view() {
    let _devices = crate::com::test_devices::shared();
    let _stand_in = executor_or_stand_in("resize_buffers_with_a_live_view");
    let _s = Switch::set(true);
    let (dev, ctx) = device();
    let sc = swap_chain(&dev);
    // SAFETY: plain COM calls.
    unsafe {
        let b: ID3D11Texture2D = sc.GetBuffer(0).unwrap();
        let alive = data_of(&b.cast().unwrap());
        let mut rtv = None;
        dev.CreateRenderTargetView(&b, None, Some(&mut rtv))
            .unwrap();
        let rtv = rtv.unwrap();
        drop(b);
        sc.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
            .expect("views do not hold the buffers here");
        assert!(alive(), "the view keeps the old buffer");
        ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
        drop(rtv);
        assert!(!alive());
    }
}

/// `VMMATE_D3D11_LIST_REFS` for this thread, for the guard's life: on, or off in the red form.
struct ListSwitch;

impl ListSwitch {
    fn set() -> ListSwitch {
        refs::set_list_refs_for_test(Some(!list_refs_red()));
        ListSwitch
    }
}

impl Drop for ListSwitch {
    fn drop(&mut self) {
        refs::set_list_refs_for_test(None);
    }
}

/// The red form of the command-list tests (`VMMATE_LIST_REFS_TEST_RED=1`, set only in a child
/// process by `the_list_tests_fail_with_the_switch_off`): the switch off, as main.
fn list_refs_red() -> bool {
    std::env::var_os("VMMATE_LIST_REFS_TEST_RED").is_some()
}

fn deferred_context(dev: &ID3D11Device) -> ID3D11DeviceContext {
    let mut dc = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateDeferredContext(0, Some(&mut dc)) }.unwrap();
    dc.unwrap()
}

fn finish(dc: &ID3D11DeviceContext, restore: bool) -> ID3D11CommandList {
    let mut l = None;
    // SAFETY: plain COM call.
    unsafe { dc.FinishCommandList(restore, Some(&mut l)) }.unwrap();
    l.unwrap()
}

/// The app releases everything it holds on the object behind `p` and then once more (its
/// count includes the operations' and the deferred state's references, as on main: Release
/// reports them until they are gone): with the switch on the object outlives it (the list's
/// hidden reference), and a further Release is ignored. On main the extra Release freed the
/// object under the list (replay and the list's release then reached freed memory): the red
/// form stops there (exit 3) before anything reaches it.
///
/// # Safety
/// `p` holds the app's reference.
unsafe fn over_release(p: usize, alive: &dyn Fn() -> bool, what: &str) {
    // SAFETY: per the contract, then Releases past the app's count (the point of the test).
    unsafe {
        let mut n = release(p);
        for _ in 0..8 {
            if n == 0 {
                break;
            }
            n = release(p);
        }
        assert_eq!(n, 0, "{what}: the count reaches 0");
        if !alive() {
            assert!(list_refs_red(), "{what}: freed while the list holds it");
            eprintln!("list refs red run: {what}: freed while a command list still holds it");
            std::process::exit(3);
        }
        assert_eq!(release(p), 0, "{what}: past the app's count");
        assert!(alive(), "{what}: freed by a Release past the app's count");
    }
}

fn srv_of(dev: &ID3D11Device, t: &ID3D11Texture2D) -> ID3D11ShaderResourceView {
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(t, None, Some(&mut v)) }.unwrap();
    v.unwrap()
}

fn constant_buffer(dev: &ID3D11Device, dynamic: bool) -> ID3D11Buffer {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: if dynamic {
            D3D11_USAGE_DYNAMIC
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: if dynamic {
            D3D11_CPU_ACCESS_WRITE.0 as u32
        } else {
            0
        },
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&desc, None, Some(&mut b)) }.unwrap();
    b.unwrap()
}

/// What a command list records here: a constant buffer, a shader resource view (its texture
/// released by the app at once: only the view keeps its data), and a copy between two
/// textures. Each object's pointer (the app's reference) and its liveness.
struct Recorded {
    objs: Vec<(usize, Alive, &'static str)>,
}

/// Whether an object's data lives (`data_of`).
type Alive = Box<dyn Fn() -> bool>;

fn record(dev: &ID3D11Device, dc: &ID3D11DeviceContext) -> Recorded {
    let cb = constant_buffer(dev, false);
    let tv = texture2d(dev);
    let srv = srv_of(dev, &tv);
    let view_alive = data_of(&tv.cast().unwrap());
    drop(tv);
    let (dst, src) = (texture2d(dev), texture2d(dev));
    // SAFETY: plain COM calls on a deferred context.
    unsafe {
        dc.VSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
        dc.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
        dc.CopyResource(&dst, &src);
        dc.Draw(3, 0);
    }
    let cb_alive = data_of(&cb.cast().unwrap());
    let dst_alive = data_of(&dst.cast().unwrap());
    let src_alive = data_of(&src.cast().unwrap());
    Recorded {
        objs: vec![
            (cb.into_raw() as usize, cb_alive, "constant buffer"),
            (srv.into_raw() as usize, view_alive, "shader resource view"),
            (dst.into_raw() as usize, dst_alive, "copy destination"),
            (src.into_raw() as usize, src_alive, "copy source"),
        ],
    }
}

impl Recorded {
    /// Every object over-released by the app (`over_release`).
    fn over_release(&self) {
        for (p, alive, what) in &self.objs {
            // SAFETY: the app's references, handed over by `record`.
            unsafe { over_release(*p, alive, what) };
        }
    }
    fn all_freed(&self) -> bool {
        self.objs.iter().all(|o| !(o.1)())
    }
}

/// FinishCommandList, then the app's over-releases while only the list holds the objects,
/// then ExecuteCommandList twice: nothing freed until the list goes, then all of it, once.
#[test]
fn over_release_while_only_a_command_list_holds_the_object() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = ListSwitch::set();
    let (dev, ctx) = device();
    let dc = deferred_context(&dev);
    let rec = record(&dev, &dc);
    let list = finish(&dc, false);
    rec.over_release();
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ExecuteCommandList(&list, false);
        ctx.ExecuteCommandList(&list, false);
        ctx.Flush();
    }
    assert!(!rec.all_freed(), "the list keeps its objects");
    drop(list);
    drop(dc);
    assert!(rec.all_freed(), "the list's release frees them");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The app's over-releases while the deferred context still holds the recorded operations
/// (and its state the bound objects), then FinishCommandList (restoring the state: the next
/// list starts with those bindings), the deferred context released, ExecuteCommandList.
#[test]
fn over_release_before_finish_command_list() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = ListSwitch::set();
    let (dev, ctx) = device();
    let dc = deferred_context(&dev);
    let rec = record(&dev, &dc);
    rec.over_release();
    let list = finish(&dc, true);
    // SAFETY: plain COM call: the next list's first operation restores the state.
    unsafe { dc.Draw(3, 0) };
    let next = finish(&dc, false);
    drop(dc);
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ExecuteCommandList(&list, true);
        ctx.ExecuteCommandList(&next, false);
        ctx.Flush();
    }
    drop(list);
    assert!(
        !rec.all_freed(),
        "the next list restores (keeps) the bound objects"
    );
    drop(next);
    assert!(rec.all_freed(), "the lists' release frees them");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A deferred Map/Unmap of a dynamic buffer (WRITE_DISCARD, then NO_OVERWRITE): the Unmap's
/// operation writes the buffer at execution; the app over-releases the buffer after
/// FinishCommandList, and the list still executes and frees it once.
#[test]
fn over_release_after_a_deferred_map_and_unmap() {
    over_release_mapped(None);
}

/// [`over_release_after_a_deferred_map_and_unmap`] with the list spliced
/// (`VMMATE_D3D11_DEFERRED_PAR` mode 2, the all-on default) whatever the environment says: the
/// chunk's steps hold the buffer as the operations do, and give it back before the list's own
/// reference goes (released after it, they reached the freed buffer and the test hung).
#[test]
fn over_release_after_a_spliced_deferred_map_and_unmap() {
    over_release_mapped(Some(2));
}

/// The deferred-list mode for one test (`par::TEST_MODE`), back to the environment's at drop.
/// Process-wide: set only under `test_devices::exclusive()`.
struct ParMode;

impl ParMode {
    fn set(mode: u8) -> ParMode {
        super::deferred::par::TEST_MODE.store(mode + 1, Ordering::SeqCst);
        ParMode
    }
}

impl Drop for ParMode {
    fn drop(&mut self) {
        super::deferred::par::TEST_MODE.store(0, Ordering::SeqCst);
    }
}

/// `mode`: the deferred-list mode pinned for the test (None: the environment's).
fn over_release_mapped(mode: Option<u8>) {
    let _devices = crate::com::test_devices::exclusive();
    let _par = mode.map(ParMode::set);
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = ListSwitch::set();
    let (dev, ctx) = device();
    let dc = deferred_context(&dev);
    let b = constant_buffer(&dev, true);
    for ty in [D3D11_MAP_WRITE_DISCARD, D3D11_MAP_WRITE_NO_OVERWRITE] {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: plain COM calls; the mapping holds 256 bytes.
        unsafe {
            dc.Map(&b, 0, ty, 0, Some(&mut m)).unwrap();
            std::ptr::write_bytes(m.pData as *mut u8, 0x5a, 256);
            dc.Unmap(&b, 0);
        }
    }
    let alive = data_of(&b.cast().unwrap());
    let list = finish(&dc, false);
    drop(dc);
    let p = b.into_raw() as usize;
    // SAFETY: the app's reference, handed over.
    unsafe { over_release(p, &*alive, "mapped buffer") };
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ExecuteCommandList(&list, false);
        ctx.Flush();
    }
    assert!(alive(), "the list keeps the buffer");
    drop(list);
    assert!(!alive(), "the list's release frees it");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A list recorded into another deferred context (ExecuteCommandList there), the inner list
/// released by the app and its objects over-released: the outer list runs the inner one's
/// operations at execution, which keep their objects (the inner list's references, shared).
#[test]
fn over_release_under_a_nested_command_list() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _s = ListSwitch::set();
    let (dev, ctx) = device();
    let dc = deferred_context(&dev);
    let rec = record(&dev, &dc);
    let inner = finish(&dc, false);
    let dc2 = deferred_context(&dev);
    // SAFETY: plain COM call.
    unsafe { dc2.ExecuteCommandList(&inner, false) };
    let outer = finish(&dc2, false);
    drop((inner, dc, dc2));
    rec.over_release();
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ExecuteCommandList(&outer, false);
        ctx.Flush();
    }
    assert!(
        !rec.all_freed(),
        "the outer list keeps the inner one's objects"
    );
    drop(outer);
    assert!(rec.all_freed(), "the outer list's release frees them");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The red form of the command-list tests: each in a child process with the switch off (as
/// main) must stop at an object freed while a list still holds it (exit 3), so the tests
/// above are known to catch it.
#[test]
fn the_list_tests_fail_with_the_switch_off() {
    if list_refs_red() {
        return;
    }
    for name in [
        "over_release_while_only_a_command_list_holds_the_object",
        "over_release_before_finish_command_list",
        "over_release_after_a_deferred_map_and_unmap",
        "over_release_after_a_spliced_deferred_map_and_unmap",
        "over_release_under_a_nested_command_list",
    ] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("com::view_refs_tests::{name}"),
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("VMMATE_LIST_REFS_TEST_RED", "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.code() == Some(3) && text.contains("list refs red run:"),
            "{name} with the switch off: {}\n{text}",
            out.status
        );
    }
}
