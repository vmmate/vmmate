//! ID3D11DeviceContext1::SwapDeviceContextState under Wine (scripts/d3d-wine-tests.py): the
//! state moves between the context and its state objects by exchange (no per-slot AddRef or
//! Release), Get* answer the active state, a fresh object activates the cleared state, the
//! app-visible counts of bound objects stay as they were, and the cost per swap with every
//! shader-resource slot of every stage bound (Direct2D swaps twice per draw).

use super::release_tests::{device, release};
use super::*;

/// The app-visible count of `i` (AddRef and Release through its own, hooked, vtable).
fn count<I: Interface>(i: &I) -> u32 {
    let p = i.as_raw() as usize;
    // SAFETY: a live interface pointer; the AddRef is given back at once.
    unsafe {
        let pp = p as *mut c_void;
        let u = IUnknown::from_raw_borrowed(&pp).expect("non-null");
        (Interface::vtable(u).AddRef)(pp);
        release(p)
    }
}

fn ctx1(c: &ID3D11DeviceContext) -> ID3D11DeviceContext1 {
    c.cast().expect("ID3D11DeviceContext1")
}

fn state(dev: &ID3D11Device, iface: &GUID) -> ID3DDeviceContextState {
    let d1: ID3D11Device1 = dev.cast().expect("ID3D11Device1");
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0];
    let mut chosen = D3D_FEATURE_LEVEL(0);
    let mut s = None;
    // SAFETY: plain COM call.
    unsafe {
        d1.CreateDeviceContextState(
            0,
            &levels,
            D3D11_SDK_VERSION,
            iface,
            Some(&mut chosen),
            Some(&mut s),
        )
    }
    .expect("CreateDeviceContextState");
    assert_ne!(chosen.0, 0);
    s.expect("state object")
}

fn swap(
    c: &ID3D11DeviceContext1,
    s: Option<&ID3DDeviceContextState>,
) -> Option<ID3DDeviceContextState> {
    let mut prev = None;
    // SAFETY: plain COM call.
    unsafe { c.SwapDeviceContextState(s, Some(&mut prev)) };
    prev
}

fn srv(dev: &ID3D11Device) -> ID3D11ShaderResourceView {
    let d = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let (mut t, mut v) = (None, None);
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateTexture2D(&d, None, Some(&mut t)).unwrap();
        dev.CreateShaderResourceView(t.as_ref().unwrap(), None, Some(&mut v))
            .unwrap();
    }
    v.unwrap()
}

fn rtv_of(dev: &ID3D11Device) -> ID3D11RenderTargetView {
    let v = srv(dev);
    let mut r = None;
    // SAFETY: plain COM calls.
    unsafe {
        let res = v.GetResource().unwrap();
        dev.CreateRenderTargetView(&res, None, Some(&mut r))
            .unwrap();
    }
    r.unwrap()
}

fn cbuf(dev: &ID3D11Device) -> ID3D11Buffer {
    let d = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&d, None, Some(&mut b)) }.unwrap();
    b.unwrap()
}

fn sampler(dev: &ID3D11Device, filter: D3D11_FILTER) -> ID3D11SamplerState {
    let d = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut s = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateSamplerState(&d, Some(&mut s)) }.unwrap();
    s.unwrap()
}

fn ps_srvs(c: &ID3D11DeviceContext1, n: usize) -> Vec<Option<ID3D11ShaderResourceView>> {
    let mut out = vec![None; n];
    // SAFETY: plain COM call.
    unsafe { c.PSGetShaderResources(0, Some(&mut out)) };
    out
}

fn same<I: Interface>(a: &Option<I>, b: &Option<I>) -> bool {
    a.as_ref().map(|x| x.as_raw()) == b.as_ref().map(|x| x.as_raw())
}

