//! NV12 / P010 textures (Windows target; run under Wine with scripts/d3d-wine-tests.py
//! under the gpu-tests lock): the D3D11 rules of crate::planar end to end, after Wine's
//! d3d11 test_nv12 (which passes on Windows): creation, views, staging Map layout, copies
//! through the GPU and back, UpdateSubresource and CopySubresourceRegion with even and odd
//! boxes.

use super::release_tests::device;
use super::*;

const W: u32 = 64;
const H: u32 = 32;

fn desc(usage: D3D11_USAGE, bind: u32, cpu: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: W,
        Height: H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    }
}

fn create(
    d: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
    init: Option<&[u8]>,
) -> Result<ID3D11Texture2D> {
    let sd = init.map(|b| D3D11_SUBRESOURCE_DATA {
        pSysMem: b.as_ptr().cast(),
        SysMemPitch: desc.Width,
        SysMemSlicePitch: 0,
    });
    let mut t = None;
    // SAFETY: valid descriptions and data covering width * height * 3 / 2 bytes.
    unsafe {
        d.CreateTexture2D(desc, sd.as_ref().map(|s| s as *const _), Some(&mut t))?;
    }
    Ok(t.expect("texture"))
}

fn staging(d: &ID3D11Device) -> ID3D11Texture2D {
    let rw = (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32;
    create(d, &desc(D3D11_USAGE_STAGING, 0, rw), None).expect("staging NV12")
}

fn gpu_tex(d: &ID3D11Device) -> ID3D11Texture2D {
    let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
    create(d, &desc(D3D11_USAGE_DEFAULT, bind, 0), Some(&pattern())).expect("NV12")
}

/// Distinct luma and chroma bytes (tight pitch W).
fn pattern() -> Vec<u8> {
    let mut v = vec![0u8; (W * H * 3 / 2) as usize];
    for (i, b) in v.iter_mut().enumerate() {
        *b = (i * 7 % 251) as u8;
    }
    v
}

/// The texture's contents, tight (through a staging copy and Map(READ)).
fn read(d: &ID3D11Device, c: &ID3D11DeviceContext, t: &ID3D11Texture2D) -> Vec<u8> {
    let s = staging(d);
    let mut out = vec![0u8; (W * H * 3 / 2) as usize];
    // SAFETY: two live textures; the map is read within its pitches and released.
    unsafe {
        c.CopyResource(&s, t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
        assert!(m.RowPitch >= W);
        assert_eq!(m.DepthPitch, m.RowPitch * H * 3 / 2);
        for row in 0..(H * 3 / 2) as usize {
            let src = std::slice::from_raw_parts(
                (m.pData as *const u8).add(row * m.RowPitch as usize),
                W as usize,
            );
            out[row * W as usize..(row + 1) * W as usize].copy_from_slice(src);
        }
        c.Unmap(&s, 0);
    }
    out
}

#[test]
fn nv12_creation_and_views() {
    let _devices = crate::com::test_devices::shared();
    let (d, _c) = device();
    // SAFETY: plain device calls with valid arguments.
    unsafe {
        let s = d.CheckFormatSupport(DXGI_FORMAT_NV12).expect("support");
        assert!(s & D3D11_FORMAT_SUPPORT_TEXTURE2D.0 as u32 != 0);
        let bind = (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32;
        for (w, h) in [(W + 1, H), (W, H + 1)] {
            let odd = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                ..desc(D3D11_USAGE_DEFAULT, bind, 0)
            };
            assert!(create(&d, &odd, None).is_err(), "{w}x{h}");
        }
        let arr = D3D11_TEXTURE2D_DESC {
            ArraySize: 2,
            ..desc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)
        };
        assert!(
            create(&d, &arr, None).is_err(),
            "CPU-accessible NV12 arrays"
        );
        let t = gpu_tex(&d);
        let mut srv = None;
        assert!(
            d.CreateShaderResourceView(&t, None, Some(&mut srv))
                .is_err()
        );
        let mut sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_NV12,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        sd.Anonymous.Texture2D.MipLevels = 1;
        assert!(
            d.CreateShaderResourceView(&t, Some(&sd), Some(&mut srv))
                .is_err()
        );
        for f in [
            DXGI_FORMAT_R8_UINT,
            DXGI_FORMAT_R8G8_UINT,
            DXGI_FORMAT_R8_UNORM,
        ] {
            sd.Format = f;
            assert!(
                d.CreateShaderResourceView(&t, Some(&sd), Some(&mut srv))
                    .is_ok(),
                "{f:?}"
            );
        }
        let mut rtv = None;
        assert!(d.CreateRenderTargetView(&t, None, Some(&mut rtv)).is_err());
        let mut rd = D3D11_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UINT,
            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        assert!(
            d.CreateRenderTargetView(&t, Some(&rd), Some(&mut rtv))
                .is_ok()
        );
        rd.Format = DXGI_FORMAT_R8G8_UINT;
        assert!(
            d.CreateRenderTargetView(&t, Some(&rd), Some(&mut rtv))
                .is_ok()
        );
        rd.Format = DXGI_FORMAT_NV12;
        assert!(
            d.CreateRenderTargetView(&t, Some(&rd), Some(&mut rtv))
                .is_err()
        );
    }
}

#[test]
fn nv12_initial_data_and_staging_round_trip() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("nv12_initial_data_and_staging_round_trip") {
        return;
    }
    let (d, c) = device();
    let t = gpu_tex(&d);
    assert_eq!(
        read(&d, &c, &t),
        pattern(),
        "initial data through the GPU and back"
    );
    // staging write -> GPU texture -> staging read
    let s = staging(&d);
    let mut want = pattern();
    want.iter_mut().for_each(|b| *b = b.wrapping_add(1));
    // SAFETY: the map is written within its pitches and released.
    unsafe {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&s, 0, D3D11_MAP_WRITE, 0, Some(&mut m)).expect("map");
        for row in 0..(H * 3 / 2) as usize {
            std::ptr::copy_nonoverlapping(
                want[row * W as usize..].as_ptr(),
                (m.pData as *mut u8).add(row * m.RowPitch as usize),
                W as usize,
            );
        }
        c.Unmap(&s, 0);
        c.CopyResource(&t, &s);
    }
    assert_eq!(read(&d, &c, &t), want);
}

