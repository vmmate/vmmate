//! IDXGISurface1::GetDC / ReleaseDC under Wine (scripts/d3d-wine-tests.py): GDI drawing
//! lands in the texture, one DC at a time, a texture released with its DC still out
//! destroys the DC, and the creation rules of GDI-compatible textures.

use super::release_tests::device;
use super::*;
use windows::Win32::Graphics::Gdi::{GetObjectType, HGDIOBJ, PatBlt, WHITENESS};

fn desc(w: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: w,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: gdi::MISC_GDI_COMPATIBLE,
    }
}

fn create(dev: &ID3D11Device, d: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(d, None, Some(&mut t)) }?;
    Ok(t.expect("texture"))
}

/// The texture's pixel (x, y) as BGRA bytes, through a staging copy.
fn pixel(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    t: &ID3D11Texture2D,
    x: usize,
    y: usize,
) -> [u8; 4] {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: plain COM calls on live objects; the mapping is read within its row pitch.
    unsafe {
        t.GetDesc(&mut d);
        d.Usage = D3D11_USAGE_STAGING;
        d.BindFlags = 0;
        d.MiscFlags = 0;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let s = create(dev, &d).unwrap();
        ctx.CopyResource(&s, t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let p = (m.pData as *const u8).add(y * m.RowPitch as usize + x * 4);
        let v = [*p, *p.add(1), *p.add(2), *p.add(3)];
        ctx.Unmap(&s, 0);
        v
    }
}

#[test]
fn gdi_drawing_lands_in_the_texture() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, ctx) = device();
    let t = create(&dev, &desc(16)).unwrap();
    let s: IDXGISurface1 = t.cast().unwrap();
    // SAFETY: plain GDI and COM calls; the DC is used before ReleaseDC.
    unsafe {
        let dc = s.GetDC(false).unwrap();
        PatBlt(dc, 0, 0, 4, 4, WHITENESS).unwrap();
        assert!(s.GetDC(false).is_err(), "one DC at a time");
        s.ReleaseDC(None).unwrap();
        assert!(s.ReleaseDC(None).is_err(), "no DC out");
    }
    assert_eq!(&pixel(&dev, &ctx, &t, 1, 1)[..3], &[0xff; 3], "drawn");
    assert_eq!(&pixel(&dev, &ctx, &t, 8, 8)[..3], &[0; 3], "untouched");
    // a DC over the current contents (not discarded) keeps them
    // SAFETY: as above.
    unsafe {
        let _dc = s.GetDC(false).unwrap();
        s.ReleaseDC(None).unwrap();
    }
    assert_eq!(&pixel(&dev, &ctx, &t, 1, 1)[..3], &[0xff; 3], "kept");
}

/// A texture released with its DC out: the DC goes with it (no GDI object left, no
/// device kept).
#[test]
fn a_texture_released_with_its_dc_out_destroys_the_dc() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let (dev, ctx) = device();
    let t = create(&dev, &desc(8)).unwrap();
    let s: IDXGISurface1 = t.cast().unwrap();
    // SAFETY: plain COM call.
    let dc = unsafe { s.GetDC(true) }.unwrap();
    // SAFETY: a live DC.
    assert_ne!(unsafe { GetObjectType(HGDIOBJ(dc.0)) }, 0, "a DC");
    drop(s);
    drop(t);
    drop(ctx);
    drop(dev);
    // SAFETY: a stale handle; GetObjectType only checks it.
    assert_eq!(
        unsafe { GetObjectType(HGDIOBJ(dc.0)) },
        0,
        "the DC destroyed"
    );
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "the device freed"
    );
}

#[test]
fn gdi_compatible_creation_rules() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, _ctx) = device();
    assert!(create(&dev, &desc(8)).is_ok());
    let mut d = desc(8);
    d.SampleDesc.Count = 4;
    assert!(create(&dev, &d).is_err(), "multisampled");
    let mut d = desc(8);
    d.MiscFlags |= D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32;
    assert!(create(&dev, &d).is_err(), "with a keyed mutex");
    let mut d = desc(8);
    d.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    assert!(create(&dev, &d).is_err(), "not B8G8R8A8");
    let mut d = desc(8);
    d.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    assert!(create(&dev, &d).is_err(), "not a render target");
    // a texture that is not GDI-compatible hands out no DC
    let mut d = desc(8);
    d.MiscFlags = 0;
    let t = create(&dev, &d).unwrap();
    let s: IDXGISurface1 = t.cast().unwrap();
    // SAFETY: plain COM call.
    assert!(unsafe { s.GetDC(false) }.is_err());
}