#[test]
fn swap_moves_the_state_and_get_answers_the_active_one() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c = ctx1(&c);
    let a = srv(&dev);
    let b = srv(&dev);
    let rt = rtv_of(&dev);
    let vp = D3D11_VIEWPORT {
        Width: 4.0,
        Height: 4.0,
        MaxDepth: 1.0,
        ..Default::default()
    };
    // SAFETY: plain COM calls.
    unsafe {
        c.PSSetShaderResources(3, Some(&[Some(a.clone())]));
        c.VSSetShaderResources(127, Some(&[Some(b.clone())]));
        c.OMSetRenderTargets(Some(&[Some(rt.clone())]), None);
        c.RSSetViewports(Some(&[vp]));
        c.OMSetBlendState(None, Some(&[0.5, 0.25, 0.0, 1.0]), 0xff);
    }
    let d2d = state(&dev, &ID3D11Device1::IID);
    let app = swap(&c, Some(&d2d)).expect("the default state object");
    // a fresh object: the cleared state
    assert!(ps_srvs(&c, 4).iter().all(Option::is_none));
    let mut n = 1;
    // SAFETY: plain COM calls.
    unsafe { c.RSGetViewports(&mut n, None) };
    assert_eq!(n, 0, "no viewports in the cleared state");
    let mut rts = [None];
    // SAFETY: plain COM call.
    unsafe { c.OMGetRenderTargets(Some(&mut rts), None) };
    assert!(rts[0].is_none());
    // d2d's own state
    let d = srv(&dev);
    // SAFETY: plain COM call.
    unsafe { c.PSSetShaderResources(0, Some(&[Some(d.clone())])) };
    let back = swap(&c, Some(&app)).expect("d2d's object");
    assert_eq!(back.as_raw(), d2d.as_raw());
    let got = ps_srvs(&c, 4);
    assert!(got[0].is_none() && got[3].as_ref().map(|v| v.as_raw()) == Some(a.as_raw()));
    let mut vs = [None];
    // SAFETY: plain COM calls.
    unsafe {
        c.VSGetShaderResources(127, Some(&mut vs));
        c.OMGetRenderTargets(Some(&mut rts), None);
    }
    assert!(same(&vs[0], &Some(b.clone())));
    assert!(same(&rts[0], &Some(rt.clone())));
    let mut n = 1;
    let mut got_vp = [D3D11_VIEWPORT::default()];
    let (mut factor, mut mask) = ([0f32; 4], 0u32);
    // SAFETY: plain COM calls.
    unsafe {
        c.RSGetViewports(&mut n, Some(got_vp.as_mut_ptr()));
        c.OMGetBlendState(None, Some(&mut factor), Some(&mut mask));
    }
    assert_eq!((n, got_vp[0].Width), (1, 4.0));
    assert_eq!((factor, mask), ([0.5, 0.25, 0.0, 1.0], 0xff));
    // and d2d's state comes back as it left it
    let _ = swap(&c, Some(&d2d));
    let got = ps_srvs(&c, 1);
    assert!(same(&got[0], &Some(d.clone())));
    let _ = swap(&c, Some(&app));
}

#[test]
fn null_same_and_foreign_state_objects() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c = ctx1(&c);
    let a = srv(&dev);
    // SAFETY: plain COM call.
    unsafe { c.PSSetShaderResources(0, Some(&[Some(a.clone())])) };
    // null: no effect, no previous state
    assert!(swap(&c, None).is_none());
    assert!(same(&ps_srvs(&c, 1)[0], &Some(a.clone())));
    let s = state(&dev, &ID3D11Device1::IID);
    let app = swap(&c, Some(&s)).unwrap();
    // the active object again: nothing changes, it is the previous one
    // SAFETY: plain COM call.
    unsafe { c.PSSetShaderResources(1, Some(&[Some(a.clone())])) };
    let p = swap(&c, Some(&s)).unwrap();
    assert_eq!(p.as_raw(), s.as_raw());
    assert!(same(&ps_srvs(&c, 2)[1], &Some(a.clone())));
    // another device's object: no effect
    let (dev2, _c2) = device();
    let foreign = state(&dev2, &ID3D11Device1::IID);
    assert!(swap(&c, Some(&foreign)).is_none());
    assert!(same(&ps_srvs(&c, 2)[1], &Some(a.clone())));
    let back = swap(&c, Some(&app)).unwrap();
    assert_eq!(back.as_raw(), s.as_raw());
    assert!(same(&ps_srvs(&c, 1)[0], &Some(a)));
    // without ppPreviousState
    // SAFETY: plain COM call.
    unsafe { c.SwapDeviceContextState(&s, None) };
    assert!(ps_srvs(&c, 2)[1].is_some());
    let _ = swap(&c, Some(&app));
}

