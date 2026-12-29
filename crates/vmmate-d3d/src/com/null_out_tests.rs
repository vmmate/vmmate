//! Null out pointers of the resources' retval methods (IDXGIResource GetSharedHandle /
//! GetUsage / GetEvictionPriority, IDXGISurface1 GetDC / GetDesc, ID3D10Texture2D/3D Map):
//! the API's error, not a fault inside windows-rs (`retval_guards`). Windows target; run under
//! Wine with scripts/d3d-wine-tests.py `com::null_out_tests`, under the gpu-tests lock.

use super::release_tests::device;
use super::*;
use std::ptr::null_mut;
use windows::Win32::Graphics::Direct3D10::{
    D3D10_MAP_READ, ID3D10Texture2D, ID3D10Texture2D_Vtbl, ID3D10Texture3D, ID3D10Texture3D_Vtbl,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIResource, IDXGIResource_Vtbl, IDXGISurface1, IDXGISurface1_Vtbl,
};

const INVALID_CALL: HRESULT = HRESULT(0x887a_0001_u32 as i32);

/// The vtable of a COM interface pointer.
fn vt<'a, V>(p: *mut c_void) -> &'a V {
    // SAFETY: a live interface pointer of the vtable type V (the callers name it).
    unsafe { &**(p as *const *const V) }
}

const SAMPLE: DXGI_SAMPLE_DESC = DXGI_SAMPLE_DESC {
    Count: 1,
    Quality: 0,
};

/// IDXGIResource's three retval getters: null is DXGI_ERROR_INVALID_CALL, a real pointer works.
fn check_resource(o: &impl Interface, what: &str) {
    let r: IDXGIResource = o.cast().expect("IDXGIResource");
    let p = r.as_raw();
    let v = vt::<IDXGIResource_Vtbl>(p);
    // SAFETY: the object's own vtable; null or valid out pointers.
    unsafe {
        assert_eq!(
            (v.GetSharedHandle)(p, null_mut()),
            INVALID_CALL,
            "{what} GetSharedHandle"
        );
        assert_eq!((v.GetUsage)(p, null_mut()), INVALID_CALL, "{what} GetUsage");
        assert_eq!(
            (v.GetEvictionPriority)(p, null_mut()),
            INVALID_CALL,
            "{what} GetEvictionPriority"
        );
        let mut u = Default::default();
        assert!((v.GetUsage)(p, &mut u).is_ok(), "{what} GetUsage non-null");
        let mut e = Default::default();
        assert!(
            (v.GetEvictionPriority)(p, &mut e).is_ok(),
            "{what} GetEvictionPriority"
        );
    }
}

#[test]
fn resource_retvals_answer_null() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let d2 = D3D11_TEXTURE2D_DESC {
        Width: 16,
        Height: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: SAMPLE,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let d1 = D3D11_TEXTURE1D_DESC {
        Width: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let d3 = D3D11_TEXTURE3D_DESC {
        Width: 8,
        Height: 8,
        Depth: 8,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let db = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        ..Default::default()
    };
    let (mut t1, mut t2, mut t3, mut b) = (None, None, None, None);
    // SAFETY: plain COM calls with out values.
    unsafe {
        dev.CreateTexture1D(&d1, None, Some(&mut t1)).unwrap();
        dev.CreateTexture2D(&d2, None, Some(&mut t2)).unwrap();
        dev.CreateTexture3D(&d3, None, Some(&mut t3)).unwrap();
        dev.CreateBuffer(&db, None, Some(&mut b)).unwrap();
    }
    let (t1, t2, t3, b) = (t1.unwrap(), t2.unwrap(), t3.unwrap(), b.unwrap());
    check_resource(&t1, "texture 1D");
    check_resource(&t2, "texture 2D");
    check_resource(&t3, "texture 3D");
    check_resource(&b, "buffer");

    let s: IDXGISurface1 = t2.cast().expect("IDXGISurface1");
    let t10: ID3D10Texture2D = t2.cast().expect("ID3D10Texture2D");
    let v10: ID3D10Texture3D = t3.cast().expect("ID3D10Texture3D");
    // SAFETY: the objects' own vtables; null out pointers are answered before any write.
    unsafe {
        let p = s.as_raw();
        let v = vt::<IDXGISurface1_Vtbl>(p);
        assert_eq!(
            (v.GetDC)(p, false.into(), null_mut()),
            INVALID_CALL,
            "GetDC"
        );
        assert_eq!(
            (v.base__.GetDesc)(p, null_mut()),
            INVALID_CALL,
            "surface GetDesc"
        );
        let mut d = Default::default();
        assert!(
            (v.base__.GetDesc)(p, &mut d).is_ok(),
            "surface GetDesc non-null"
        );

        let p = t10.as_raw();
        assert_eq!(
            (vt::<ID3D10Texture2D_Vtbl>(p).Map)(p, 0, D3D10_MAP_READ, 0, null_mut()),
            E_INVALIDARG,
            "ID3D10Texture2D Map"
        );
        let p = v10.as_raw();
        assert_eq!(
            (vt::<ID3D10Texture3D_Vtbl>(p).Map)(p, 0, D3D10_MAP_READ, 0, null_mut()),
            E_INVALIDARG,
            "ID3D10Texture3D Map"
        );
    }
}
