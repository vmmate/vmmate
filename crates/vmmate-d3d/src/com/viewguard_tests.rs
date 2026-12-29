//! The view guard (`viewguard`, `VMMATE_D3D_VIEW_GUARD`): render-target views that are no
//! COM object are left unbound instead of faulting in the cast. Windows target; run under
//! Wine with scripts/d3d-wine-tests.py `com::viewguard_tests`, under the gpu-tests lock.

use super::release_tests::device;
use super::*;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

/// A zeroed, committed 64 KiB-aligned region: what d2d1's bitmap `rtv` held in Paint.NET's
/// crashes (0x00800000, 0x01000000, 0x02000000: mapped, first word 0).
struct ZeroPage(usize);

impl ZeroPage {
    fn new() -> ZeroPage {
        // SAFETY: a fresh allocation, released on drop.
        let p = unsafe { VirtualAlloc(None, 0x1_0000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        assert!(!p.is_null(), "VirtualAlloc");
        assert!((p as usize).is_multiple_of(0x1_0000));
        ZeroPage(p as usize)
    }
}

impl Drop for ZeroPage {
    fn drop(&mut self) {
        // SAFETY: allocated by `new`; nothing holds a view of it any more.
        let _ = unsafe { VirtualFree(self.0 as *mut c_void, 0, MEM_RELEASE) };
    }
}

/// An interface "pointer" an app hands over: the caller forgets it (never released).
fn fake<T: Interface>(p: usize) -> Option<T> {
    // SAFETY: only passed to the API under test, which must not use it as an object.
    Some(unsafe { T::from_raw(p as *mut c_void) })
}

fn rtv(dev: &ID3D11Device) -> ID3D11RenderTargetView {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 16,
        Height: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    let mut v = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
        dev.CreateRenderTargetView(&t.unwrap(), None, Some(&mut v))
            .unwrap();
    }
    v.unwrap()
}

#[test]
fn plausible_tells_objects_from_garbage() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let v = rtv(&dev);
    let p = v.as_raw() as usize;
    assert!(viewguard::plausible(0), "null is a valid (empty) slot");
    assert!(viewguard::plausible(p), "our own view");
    let zero = ZeroPage::new();
    assert!(!viewguard::plausible(zero.0), "a zeroed page");
    assert!(!viewguard::plausible(0x1234), "below 64 KiB");
    assert!(!viewguard::plausible(p + 1), "misaligned");
    let heap_zero = Box::new([0usize; 16]);
    assert!(
        !viewguard::plausible(heap_zero.as_ptr() as usize),
        "a heap block whose first word is 0"
    );
    static FOREIGN_VTABLE: [usize; 4] = [0; 4];
    let foreign = Box::new([FOREIGN_VTABLE.as_ptr() as usize, 0]);
    assert!(
        viewguard::plausible(foreign.as_ptr() as usize),
        "someone else's object with a readable vtable is passed on, as before"
    );
    assert!(
        viewguard::plausible(foreign.as_ptr() as usize),
        "and again, from the remembered vtables"
    );
    assert!(
        !viewguard::plausible(zero.0) && !viewguard::plausible(heap_zero.as_ptr() as usize),
        "a null vtable never matches an empty entry of the remembered ones"
    );
}

#[test]
fn non_object_render_targets_are_left_unbound() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let good = rtv(&dev);
    let zero = ZeroPage::new();
    let heap_zero = Box::new([0usize; 16]);
    let before = viewguard::dropped();
    let slots = [
        fake::<ID3D11RenderTargetView>(zero.0),
        Some(good.clone()),
        fake::<ID3D11RenderTargetView>(heap_zero.as_ptr() as usize),
    ];
    let d = fake::<ID3D11DepthStencilView>(zero.0);
    // SAFETY: plain COM call; the fake pointers must not be used as objects.
    unsafe { ctx.OMSetRenderTargets(Some(&slots), d.as_ref()) };
    std::mem::forget(d);
    let [a, g, b] = slots;
    std::mem::forget(a);
    std::mem::forget(b);
    drop(g);
    assert_eq!(
        viewguard::dropped() - before,
        3,
        "two RTVs and the DSV dropped"
    );
    let mut out: [Option<ID3D11RenderTargetView>; 3] = Default::default();
    let mut dsv = None;
    // SAFETY: plain COM call with three slots.
    unsafe { ctx.OMGetRenderTargets(Some(&mut out), Some(&mut dsv)) };
    assert!(out[0].is_none(), "slot 0 unbound");
    assert_eq!(
        out[1].as_ref(),
        Some(&good),
        "the real view in slot 1 stays bound"
    );
    assert!(out[2].is_none(), "slot 2 unbound");
    assert!(dsv.is_none(), "the depth view unbound");
    drop(out);
    // SAFETY: plain COM call.
    unsafe { ctx.OMSetRenderTargets(None, None) };
}