#[test]
fn swaps_leave_app_visible_counts_alone_and_a_parked_state_keeps_its_objects() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c = ctx1(&c);
    let a = srv(&dev);
    let cb = cbuf(&dev);
    let before = (count(&a), count(&cb));
    // SAFETY: plain COM calls.
    unsafe {
        c.PSSetShaderResources(0, Some(&[Some(a.clone())]));
        c.VSSetConstantBuffers(2, Some(&[Some(cb.clone())]));
    }
    assert_eq!(
        (count(&a), count(&cb)),
        before,
        "binding is not the app's reference"
    );
    let s = state(&dev, &ID3D11Device1::IID);
    let s_count = count(&s);
    for _ in 0..1000 {
        let app = swap(&c, Some(&s));
        assert_eq!(
            (count(&a), count(&cb)),
            before,
            "parked in the app state object"
        );
        let back = swap(&c, app.as_ref());
        assert_eq!(back.as_ref().map(|b| b.as_raw()), Some(s.as_raw()));
        drop(back);
        assert_eq!((count(&a), count(&cb)), before);
    }
    assert_eq!(count(&s), s_count, "no state object reference leaked");
    // park the app state, drop the app's own SRV reference: the parked state keeps the view
    let app = swap(&c, Some(&s)).unwrap();
    drop(a);
    let back = swap(&c, Some(&app)).unwrap();
    let got = ps_srvs(&c, 1);
    let v = got[0]
        .clone()
        .expect("the parked state kept the view alive");
    // SAFETY: plain COM call (the view is live).
    let _ = unsafe { v.GetResource() }.unwrap();
    drop((got, v, back));
    // the default state object can be released while parked: its references go with it
    let app = swap(&c, Some(&s)).unwrap();
    drop(app);
    let cnt = count(&cb);
    assert_eq!(cnt, before.1, "the object's own count is unchanged");
}

/// Wine d2d's pattern: Swap(own, &prev) .. Swap(prev, NULL); Release(prev). The implicit
/// initial state object is then active and only the context keeps it: its device reference
/// is not the app's, so the app's last device Release reports 0 and frees the device, the
/// context, both state objects and every object bound in either state.
#[test]
fn the_d2d_swap_pattern_then_the_last_device_release_frees_everything() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dev, c) = device();
        let c1 = ctx1(&c);
        let a = srv(&dev);
        let cb = cbuf(&dev);
        // SAFETY: plain COM calls.
        unsafe {
            c1.PSSetShaderResources(0, Some(&[Some(a.clone())]));
        }
        let d2d = state(&dev, &ID3D11Device1::IID);
        let prev = swap(&c1, Some(&d2d)).expect("the initial state");
        // SAFETY: plain COM calls.
        unsafe {
            c1.VSSetConstantBuffers(0, Some(&[Some(cb.clone())]));
            c1.SwapDeviceContextState(&prev, None);
        }
        assert_eq!(
            count(&prev),
            1,
            "the active object's context reference is hidden"
        );
        // SAFETY: the app's references, given back through the hooked slots.
        unsafe {
            assert_eq!(
                release(prev.into_raw() as usize),
                0,
                "only the context keeps it"
            );
            assert_eq!(
                release(a.into_raw() as usize),
                0,
                "bound: the context keeps it"
            );
            assert_eq!(
                release(cb.into_raw() as usize),
                0,
                "parked: the d2d state keeps it"
            );
            assert_eq!(release(d2d.into_raw() as usize), 0, "the d2d state object");
        }
        drop((c1, c));
        // SAFETY: the app's last device reference.
        let left = unsafe { release(dev.into_raw() as usize) };
        assert_eq!(left, 0, "the last device release");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The other order: the app releases the device and context while it still holds the