#[test]
fn nv12_update_and_copy_boxes() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("nv12_update_and_copy_boxes") {
        return;
    }
    let (d, c) = device();
    let t = gpu_tex(&d);
    let mut want = pattern();
    // an even box: luma 4x2 at (2, 4) and chroma 2x1 pairs at (1, 2)
    let src = [
        0xabu8, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xab, 0xcd, 0xef, 0xcd, 0xef,
    ];
    let b = D3D11_BOX {
        left: 2,
        top: 4,
        front: 0,
        right: 6,
        bottom: 6,
        back: 1,
    };
    // SAFETY: the box's luma rows then chroma rows at pitch 4.
    unsafe { c.UpdateSubresource(&t, 0, Some(&b), src.as_ptr().cast(), 4, 0) };
    for y in 4..6 {
        for x in 2..6 {
            want[(y * W + x) as usize] = 0xab;
        }
    }
    let uv = (W * H + 2 * W + 2) as usize;
    want[uv..uv + 4].copy_from_slice(&[0xcd, 0xef, 0xcd, 0xef]);
    assert_eq!(read(&d, &c, &t), want, "even box");
    // an odd box updates nothing
    let odd = D3D11_BOX { left: 3, ..b };
    // SAFETY: as above.
    unsafe { c.UpdateSubresource(&t, 0, Some(&odd), src.as_ptr().cast(), 4, 0) };
    assert_eq!(read(&d, &c, &t), want, "odd box ignored");
    // CopySubresourceRegion: an even region of a second texture lands on both planes
    let t2 = create(
        &d,
        &desc(D3D11_USAGE_DEFAULT, 0x8, 0),
        Some(&vec![0x11u8; (W * H * 3 / 2) as usize]),
    )
    .expect("NV12");
    let rb = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: 4,
        bottom: 2,
        back: 1,
    };
    // SAFETY: two live textures.
    unsafe { c.CopySubresourceRegion(&t, 0, 8, 10, 0, &t2, 0, Some(&rb)) };
    for y in 10..12 {
        for x in 8..12 {
            want[(y * W + x) as usize] = 0x11;
        }
    }
    let uv = (W * H + 5 * W + 8) as usize;
    want[uv..uv + 4].copy_from_slice(&[0x11; 4]);
    assert_eq!(read(&d, &c, &t), want, "even copy region");
    // SAFETY: as above; an odd destination point copies nothing.
    unsafe { c.CopySubresourceRegion(&t, 0, 9, 10, 0, &t2, 0, Some(&rb)) };
    assert_eq!(read(&d, &c, &t), want, "odd copy point ignored");
}

