//! SwapDeviceContextState under Wine (scripts/d3d-wine-tests.py): Direct2D swaps its own
//! state object in and out around every BeginDraw/EndDraw (Office's UI), so
//! the swap must restore exactly what was bound and stay cheap.

use super::release_tests::device;
use super::*;

fn sampler(d: &ID3D11Device, filter: D3D11_FILTER) -> ID3D11SamplerState {
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MaxLOD: f32::MAX,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        ..Default::default()
    };
    let mut s = None;
    // SAFETY: valid description and out pointer.
    unsafe { d.CreateSamplerState(&desc, Some(&mut s)) }.expect("sampler");
    s.expect("sampler")
}

fn state(d1: &ID3D11Device1) -> ID3DDeviceContextState {
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let mut st = None;
    // SAFETY: one feature level, out pointer for the state object.
    unsafe {
        d1.CreateDeviceContextState(
            0,
            &levels,
            D3D11_SDK_VERSION,
            &ID3D11Device1::IID,
            None,
            Some(&mut st),
        )
    }
    .expect("CreateDeviceContextState");
    st.expect("state")
}

fn ps_sampler(c: &ID3D11DeviceContext, slot: u32) -> Option<ID3D11SamplerState> {
    let mut v = [None];
    // SAFETY: one slot.
    unsafe { c.PSGetSamplers(slot, Some(&mut v)) };
    v[0].take()
}

#[test]
fn swap_restores_bound_state_and_clears_a_new_one() {
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let d1: ID3D11Device1 = d.cast().expect("ID3D11Device1");
    let c1: ID3D11DeviceContext1 = c.cast().expect("ID3D11DeviceContext1");
    let a = sampler(&d, D3D11_FILTER_MIN_MAG_MIP_POINT);
    let b = sampler(&d, D3D11_FILTER_MIN_MAG_MIP_LINEAR);
    let vp = D3D11_VIEWPORT {
        TopLeftX: 1.0,
        TopLeftY: 2.0,
        Width: 300.0,
        Height: 200.0,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    // SAFETY: live context and objects of its device.
    unsafe {
        c.PSSetSamplers(5, Some(&[Some(a.clone())]));
        c.VSSetSamplers(0, Some(&[Some(b.clone())]));
        c.RSSetViewports(Some(&[vp]));
        c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    }
    let s1 = state(&d1);
    let mut prev = None;
    // SAFETY: a state object of this device.
    unsafe { c1.SwapDeviceContextState(&s1, Some(&mut prev)) };
    let prev = prev.expect("the context's own state object");
    // a new state object is the cleared state
    assert!(ps_sampler(&c, 5).is_none());
    let mut n = 0;
    // SAFETY: count query.
    unsafe { c.RSGetViewports(&mut n, None) };
    assert_eq!(n, 0);
    // SAFETY: as above.
    unsafe {
        assert_eq!(
            c.IAGetPrimitiveTopology(),
            D3D11_PRIMITIVE_TOPOLOGY_UNDEFINED
        );
        c.PSSetSamplers(0, Some(&[Some(b.clone())]));
    }
    // back: the first state again, slot by slot
    let mut back = None;
    // SAFETY: as above.
    unsafe { c1.SwapDeviceContextState(&prev, Some(&mut back)) };
    assert_eq!(back.as_ref().map(|s| s.as_raw()), Some(s1.as_raw()));
    assert_eq!(ps_sampler(&c, 5).map(|s| s.as_raw()), Some(a.as_raw()));
    assert!(ps_sampler(&c, 0).is_none());
    let mut vs = [None];
    let mut vps = [D3D11_VIEWPORT::default(); 2];
    let mut n = 0;
    // SAFETY: as above (the count first: with an array, the count is its size and is kept).
    unsafe {
        c.VSGetSamplers(0, Some(&mut vs));
        c.RSGetViewports(&mut n, None);
        let mut cap = 2;
        c.RSGetViewports(&mut cap, Some(vps.as_mut_ptr()));
        assert_eq!(
            c.IAGetPrimitiveTopology(),
            D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP
        );
    }
    assert_eq!(vs[0].as_ref().map(|s| s.as_raw()), Some(b.as_raw()));
    assert_eq!(n, 1);
    assert_eq!((vps[0].Width, vps[0].TopLeftY), (300.0, 2.0));
    // and s1 kept what was set while it was active
    // SAFETY: as above.
    unsafe { c1.SwapDeviceContextState(&s1, None) };
    assert_eq!(ps_sampler(&c, 0).map(|s| s.as_raw()), Some(b.as_raw()));
    assert!(ps_sampler(&c, 5).is_none());
}

/// Cost of one swap pair (D2D's BeginDraw + EndDraw) with a typical D2D binding set;
/// printed for the record, bounded loosely so a pathological regression fails.
#[test]
fn swap_pair_is_cheap() {
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let d1: ID3D11Device1 = d.cast().expect("ID3D11Device1");
    let c1: ID3D11DeviceContext1 = c.cast().expect("ID3D11DeviceContext1");
    let a = sampler(&d, D3D11_FILTER_MIN_MAG_MIP_POINT);
    // SAFETY: live context.
    unsafe { c.PSSetSamplers(0, Some(&[Some(a.clone())])) };
    let s1 = state(&d1);
    let mut own = None;
    // SAFETY: a state object of this device.
    unsafe { c1.SwapDeviceContextState(&s1, Some(&mut own)) };
    let own = own.expect("own");
    // SAFETY: as above.
    unsafe { c.PSSetSamplers(0, Some(&[Some(a.clone())])) };
    const N: u32 = 2000;
    let t = std::time::Instant::now();
    for _ in 0..N {
        // SAFETY: as above.
        unsafe {
            c1.SwapDeviceContextState(&own, None);
            c1.SwapDeviceContextState(&s1, None);
        }
    }
    let us = t.elapsed().as_secs_f64() * 1e6 / f64::from(N);
    println!("swap pair: {us:.1} us");
    assert_eq!(ps_sampler(&c, 0).map(|s| s.as_raw()), Some(a.as_raw()));
    assert!(us < 2000.0, "swap pair {us} us");
}