/// active state object (a device child holding the device), then the state object. Its
/// last app Release decides the device again (the nudge) and frees everything.
#[test]
fn releasing_the_active_state_object_after_the_device_frees_the_device() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dev, c) = device();
        let c1 = ctx1(&c);
        let a = srv(&dev);
        let s = state(&dev, &ID3D11Device1::IID);
        let initial = swap(&c1, Some(&s)).expect("the initial state");
        // SAFETY: plain COM call.
        unsafe { c1.PSSetShaderResources(0, Some(&[Some(a.clone())])) };
        drop((initial, a, c1, c));
        // SAFETY: the app's device reference; the active state object it holds keeps it.
        let left = unsafe { release(dev.into_raw() as usize) };
        assert_eq!(left, 1, "the app's state object holds the device");
        assert_eq!(LIVE_DEVICES.load(Ordering::SeqCst), live + 1);
        // SAFETY: the app's last reference of the active state object.
        assert_eq!(unsafe { release(s.into_raw() as usize) }, 0);
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// ExecuteCommandList(restore TRUE) parks the context's state by exchange: the list runs
/// from the cleared state, the context's own bindings come back, and what the list left
/// bound is given back (app-visible counts as before, the list's objects not kept).
/// restore FALSE leaves the cleared state.
#[test]
fn execute_command_list_restores_by_exchange() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let a = srv(&dev);
    let b = srv(&dev);
    let cb = cbuf(&dev);
    // SAFETY: plain COM calls.
    let def = unsafe {
        let mut d = None;
        dev.CreateDeferredContext(0, Some(&mut d)).unwrap();
        d.unwrap()
    };
    // SAFETY: plain COM calls.
    let list = unsafe {
        def.PSSetShaderResources(0, Some(&[Some(b.clone())]));
        def.VSSetConstantBuffers(1, Some(&[Some(cb.clone())]));
        let mut l = None;
        def.FinishCommandList(false, Some(&mut l)).unwrap();
        l.expect("command list")
    };
    let before = (count(&a), count(&b), count(&cb));
    let c1 = ctx1(&c);
    // SAFETY: plain COM call.
    unsafe { c.PSSetShaderResources(0, Some(&[Some(a.clone())])) };
    for _ in 0..100 {
        // SAFETY: plain COM call.
        unsafe { c.ExecuteCommandList(&list, true) };
        assert!(
            same(&ps_srvs(&c1, 1)[0], &Some(a.clone())),
            "own state restored"
        );
        let mut cbs = [None];
        // SAFETY: plain COM call.
        unsafe { c.VSGetConstantBuffers(1, Some(&mut cbs)) };
        assert!(cbs[0].is_none(), "the list's binding is not kept");
        assert_eq!(
            (count(&a), count(&b), count(&cb)),
            before,
            "no reference leaked"
        );
    }
    // the list ran from the cleared state: what it left is the context's without restore
    // SAFETY: plain COM call.
    unsafe { c.ExecuteCommandList(&list, false) };
    assert!(
        ps_srvs(&c1, 1)[0].is_none(),
        "restore FALSE: the cleared state"
    );
    assert_eq!((count(&a), count(&b), count(&cb)), before);
    drop((list, def, c1));
}