#[test]
fn a_deferred_context_leaves_non_object_render_targets_unbound() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let good = rtv(&dev);
    let zero = ZeroPage::new();
    let mut dc = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateDeferredContext(0, Some(&mut dc)) }.unwrap();
    let dc = dc.unwrap();
    let before = viewguard::dropped();
    let slots = [fake::<ID3D11RenderTargetView>(zero.0), Some(good.clone())];
    let d = fake::<ID3D11DepthStencilView>(zero.0);
    // SAFETY: plain COM calls; the fake pointers must not be used as objects.
    unsafe {
        dc.OMSetRenderTargets(Some(&slots), d.as_ref());
        dc.OMSetRenderTargetsAndUnorderedAccessViews(Some(&slots), d.as_ref(), 2, 0, None, None);
    }
    std::mem::forget(d);
    let [a, g] = slots;
    std::mem::forget(a);
    drop(g);
    assert_eq!(
        viewguard::dropped() - before,
        4,
        "the RTV and the DSV, in both calls"
    );
    let mut out: [Option<ID3D11RenderTargetView>; 2] = Default::default();
    let mut dsv = None;
    // SAFETY: plain COM calls.
    unsafe {
        dc.OMGetRenderTargets(Some(&mut out), Some(&mut dsv));
    }
    assert!(out[0].is_none(), "slot 0 unbound");
    assert_eq!(out[1].as_ref(), Some(&good), "the real view stays bound");
    assert!(dsv.is_none(), "the depth view unbound");
    drop(out);
    let mut list = None;
    // SAFETY: plain COM calls: the recorded list replays only our own copies.
    unsafe {
        dc.FinishCommandList(false, Some(&mut list)).unwrap();
        ctx.ExecuteCommandList(&list.unwrap(), false);
        ctx.OMSetRenderTargets(None, None);
    }
}

fn srv(dev: &ID3D11Device) -> ID3D11ShaderResourceView {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 16,
        Height: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    let mut v = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateTexture2D(&desc, None, Some(&mut t)).unwrap();
        dev.CreateShaderResourceView(&t.unwrap(), None, Some(&mut v))
            .unwrap();
    }
    v.unwrap()
}

#[test]
fn the_dynamic_cast_finds_no_object_behind_garbage() {
    let _devices = crate::com::test_devices::shared();
    let zero = ZeroPage::new();
    let heap_zero = Box::new([0usize; 16]);
    for p in [zero.0, heap_zero.as_ptr() as usize] {
        assert!(
            fastcast::lookup(p).is_none(),
            "a null vtable matches no table entry"
        );
        assert!(
            fastcast::any_slow(p).is_none(),
            "no QueryInterface through a null vtable"
        );
        assert!(fastcast::object::<Srv>(p).is_none(), "no view of ours");
    }
}

#[test]
fn non_object_shader_resources_are_left_unbound() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let good = srv(&dev);
    let zero = ZeroPage::new();
    let heap_zero = Box::new([0usize; 16]);
    let mut dc = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateDeferredContext(0, Some(&mut dc)) }.unwrap();
    let dc = dc.unwrap();
    let before = viewguard::dropped();
    let slots = [
        fake::<ID3D11ShaderResourceView>(zero.0),
        Some(good.clone()),
        fake::<ID3D11ShaderResourceView>(heap_zero.as_ptr() as usize),
    ];
    // SAFETY: plain COM calls; the fake pointers must not be used as objects.
    unsafe {
        ctx.PSSetShaderResources(0, Some(&slots));
        dc.PSSetShaderResources(0, Some(&slots));
    }
    let [a, g, b] = slots;
    std::mem::forget(a);
    std::mem::forget(b);
    drop(g);
    assert_eq!(
        viewguard::dropped() - before,
        3,
        "one line for the immediate bind, one per view on the deferred context"
    );
    for (what, c) in [("immediate", &ctx), ("deferred", &dc)] {
        let mut out: [Option<ID3D11ShaderResourceView>; 3] = Default::default();
        // SAFETY: plain COM call with three slots.
        unsafe { c.PSGetShaderResources(0, Some(&mut out)) };
        assert!(out[0].is_none(), "{what}: slot 0 unbound");
        assert_eq!(
            out[1].as_ref(),
            Some(&good),
            "{what}: the real view stays bound"
        );
        assert!(out[2].is_none(), "{what}: slot 2 unbound");
    }
    let mut list = None;
    // SAFETY: plain COM calls: the recorded list replays only our own copies.
    unsafe {
        dc.FinishCommandList(false, Some(&mut list)).unwrap();
        ctx.ExecuteCommandList(&list.unwrap(), false);
        ctx.PSSetShaderResources(0, Some(&[None, None, None]));
    }
}