/// Map(READ | DO_NOT_WAIT) of a staging NV12 texture right after a GPU copy into it: either
/// DXGI_ERROR_WAS_STILL_DRAWING (the readback issued at the copy is not done) or the data,
/// never a stall; once read, a second Map has nothing to wait for.
#[test]
fn nv12_map_do_not_wait() {
    let _devices = crate::com::test_devices::shared();
    const DO_NOT_WAIT: u32 = 0x10_0000;
    let (d, c) = device();
    let t = gpu_tex(&d);
    let s = staging(&d);
    let mut busy = 0;
    // SAFETY: two live textures; the map is read within its pitches and released.
    unsafe {
        c.CopyResource(&s, &t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        loop {
            match c.Map(&s, 0, D3D11_MAP_READ, DO_NOT_WAIT, Some(&mut m)) {
                Ok(()) => break,
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    busy += 1;
                    assert!(busy < 10_000, "the readback never completed");
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => panic!("Map(DO_NOT_WAIT): {e:?}"),
            }
        }
        let mut got = vec![0u8; (W * H * 3 / 2) as usize];
        for row in 0..(H * 3 / 2) as usize {
            let src = std::slice::from_raw_parts(
                (m.pData as *const u8).add(row * m.RowPitch as usize),
                W as usize,
            );
            got[row * W as usize..(row + 1) * W as usize].copy_from_slice(src);
        }
        c.Unmap(&s, 0);
        assert_eq!(got, pattern(), "after {busy} WAS_STILL_DRAWING");
        // nothing written by the GPU since: no wait, same bytes
        c.Map(&s, 0, D3D11_MAP_READ, DO_NOT_WAIT, Some(&mut m))
            .expect("second Map(DO_NOT_WAIT)");
        let first = std::slice::from_raw_parts(m.pData as *const u8, W as usize);
        assert_eq!(first, &pattern()[..W as usize]);
        c.Unmap(&s, 0);
    }
}

/// P010 end to end: initial data through the GPU and back via a staging P010 texture
/// (2-byte luma samples, 4-byte chroma pairs, one row pitch).
#[test]
fn p010_initial_data_round_trip() {
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let row = (W * 2) as usize;
    let rows = (H * 3 / 2) as usize;
    let data: Vec<u8> = (0..row * rows).map(|i| (i * 13 % 253) as u8).collect();
    let mut gd = desc(D3D11_USAGE_DEFAULT, 0x8, 0);
    gd.Format = DXGI_FORMAT_P010;
    let sd = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr().cast(),
        SysMemPitch: row as u32,
        SysMemSlicePitch: 0,
    };
    let mut sdsc = desc(
        D3D11_USAGE_STAGING,
        0,
        (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
    );
    sdsc.Format = DXGI_FORMAT_P010;
    let (mut t, mut s) = (None, None);
    // SAFETY: valid descriptions; data covers row * rows bytes; the map is read within its
    // pitches and released.
    unsafe {
        d.CreateTexture2D(&gd, Some(&sd), Some(&mut t))
            .expect("P010");
        d.CreateTexture2D(&sdsc, None, Some(&mut s))
            .expect("staging P010");
        let (t, s) = (t.unwrap(), s.unwrap());
        c.CopyResource(&s, &t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
        assert!(m.RowPitch as usize >= row);
        assert_eq!(m.DepthPitch, m.RowPitch * H * 3 / 2);
        for r in 0..rows {
            let got = std::slice::from_raw_parts(
                (m.pData as *const u8).add(r * m.RowPitch as usize),
                row,
            );
            assert_eq!(got, &data[r * row..(r + 1) * row], "row {r}");
        }
        c.Unmap(&s, 0);
    }
}

/// The unix side's test pattern (vmmate-display gpu.rs test_pattern_luma / _chroma).
fn surface_luma(x: u32, y: u32) -> u8 {
    (x.wrapping_mul(3).wrapping_add(y.wrapping_mul(5)) & 0xff) as u8
}

fn surface_chroma(x: u32, y: u32) -> (u8, u8) {
    (
        (x.wrapping_mul(7).wrapping_add(y) & 0xff) as u8,
        (x.wrapping_add(y.wrapping_mul(11)) & 0xff) as u8,
    )
}

/// Zero copy end to end: a biplanar IOSurface made and filled on the unix side
/// (winemagic.drv's test hook, VMMATE_TEST_SURFACES=1) imported with
/// `vmm_d3d_texture_from_surface` as NV12 and as P010 reads back, through a GPU copy into a
/// staging texture, as the surface's samples. Skipped when the engine's winemagic has no hook,
/// the hook is off, or the executor is older than protocol 1.9 (E_NOTIMPL).
#[test]
fn import_surface_end_to_end() {
    let _devices = crate::com::test_devices::shared();
    let Some(hook) = winemagic_proc(s!("magic_gpu_test_surface")) else {
        eprintln!("skipped: winemagic.drv without magic_gpu_test_surface");
        return;
    };
    // SAFETY: the export's signature (dllmain.c): UINT CDECL (UINT, UINT, UINT).
    let make: unsafe extern "C" fn(u32, u32, u32) -> u32 = unsafe { std::mem::transmute(hook) };
    let (d, c) = device();
    for (format, bpe) in [(DXGI_FORMAT_NV12, 1usize), (DXGI_FORMAT_P010, 2)] {
        // SAFETY: plain values.
        let id = unsafe { make(format.0 as u32, W, H) };
        if id == 0 {
            eprintln!("skipped: VMMATE_TEST_SURFACES is not 1 (or no surface)");
            return;
        }
        let mut raw = std::ptr::null_mut();
        // SAFETY: a live vmmate-d3d device; `raw` receives an owned ID3D11Texture2D.
        let hr = unsafe {
            super::planar_tex::vmm_d3d_texture_from_surface(
                d.as_raw(),
                id,
                format.0 as u32,
                W,
                H,
                &mut raw,
            )
        };
        if hr == E_NOTIMPL {
            eprintln!("skipped: the executor cannot import (protocol < 1.9)");
            return;
        }
        assert_eq!(hr, S_OK, "import {format:?}");
        // SAFETY: an owned reference returned by the export.
        let t = unsafe { ID3D11Texture2D::from_raw(raw) };
        let mut sdsc = desc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
        sdsc.Format = format;
        let mut s = None;
        // SAFETY: valid description; the map is read within its pitches and released.
        unsafe {
            d.CreateTexture2D(&sdsc, None, Some(&mut s))
                .expect("staging");
            let s = s.unwrap();
            c.CopyResource(&s, &t);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let px = |row: usize, at: usize| -> u8 {
                let p = (m.pData as *const u8).add(row * m.RowPitch as usize + at);
                // P010: the 8-bit value is the high byte of the 16-bit sample
                *p.add(bpe - 1)
            };
            for y in 0..H {
                for x in 0..W {
                    assert_eq!(
                        px(y as usize, x as usize * bpe),
                        surface_luma(x, y),
                        "{format:?} luma ({x}, {y})"
                    );
                }
            }
            for y in 0..H / 2 {
                for x in 0..W / 2 {
                    let row = (H + y) as usize;
                    let at = x as usize * 2 * bpe;
                    assert_eq!(
                        (px(row, at), px(row, at + bpe)),
                        surface_chroma(x, y),
                        "{format:?} chroma ({x}, {y})"
                    );
                }
            }
            c.Unmap(&s, 0);
        }
    }
}

/// A CPU write after a GPU copy wins: copy into staging (its readback is issued ahead), then
/// Map(WRITE) / Unmap of other bytes, then Map(READ) returns what the app wrote, not the
/// readback of the copy.
#[test]
fn nv12_cpu_write_after_copy_wins_over_the_read_ahead() {
    let _devices = crate::com::test_devices::shared();
    let (d, c) = device();
    let t = gpu_tex(&d);
    let s = staging(&d);
    let mut want = pattern();
    want.iter_mut().for_each(|b| *b ^= 0x5a);
    // SAFETY: the maps are used within their pitches and released.
    unsafe {
        c.CopyResource(&s, &t);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&s, 0, D3D11_MAP_WRITE, 0, Some(&mut m))
            .expect("map write");
        for row in 0..(H * 3 / 2) as usize {
            std::ptr::copy_nonoverlapping(
                want[row * W as usize..].as_ptr(),
                (m.pData as *mut u8).add(row * m.RowPitch as usize),
                W as usize,
            );
        }
        c.Unmap(&s, 0);
        c.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .expect("map read");
        for row in 0..(H * 3 / 2) as usize {
            let got = std::slice::from_raw_parts(
                (m.pData as *const u8).add(row * m.RowPitch as usize),
                W as usize,
            );
            assert_eq!(
                got,
                &want[row * W as usize..(row + 1) * W as usize],
                "row {row}"
            );
        }
        c.Unmap(&s, 0);
    }
}

/// A zero-copy import the surface cannot back fails at once (winemagic's synchronous
/// check, `magic_gpu_surface_check`): a texture taller than the surface's memory, a format
/// of another element size, a surface that does not exist. Skipped without the test hook
/// or the check (older winemagic), or when the executor cannot import.
#[test]
fn import_surface_refusals_are_synchronous() {
    let _devices = crate::com::test_devices::shared();
    let Some(hook) = winemagic_proc(s!("magic_gpu_test_surface")) else {
        eprintln!("skipped: winemagic.drv without magic_gpu_test_surface");
        return;
    };
    if winemagic_proc(s!("magic_gpu_surface_check")).is_none() {
        eprintln!("skipped: winemagic.drv without magic_gpu_surface_check");
        return;
    }
    // SAFETY: the export's signature (dllmain.c): UINT CDECL (UINT, UINT, UINT).
    let make: unsafe extern "C" fn(u32, u32, u32) -> u32 = unsafe { std::mem::transmute(hook) };
    let (d, _c) = device();
    // SAFETY: plain values.
    let id = unsafe { make(DXGI_FORMAT_NV12.0 as u32, W, H) };
    if id == 0 {
        eprintln!("skipped: VMMATE_TEST_SURFACES is not 1 (or no surface)");
        return;
    }
    let import = |surface: u32, format: DXGI_FORMAT, w: u32, h: u32| -> HRESULT {
        let mut raw = std::ptr::null_mut();
        // SAFETY: a live vmmate-d3d device; an owned texture on success, released here.
        let hr = unsafe {
            super::planar_tex::vmm_d3d_texture_from_surface(
                d.as_raw(),
                surface,
                format.0 as u32,
                w,
                h,
                &mut raw,
            )
        };
        if !raw.is_null() {
            // SAFETY: the reference returned.
            drop(unsafe { ID3D11Texture2D::from_raw(raw) });
        }
        hr
    };
    let ok = import(id, DXGI_FORMAT_NV12, W, H);
    if ok == E_NOTIMPL {
        eprintln!("skipped: the executor cannot import (protocol < 1.9)");
        return;
    }
    assert_eq!(ok, S_OK, "the surface's own size");
    assert_eq!(
        import(id, DXGI_FORMAT_NV12, W, H + 64),
        E_INVALIDARG,
        "past the memory"
    );
    assert_eq!(
        import(id, DXGI_FORMAT_P010, W, H),
        E_INVALIDARG,
        "P010 over NV12"
    );
    assert_eq!(
        import(0x7fff_fff0, DXGI_FORMAT_NV12, W, H),
        E_INVALIDARG,
        "no such surface"
    );
}