/// RSGetViewports/RSGetScissorRects with an array: `*count` becomes the number of bound
/// entries written (Wine's test_device_context_state: 0 on a fresh state), the rest zeroed.
#[test]
fn viewport_and_scissor_getters_report_the_bound_count() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c1 = ctx1(&c);
    let s = state(&dev, &ID3D11Device1::IID);
    let vp = D3D11_VIEWPORT {
        Width: 4.0,
        Height: 4.0,
        MaxDepth: 1.0,
        ..Default::default()
    };
    // SAFETY: plain COM call.
    unsafe { c.RSSetViewports(Some(&[vp])) };
    let prev = swap(&c1, Some(&s)).unwrap();
    let mut n = 2u32;
    let mut vps = [D3D11_VIEWPORT {
        Width: 9.0,
        ..Default::default()
    }; 2];
    let mut rects = [RECT {
        left: 9,
        ..Default::default()
    }; 2];
    // SAFETY: plain COM calls with 2-entry arrays.
    unsafe { c.RSGetViewports(&mut n, Some(vps.as_mut_ptr())) };
    assert_eq!(
        (n, vps[0].Width, vps[1].Width),
        (0, 0.0, 0.0),
        "fresh state: none bound"
    );
    n = 2;
    // SAFETY: as above.
    unsafe { c.RSGetScissorRects(&mut n, Some(rects.as_mut_ptr())) };
    assert_eq!((n, rects[0].left), (0, 0));
    let _ = swap(&c1, Some(&prev));
    n = 2;
    // SAFETY: as above.
    unsafe { c.RSGetViewports(&mut n, Some(vps.as_mut_ptr())) };
    assert_eq!(
        (n, vps[0].Width, vps[1].Width),
        (1, 4.0, 0.0),
        "one bound, the rest zeroed"
    );
}

#[test]
fn a_d3d10_state_object_marks_the_device() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c = ctx1(&c);
    let s = state(
        &dev,
        &windows::Win32::Graphics::Direct3D10::ID3D10Device::IID,
    );
    let prev = swap(&c, Some(&s)).unwrap();
    assert!(dev.cast::<ID3D10Device1>().is_ok());
    let _ = swap(&c, Some(&prev));
}

/// Direct2D's pattern: swap its state in, draw, swap the app's back, with the app's state
/// having every shader-resource slot of every stage bound. Prints ns per swap.
#[test]
fn swap_bench_128_srvs_bound() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let c = ctx1(&c);
    let views: Vec<_> = (0..8).map(|_| srv(&dev)).collect();
    let all: Vec<Option<ID3D11ShaderResourceView>> =
        (0..128).map(|i| Some(views[i % 8].clone())).collect();
    let cbs: Vec<Option<ID3D11Buffer>> = (0..14).map(|_| Some(cbuf(&dev))).collect();
    let sams: Vec<Option<ID3D11SamplerState>> = (0..16)
        .map(|i| {
            Some(sampler(
                &dev,
                if i % 2 == 0 {
                    D3D11_FILTER_MIN_MAG_MIP_LINEAR
                } else {
                    D3D11_FILTER_MIN_MAG_MIP_POINT
                },
            ))
        })
        .collect();
    let rt = rtv_of(&dev);
    // SAFETY: plain COM calls.
    unsafe {
        c.VSSetShaderResources(0, Some(&all));
        c.HSSetShaderResources(0, Some(&all));
        c.DSSetShaderResources(0, Some(&all));
        c.GSSetShaderResources(0, Some(&all));
        c.PSSetShaderResources(0, Some(&all));
        c.CSSetShaderResources(0, Some(&all));
        c.VSSetConstantBuffers(0, Some(&cbs));
        c.PSSetConstantBuffers(0, Some(&cbs));
        c.VSSetSamplers(0, Some(&sams));
        c.PSSetSamplers(0, Some(&sams));
        c.OMSetRenderTargets(Some(&[Some(rt.clone())]), None);
    }
    let d2d = state(&dev, &ID3D11Device1::IID);
    let app = swap(&c, Some(&d2d)).unwrap();
    // SAFETY: plain COM calls (d2d's few bindings).
    unsafe {
        c.PSSetShaderResources(0, Some(&all[..2]));
        c.PSSetSamplers(0, Some(&sams[..1]));
        c.OMSetRenderTargets(Some(&[Some(rt.clone())]), None);
    }
    let _ = swap(&c, Some(&app));
    let n = 2000u32;
    let t = std::time::Instant::now();
    for _ in 0..n {
        let a = swap(&c, Some(&d2d));
        let _ = swap(&c, a.as_ref());
    }
    let ns = t.elapsed().as_nanos() as f64 / f64::from(2 * n);
    println!(
        "swapstate bench: {ns:.0} ns/swap (6 stages x 128 SRVs, 2 x 14 CBs, 2 x 16 samplers bound)"
    );
    // the state survived the round trips
    assert_eq!(ps_srvs(&c, 128).iter().filter(|v| v.is_some()).count(), 128);
}

/// The app's device reference count as a device Release reports it (an AddRef of ours, given
/// back through the hooked Release).
fn dev_visible(dev: &ID3D11Device) -> u32 {
    let p = dev.as_raw() as usize;
    // SAFETY: a live device; the AddRef is given back at once through the hooked slot.
    unsafe {
        let pp = p as *mut c_void;
        let u = IUnknown::from_raw_borrowed(&pp).expect("non-null");
        (Interface::vtable(u).AddRef)(pp);
        release(p)
    }
}

/// A device Release while ExecuteCommandList(restore) runs a list on another thread: an
/// object only the context's parked state keeps (bound, then released by the app) still
/// hides its device reference (the parked state is the context's, `Context::restoring`),
/// so the app-visible count is the same inside the list as outside it.
#[test]
fn device_release_during_a_restore_list_hides_the_parked_states_objects() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let a = srv(&dev);
    let b = srv(&dev);
    // SAFETY: plain COM calls.
    let def = unsafe {
        let mut d = None;
        dev.CreateDeferredContext(0, Some(&mut d)).unwrap();
        d.unwrap()
    };
    // a long list: the other thread's releases land inside it
    // SAFETY: plain COM calls.
    let list = unsafe {
        for i in 0..2000u32 {
            let v = if i % 2 == 0 { Some(b.clone()) } else { None };
            def.PSSetShaderResources(i % 128, Some(&[v]));
        }
        let mut l = None;
        def.FinishCommandList(false, Some(&mut l)).unwrap();
        l.expect("command list")
    };
    // SAFETY: plain COM call.
    unsafe { c.PSSetShaderResources(0, Some(&[Some(a.clone())])) };
    // the app lets `a` go: only the context keeps it
    // SAFETY: the app's reference, through the hooked slot.
    assert_eq!(unsafe { release(a.into_raw() as usize) }, 0);
    let want = dev_visible(&dev);
    let stop = Arc::new(AtomicBool::new(false));
    let checks = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let checker = {
        let (dev, stop, checks) = (dev.clone(), stop.clone(), checks.clone());
        std::thread::spawn(move || {
            let (mut n, mut bad) = (0u32, Vec::new());
            while !stop.load(Ordering::SeqCst) {
                // the clone this thread holds is one more app reference
                let v = dev_visible(&dev);
                if v != want + 1 && bad.len() < 8 {
                    bad.push(v);
                }
                n += 1;
                checks.store(n, Ordering::SeqCst);
                // paced: each check is a device Release decision under the context lock
                // (hundreds of microseconds under Wine), and back to back they starve the
                // lists' calls of that lock (the unfair lock re-taken before the woken
                // waiter runs): the test hung in about 1 run of 3
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            (n, bad)
        })
    };
    // at least 50 lists, and on until the checker has checked during them: on a loaded host the
    // 50 lists can finish before the checker thread is first scheduled
    let mut lists = 0u32;
    while lists < 50 || (checks.load(Ordering::SeqCst) < 2 && lists < 50_000) {
        // SAFETY: plain COM call.
        unsafe { c.ExecuteCommandList(&list, true) };
        lists += 1;
    }
    stop.store(true, Ordering::SeqCst);
    let (n, bad) = checker.join().expect("no panic");
    assert!(n > 0, "the checker ran ({lists} lists)");
    assert_eq!(
        bad,
        Vec::<u32>::new(),
        "device counts reported inside the lists ({n} checks)"
    );
    assert_eq!(dev_visible(&dev), want, "after the lists");
    drop((list, def, b, c));
}

/// Fairness, unpaced: a thread churning device AddRef/Release with no
/// pause (middleware calling GetDevice and Release every frame) does not starve the thread
/// making context calls: a device release decision never takes the context's recorder lock
/// (`refs::kept_of_device`), so 20000 context calls beside the churn take about as long as
/// without them (about 1000 times as long, 35 s, when every decision took it). Each
/// round times the calls alone, then beside a churn thread that has started; the median
/// round stays under 20 times its baseline, so a loaded host (which slows both) or one
/// descheduled round does not fail it (a fixed 20 s bound did, FLK1). The churn thread skips
/// the tests' cross-check walk (`NO_CROSS_CHECK`), which holds the recorder lock.
#[test]
fn device_ref_churn_does_not_starve_the_context() {
    const CALLS: u32 = 20_000;
    const BOUND: u32 = 20;
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let held: Vec<_> = (0..8).map(|_| srv(&dev)).collect();
    let a = srv(&dev);
    // the context calls, given up once they take longer than `limit` (the round failed)
    let calls = |limit: Option<std::time::Duration>| {
        let t = std::time::Instant::now();
        for i in 0..CALLS {
            if let Some(l) = limit
                && i % 256 == 0
                && t.elapsed() > l
            {
                return (i, t.elapsed());
            }
            let v = if i % 2 == 0 { Some(a.clone()) } else { None };
            // SAFETY: plain COM call.
            unsafe { c.PSSetShaderResources(i % 128, Some(&[v])) };
        }
        (CALLS, t.elapsed())
    };
    let mut ratios = Vec::new();
    for round in 0..5 {
        let (_, base) = calls(None);
        let stop = Arc::new(AtomicBool::new(false));
        let n = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let churn = {
            let (dev, stop, n) = (dev.clone(), stop.clone(), n.clone());
            std::thread::spawn(move || {
                super::NO_CROSS_CHECK.with(|c| c.set(true));
                while !stop.load(Ordering::SeqCst) {
                    let _ = dev_visible(&dev);
                    n.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        while n.load(Ordering::Relaxed) == 0 && !churn.is_finished() {
            std::thread::yield_now();
        }
        let (done, took) = calls(Some(base * BOUND));
        stop.store(true, Ordering::SeqCst);
        churn.join().expect("no panic");
        let n = n.load(Ordering::Relaxed);
        println!(
            "churn fairness round {round}: {done} context calls in {took:?} beside {n} device \
             AddRef+Release ({base:?} alone)"
        );
        ratios.push(
            took.as_secs_f64() / base.as_secs_f64() * f64::from(CALLS) / f64::from(done.max(1)),
        );
    }
    ratios.sort_by(f64::total_cmp);
    assert!(
        ratios[2] < f64::from(BOUND),
        "the context calls beside the churn took {:.1} times as long as alone (median of {ratios:?})",
        ratios[2]
    );
    drop((held, a, c));
}

/// An object only the context keeps that the app takes back through a getter is the app's
/// again (its device reference visible), and hidden again once the app lets it go: the
/// candidate set (`refs::ORPHANS`) is a superset, the counts decide. Then the reverse
/// orders of the last releases free the device every time.
#[test]
fn an_object_taken_back_through_a_getter_counts_as_the_apps_again() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for device_first in [false, true] {
        let (dev, c) = device();
        let c1 = ctx1(&c);
        let cb = cbuf(&dev);
        // SAFETY: plain COM call.
        unsafe { c.VSSetConstantBuffers(2, Some(&[Some(cb.clone())])) };
        let with_cb = dev_visible(&dev);
        // SAFETY: the app's reference, through the hooked slot.
        let left = unsafe { release(cb.into_raw() as usize) };
        assert_eq!(left, 0, "bound: the context keeps it");
        let hidden = dev_visible(&dev);
        assert_eq!(hidden + 1, with_cb, "its device reference hidden");
        let mut got = [None];
        // SAFETY: plain COM call.
        unsafe { c.VSGetConstantBuffers(2, Some(&mut got)) };
        let back = got[0].take().expect("bound");
        assert_eq!(dev_visible(&dev), with_cb, "the app's again");
        drop(back);
        assert_eq!(dev_visible(&dev), hidden, "hidden again");
        drop(c1);
        if device_first {
            // the app's last references: the device, then the context
            let cp = c.into_raw() as usize;
            // SAFETY: the app's last device reference (the app still holds the context).
            let left = unsafe { release(dev.into_raw() as usize) };
            assert_eq!(left, 1, "the context's");
            // SAFETY: the app's last context reference.
            assert_eq!(unsafe { release(cp) }, 0);
        } else {
            drop(c);
            // SAFETY: the app's last device reference.
            assert_eq!(unsafe { release(dev.into_raw() as usize) }, 0);
        }
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// Stress: one thread binds, unbinds, releases bound objects and takes them back through
/// getters on the immediate context while others create and free device children (each
/// free a device Release decision, `hidden_refs`, whose candidate answer the test build
/// checks against the walk over every slot) and read the device count. Every device is
/// freed by its last Release.
#[test]
fn hidden_refs_stress_bind_release_and_take_back() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for round in 0..3u64 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dev, c) = device();
        let stop = Arc::new(AtomicBool::new(false));
        let others: Vec<_> = (0..3)
            .map(|t| {
                let (dev, stop) = (dev.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut i = 0u32;
                    while !stop.load(Ordering::SeqCst) {
                        if (i + t).is_multiple_of(3) {
                            let _ = dev_visible(&dev);
                        } else {
                            drop(cbuf(&dev));
                        }
                        i += 1;
                        // paced, so the binding thread gets the context lock (see
                        // device_release_during_a_restore_list_hides_the_parked_states_objects)
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                })
            })
            .collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ round;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n) as u32
        };
        let pool: Vec<ID3D11ShaderResourceView> = (0..8).map(|_| srv(&dev)).collect();
        let mut taken: Vec<ID3D11ShaderResourceView> = Vec::new();
        for _ in 0..3000 {
            let slot = next(128);
            // SAFETY: plain COM calls on the immediate context (this thread only).
            unsafe {
                match next(6) {
                    0 | 1 => {
                        let v = pool[next(8) as usize].clone();
                        c.PSSetShaderResources(slot, Some(&[Some(v)]));
                    }
                    2 => c.PSSetShaderResources(slot, Some(&[None])),
                    3 => {
                        // a fresh view bound and let go: only the context keeps it
                        let v = srv(&dev);
                        c.VSSetShaderResources(slot, Some(&[Some(v)]));
                    }
                    4 => {
                        let mut got = [None];
                        c.VSGetShaderResources(slot, Some(&mut got));
                        if let Some(v) = got[0].take()
                            && taken.len() < 16
                        {
                            taken.push(v);
                        }
                    }
                    _ => {
                        if !taken.is_empty() {
                            drop(taken.swap_remove(next(taken.len() as u64) as usize));
                        }
                    }
                }
            }
        }
        stop.store(true, Ordering::SeqCst);
        for t in others {
            t.join().expect("no panic");
        }
        drop((taken, pool, c));
        // SAFETY: the app's last device reference.
        let left = unsafe { release(dev.into_raw() as usize) };
        assert_eq!(left, 0, "round {round}");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The cost of a device Release decision (`hidden_refs`) with every shader-resource slot
/// of every stage bound: the Release a device child's free makes. Prints ns per Release.
#[test]
fn device_release_bench_6x128_srvs_bound() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, c) = device();
    let views: Vec<_> = (0..8).map(|_| srv(&dev)).collect();
    let all: Vec<Option<ID3D11ShaderResourceView>> =
        (0..128).map(|i| Some(views[i % 8].clone())).collect();
    // SAFETY: plain COM calls.
    unsafe {
        c.VSSetShaderResources(0, Some(&all));
        c.HSSetShaderResources(0, Some(&all));
        c.DSSetShaderResources(0, Some(&all));
        c.GSSetShaderResources(0, Some(&all));
        c.PSSetShaderResources(0, Some(&all));
        c.CSSetShaderResources(0, Some(&all));
    }
    drop((all, views));
    let n = 20000u32;
    let t = std::time::Instant::now();
    for _ in 0..n {
        let _ = dev_visible(&dev);
    }
    let ns = t.elapsed().as_nanos() as f64 / f64::from(n);
    println!(
        "hidden_refs bench: {ns:.0} ns per device AddRef+Release (6 x 128 SRVs bound, 8 views only the context keeps)"
    );
    drop(c);
}
