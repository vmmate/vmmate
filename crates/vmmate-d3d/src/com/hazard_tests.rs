//! Shader-resource / output hazards and CopySubresourceRegion edge cases under Wine
//! (scripts/d3d-wine-tests.py): an SRV of a resource bound for output binds null, binding
//! the output unbinds such SRVs, and the cost of an SRV bind with render targets bound;
//! copies between textures of different dimensions into CPU-readable textures, and a
//! buffer copy whose box starts past the source.

use super::release_tests::device;
use super::*;

fn tex2d(dev: &ID3D11Device, w: u32, h: u32, bind: u32, usage: D3D11_USAGE) -> ID3D11Texture2D {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: if usage == D3D11_USAGE_STAGING {
            (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

const RT_SRV: u32 = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;

fn views(
    dev: &ID3D11Device,
    t: &ID3D11Texture2D,
) -> (ID3D11RenderTargetView, ID3D11ShaderResourceView) {
    let (mut r, mut s) = (None, None);
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateRenderTargetView(t, None, Some(&mut r)).unwrap();
        dev.CreateShaderResourceView(t, None, Some(&mut s)).unwrap();
    }
    (r.unwrap(), s.unwrap())
}

fn ps_srv(ctx: &ID3D11DeviceContext) -> Option<ID3D11ShaderResourceView> {
    let mut out = [None];
    // SAFETY: plain COM call.
    unsafe { ctx.PSGetShaderResources(0, Some(&mut out)) };
    out[0].take()
}

#[test]
fn an_srv_of_a_bound_render_target_binds_null_and_binding_the_target_unbinds_it() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let a = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let b = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let (a_rtv, a_srv) = views(&dev, &a);
    let (_b_rtv, b_srv) = views(&dev, &b);
    // SAFETY: plain COM calls.
    unsafe {
        ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None);
        ctx.PSSetShaderResources(0, Some(&[Some(a_srv.clone())]));
    }
    assert!(ps_srv(&ctx).is_none(), "the target's SRV binds null");
    // SAFETY: plain COM calls.
    unsafe { ctx.PSSetShaderResources(0, Some(&[Some(b_srv.clone())])) };
    assert!(ps_srv(&ctx).is_some(), "another texture's SRV binds");
    // binding b as the target unbinds its SRV
    let (b_rtv, _) = views(&dev, &b);
    // SAFETY: plain COM call.
    unsafe { ctx.OMSetRenderTargets(Some(&[Some(b_rtv)]), None) };
    assert!(ps_srv(&ctx).is_none(), "binding the target unbound the SRV");
    // ClearState forgets the targets: the SRV binds again
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ClearState();
        ctx.PSSetShaderResources(0, Some(&[Some(b_srv)]));
    }
    assert!(ps_srv(&ctx).is_some(), "no target after ClearState");
}

/// The D3D12 replay's way past the rule (`park_outputs_read_by`): a compute SRV of the bound
/// target unbinds the targets (returned to bind again) and then binds; one of another texture
/// leaves them bound.
#[test]
fn parking_the_targets_lets_a_dispatch_read_the_bound_target() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let ctx1: ID3D11DeviceContext1 = ctx.cast().unwrap();
    let a = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let b = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let (a_rtv, a_srv) = views(&dev, &a);
    let (_, b_srv) = views(&dev, &b);
    let bound = || {
        let mut out = [None];
        // SAFETY: plain COM call.
        unsafe { ctx.OMGetRenderTargets(Some(&mut out), None) };
        out[0].take()
    };
    let cs_srv = || {
        let mut out = [None];
        // SAFETY: plain COM call.
        unsafe { ctx.CSGetShaderResources(0, Some(&mut out)) };
        out[0].take()
    };
    // SAFETY: plain COM call.
    unsafe { ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None) };
    assert!(park_outputs_read_by(&ctx1, &[None, Some(b_srv)]).is_none());
    assert!(bound().is_some(), "another texture's SRV keeps the target");
    let (rts, dsv) = park_outputs_read_by(&ctx1, &[None, Some(a_srv.clone())]).expect("parked");
    assert_eq!(rts.len(), 1);
    assert!(
        rts[0]
            .as_ref()
            .is_some_and(|r| r.as_raw() == a_rtv.as_raw())
    );
    assert!(dsv.is_none());
    assert!(bound().is_none(), "the target is unbound");
    // SAFETY: plain COM call.
    unsafe { ctx.CSSetShaderResources(0, Some(&[Some(a_srv)])) };
    assert!(
        cs_srv().is_some(),
        "the SRV binds once the target is unbound"
    );
    // bound again (the replay's next draw): the rule unbinds the SRV as before
    // SAFETY: plain COM call.
    unsafe { ctx.OMSetRenderTargets(Some(&rts), dsv.as_ref()) };
    assert!(bound().is_some());
    assert!(
        cs_srv().is_none(),
        "binding the target again unbound the SRV"
    );
}

/// The cost of an SRV bind while a render target is bound (the hazard check's) against the
/// same bind with no target bound (no check), measured in alternating rounds of one run so
/// host load cancels out (FLK1: a fixed 50 us bound failed at load 39). The check once locked
/// the recorder and cast every hold per bind: 12.9 us against 2.9 us without the check, about
/// 4.5x (26cb553ef); now it reads the outputs recorded at OMSetRenderTargets, about 1x.
#[test]
fn srv_bind_cost_with_targets_bound() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let rt = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let tex = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let (rtv, _) = views(&dev, &rt);
    let (_, srv) = views(&dev, &tex);
    let srvs = [Some(srv.clone()), Some(srv.clone()), Some(srv)];
    const ROUNDS: usize = 11;
    const N: u32 = 5_000;
    let per_call = |target: Option<&ID3D11RenderTargetView>| {
        // SAFETY: plain COM calls.
        unsafe {
            match target {
                Some(t) => ctx.OMSetRenderTargets(Some(&[Some(t.clone())]), None),
                None => ctx.OMSetRenderTargets(None, None),
            }
        }
        let t = std::time::Instant::now();
        for _ in 0..N {
            // SAFETY: plain COM call.
            unsafe { ctx.PSSetShaderResources(0, Some(&srvs)) };
        }
        t.elapsed().as_nanos() as f64 / f64::from(N)
    };
    // one warm-up round each, then the ratio of each round's adjacent pair
    per_call(None);
    per_call(Some(&rtv));
    let mut ratios: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let base = per_call(None);
            let bound = per_call(Some(&rtv));
            bound / base.max(1.0)
        })
        .collect();
    ratios.sort_by(f64::total_cmp);
    let median = ratios[ROUNDS / 2];
    eprintln!(
        "hazard_tests: PSSetShaderResources(3 views), a target bound against none: median {median:.2}x \
         (rounds {:.2}..{:.2}x)",
        ratios[0],
        ratios[ROUNDS - 1]
    );
    assert!(
        median < 2.5,
        "the hazard check costs {median:.2}x a plain bind: {ratios:?}"
    );
}

/// A 2D texture's rows into a 3D staging texture's depth slices, and a 1D texture into a
/// 2D staging texture's rows: what the CPU reads back is the copied texels.
#[test]
fn mixed_dimension_copies_into_staging_textures() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("mixed_dimension_copies_into_staging_textures") {
        return;
    }
    let (dev, ctx) = device();
    let px = |i: u32| 0x1000_0000u32 + i * 0x0101_0101;
    // 2D source 4x4, each texel distinct
    let data: Vec<u32> = (0..16).map(px).collect();
    let d2 = D3D11_TEXTURE2D_DESC {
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
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr().cast(),
        SysMemPitch: 16,
        SysMemSlicePitch: 0,
    };
    let mut src = None;
    // SAFETY: plain COM call; `data` outlives it.
    unsafe { dev.CreateTexture2D(&d2, Some(&init), Some(&mut src)) }.unwrap();
    let src = src.unwrap();
    let d3 = D3D11_TEXTURE3D_DESC {
        Width: 4,
        Height: 4,
        Depth: 2,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
        MiscFlags: 0,
    };
    let mut dst = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture3D(&d3, None, Some(&mut dst)) }.unwrap();
    let dst = dst.unwrap();
    // SAFETY: plain COM calls; the mapping is read within its pitches.
    unsafe {
        ctx.CopySubresourceRegion(&dst, 0, 0, 0, 1, &src, 0, None);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        for y in 0..4u32 {
            for x in 0..4u32 {
                let p = (m.pData as *const u8)
                    .add((m.DepthPitch + y * m.RowPitch + x * 4) as usize)
                    .cast::<u32>();
                assert_eq!(p.read_unaligned(), px(y * 4 + x), "slice 1 ({x}, {y})");
            }
        }
        ctx.Unmap(&dst, 0);
    }

    // 1D (4 texels) into row 2 of a 2D staging texture
    let d1 = D3D11_TEXTURE1D_DESC {
        Width: 4,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let row: Vec<u32> = (0..4).map(|i| px(100 + i)).collect();
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: row.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut src1 = None;
    // SAFETY: plain COM call; `row` outlives it.
    unsafe { dev.CreateTexture1D(&d1, Some(&init), Some(&mut src1)) }.unwrap();
    let src1 = src1.unwrap();
    let dst2 = tex2d(&dev, 4, 4, 0, D3D11_USAGE_STAGING);
    // SAFETY: plain COM calls; the mapping is read within its pitch.
    unsafe {
        ctx.CopySubresourceRegion(&dst2, 0, 0, 2, 0, &src1, 0, None);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst2, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        for x in 0..4u32 {
            let p = (m.pData as *const u8)
                .add((2 * m.RowPitch + x * 4) as usize)
                .cast::<u32>();
            assert_eq!(p.read_unaligned(), px(100 + x), "row 2 texel {x}");
        }
        ctx.Unmap(&dst2, 0);
    }
}

/// A buffer copy whose box starts past the source's end copies nothing (and does not
/// panic: a panic in a COM method aborts the app).
#[test]
fn a_buffer_copy_box_past_the_source_copies_nothing() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let desc = |usage: D3D11_USAGE, cpu: u32| D3D11_BUFFER_DESC {
        ByteWidth: 64,
        Usage: usage,
        BindFlags: if usage == D3D11_USAGE_STAGING {
            0
        } else {
            D3D11_BIND_VERTEX_BUFFER.0 as u32
        },
        CPUAccessFlags: cpu,
        ..Default::default()
    };
    let ones = [0x11u8; 64];
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: ones.as_ptr().cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let (mut src, mut dst) = (None, None);
    // SAFETY: plain COM calls; `ones` outlives them.
    unsafe {
        dev.CreateBuffer(&desc(D3D11_USAGE_DEFAULT, 0), Some(&init), Some(&mut src))
            .unwrap();
        dev.CreateBuffer(
            &desc(
                D3D11_USAGE_STAGING,
                (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            ),
            None,
            Some(&mut dst),
        )
        .unwrap();
    }
    let (src, dst) = (src.unwrap(), dst.unwrap());
    let b = D3D11_BOX {
        left: 200,
        top: 0,
        front: 0,
        right: 260,
        bottom: 1,
        back: 1,
    };
    // SAFETY: plain COM calls; the mapping is 64 bytes.
    unsafe {
        ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, 0, Some(&b));
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let s = std::slice::from_raw_parts(m.pData as *const u8, 64);
        assert!(s.iter().all(|&v| v == 0), "nothing copied");
        ctx.Unmap(&dst, 0);
    }
}

/// A texture copy whose box reaches past the source subresource is dropped (D3D11),
/// leaving the destination as it was; one inside it copies.
#[test]
fn a_texture_copy_box_past_the_source_is_dropped() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let src = tex2d(&dev, 4, 4, RT_SRV, D3D11_USAGE_DEFAULT);
    let dst = tex2d(&dev, 8, 8, 0, D3D11_USAGE_STAGING);
    let (rtv, _) = views(&dev, &src);
    let red = [1.0f32, 0.0, 0.0, 1.0];
    let read = |x: u32, y: u32| -> u32 {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: plain COM calls; read within the mapping.
        unsafe {
            ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let v = (m.pData as *const u8)
                .add((y * m.RowPitch + x * 4) as usize)
                .cast::<u32>()
                .read_unaligned();
            ctx.Unmap(&dst, 0);
            v
        }
    };
    let past = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: 8,
        bottom: 4,
        back: 1,
    };
    let inside = D3D11_BOX { right: 4, ..past };
    // SAFETY: plain COM calls.
    unsafe {
        ctx.ClearRenderTargetView(&rtv, &red);
        ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, 0, Some(&past));
    }
    assert_eq!(read(0, 0), 0, "dropped");
    // SAFETY: plain COM call.
    unsafe { ctx.CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, 0, Some(&inside)) };
    assert_eq!(read(0, 0), 0xff00_00ff, "copied");
}

/// The depth plane of a depth-stencil texture bound through a writable DSV is not
/// readable (its SRV binds null); through a read-only-depth DSV it is.
#[test]
fn depth_srvs_against_writable_and_read_only_dsvs() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let d = D3D11_TEXTURE2D_DESC {
        Width: 8,
        Height: 8,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R24G8_TYPELESS,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_DEPTH_STENCIL.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut t)) }.unwrap();
    let t = t.unwrap();
    let dsv = |flags: u32| {
        let desc = D3D11_DEPTH_STENCIL_VIEW_DESC {
            Format: DXGI_FORMAT_D24_UNORM_S8_UINT,
            ViewDimension: D3D11_DSV_DIMENSION_TEXTURE2D,
            Flags: flags,
            ..Default::default()
        };
        let mut v = None;
        // SAFETY: plain COM call.
        unsafe { dev.CreateDepthStencilView(&t, Some(&desc), Some(&mut v)) }.unwrap();
        v.unwrap()
    };
    let srv = {
        let mut desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        desc.Anonymous.Texture2D.MipLevels = 1;
        let mut v = None;
        // SAFETY: plain COM call.
        unsafe { dev.CreateShaderResourceView(&t, Some(&desc), Some(&mut v)) }.unwrap();
        v.unwrap()
    };
    // SAFETY: plain COM calls.
    unsafe {
        ctx.OMSetRenderTargets(None, &dsv(0));
        ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
    }
    assert!(ps_srv(&ctx).is_none(), "writable depth: null");
    // SAFETY: plain COM calls.
    unsafe {
        ctx.OMSetRenderTargets(None, &dsv(D3D11_DSV_READ_ONLY_DEPTH.0 as u32));
        ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
    }
    assert!(ps_srv(&ctx).is_some(), "read-only depth: bound");
}

/// OMSetRenderTargetsAndUnorderedAccessViews with KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL
/// keeps the outputs (and their hazards).
#[test]
fn keep_render_targets_keeps_the_hazards() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let a = tex2d(&dev, 8, 8, RT_SRV, D3D11_USAGE_DEFAULT);
    let (rtv, srv) = views(&dev, &a);
    // SAFETY: plain COM calls.
    unsafe {
        ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        // KEEP through the vtable (windows-rs takes the target count from a slice)
        (Interface::vtable(&ctx).OMSetRenderTargetsAndUnorderedAccessViews)(
            ctx.as_raw(),
            D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL,
            std::ptr::null(),
            std::ptr::null_mut(),
            0,
            0,
            std::ptr::null(),
            std::ptr::null(),
        );
        ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
    }
    assert!(ps_srv(&ctx).is_none(), "the kept target's SRV binds null");
}

/// A D3D11 app's UAV slots are the shader registers u0-u15: a bind at slot 20 is dropped
/// (slots 16-31 are only the D3D12 compact layout's typed UAVs, protocol 1.14), one at 15
/// holds.
#[test]
fn d3d11_uav_binds_stop_at_register_16() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let d = D3D11_BUFFER_DESC {
        ByteWidth: 64,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        StructureByteStride: 0,
    };
    let mut b = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateBuffer(&d, None, Some(&mut b)) }.unwrap();
    let b = b.unwrap();
    let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D11_BUFFER_UAV {
                FirstElement: 0,
                NumElements: 16,
                Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
            },
        },
    };
    let mut u = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateUnorderedAccessView(&b, Some(&ud), Some(&mut u)) }.unwrap();
    let u = u.unwrap();
    let get = |slot: u32| {
        let mut out = [None];
        // SAFETY: plain COM call with a one-entry array.
        unsafe { ctx.CSGetUnorderedAccessViews(slot, Some(&mut out)) };
        out[0].take()
    };
    // SAFETY: plain COM calls with one-entry arrays.
    unsafe {
        ctx.CSSetUnorderedAccessViews(20, 1, Some(&Some(u.clone())), None);
        ctx.CSSetUnorderedAccessViews(15, 1, Some(&Some(u.clone())), None);
    }
    assert!(get(20).is_none(), "slot 20 is past the D3D11 registers");
    assert!(get(15).is_some());
}

/// Occlusion queries read "visible" until samples are counted (0 hid every occlusion-culled
/// object); SetPredication skips clears while the predicate's result (TRUE) equals its value.
#[test]
fn occlusion_reads_visible_and_predication_skips_by_value() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    // the "visible" fallback (`VMMATE_GPU_OCCLUSION` off for this device; counted, an empty
    // query reads 0 as on Windows)
    let cx = ctx.cast_object_ref::<Context>().expect("our context");
    let _ = rec(&cx.gpu, |r| r.set_occlusion(false, 0));
    let q = |ty| {
        let d = D3D11_QUERY_DESC {
            Query: ty,
            MiscFlags: 0,
        };
        let mut p: Option<ID3D11Predicate> = None;
        // SAFETY: plain COM call (a predicate for every query type here).
        unsafe { dev.CreatePredicate(&d, Some(&mut p)) }.unwrap();
        p.unwrap()
    };
    let occ = q(D3D11_QUERY_OCCLUSION_PREDICATE);
    let mut count: Option<ID3D11Query> = None;
    let cd = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_OCCLUSION,
        MiscFlags: 0,
    };
    // SAFETY: plain COM call.
    unsafe { dev.CreateQuery(&cd, Some(&mut count)) }.unwrap();
    let count = count.unwrap();
    let (mut n, mut vis) = (0u64, 0u32);
    // SAFETY: plain COM calls with outputs of the query types' data sizes.
    unsafe {
        ctx.Begin(&count);
        ctx.End(&count);
        ctx.Begin(&occ);
        ctx.End(&occ);
        for _ in 0..1000 {
            if ctx.GetData(&count, Some((&raw mut n).cast()), 8, 0).is_ok() && n != 0 {
                break;
            }
        }
        for _ in 0..1000 {
            if ctx.GetData(&occ, Some((&raw mut vis).cast()), 4, 0).is_ok() && vis != 0 {
                break;
            }
        }
    }
    assert!(n > 0, "occlusion count reads visible");
    assert_eq!(vis, 1, "occlusion predicate reads TRUE");

    let rt = tex2d(&dev, 4, 4, RT_SRV, D3D11_USAGE_DEFAULT);
    let st = tex2d(&dev, 4, 4, 0, D3D11_USAGE_STAGING);
    let (rtv, _srv) = views(&dev, &rt);
    let texel = |c: [f32; 4]| {
        // SAFETY: plain COM calls; the mapping is read at texel (0, 0).
        unsafe {
            ctx.ClearRenderTargetView(&rtv, &c);
            ctx.SetPredication(None::<&ID3D11Predicate>, false);
            ctx.CopyResource(&st, &rt);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let v = (m.pData as *const u32).read_unaligned();
            ctx.Unmap(&st, 0);
            v
        }
    };
    let red = texel([1.0, 0.0, 0.0, 1.0]);
    // SAFETY: plain COM call.
    unsafe { ctx.SetPredication(&occ, true) }; // TRUE == TRUE: skipped
    assert_eq!(texel([0.0, 1.0, 0.0, 1.0]), red, "predicated clear skipped");
    // SAFETY: plain COM call.
    unsafe { ctx.SetPredication(&occ, false) }; // TRUE != FALSE: rendered
    assert_ne!(
        texel([0.0, 0.0, 1.0, 1.0]),
        red,
        "clear with a false predicate renders"
    );
}

/// Wine d3d11.c test_draw_uav_only, repeated: a pixel shader adding 1 to an R32_SINT UAV
/// texel per pixel, attachment-less draws of a 10x10 viewport, then CopyResource into a
/// staging texture and Map(READ): every draw's 100 pixels have landed (the 2026-10-17
/// board's intermittent 17441: 200 or 400 of 500, whole draws missing). Shaders are the
/// Wine test's bytecode.
#[test]
fn uav_only_draws_all_land_before_the_readback() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("uav_only_draws_all_land_before_the_readback") {
        return;
    }
    const VS: [u32; 120] = [
        0x43425844, 0x4fb19b86, 0x955fa240, 0x1a630688, 0x24eb9db4, 0x00000001, 0x000001e0,
        0x00000006, 0x00000038, 0x00000084, 0x000000d0, 0x00000134, 0x00000178, 0x000001ac,
        0x53414e58, 0x00000044, 0x00000044, 0xfffe0200, 0x00000020, 0x00000024, 0x00240000,
        0x00240000, 0x00240000, 0x00240000, 0x00240000, 0xfffe0200, 0x0200001f, 0x80000005,
        0x900f0000, 0x02000001, 0xc00f0000, 0x80e40000, 0x0000ffff, 0x50414e58, 0x00000044,
        0x00000044, 0xfffe0200, 0x00000020, 0x00000024, 0x00240000, 0x00240000, 0x00240000,
        0x00240000, 0x00240000, 0xfffe0200, 0x0200001f, 0x80000005, 0x900f0000, 0x02000001,
        0xc00f0000, 0x80e40000, 0x0000ffff, 0x396e6f41, 0x0000005c, 0x0000005c, 0xfffe0200,
        0x00000034, 0x00000028, 0x00240000, 0x00240000, 0x00240000, 0x00240000, 0x00240001,
        0x00000000, 0xfffe0200, 0x0200001f, 0x80000005, 0x900f0000, 0x04000004, 0xc0030000,
        0x90ff0000, 0xa0e40000, 0x90e40000, 0x02000001, 0xc00c0000, 0x90e40000, 0x0000ffff,
        0x52444853, 0x0000003c, 0x00010040, 0x0000000f, 0x0300005f, 0x001010f2, 0x00000000,
        0x04000067, 0x001020f2, 0x00000000, 0x00000001, 0x05000036, 0x001020f2, 0x00000000,
        0x00101e46, 0x00000000, 0x0100003e, 0x4e475349, 0x0000002c, 0x00000001, 0x00000008,
        0x00000020, 0x00000000, 0x00000000, 0x00000003, 0x00000000, 0x00000f0f, 0x49534f50,
        0x4e4f4954, 0xababab00, 0x4e47534f, 0x0000002c, 0x00000001, 0x00000008, 0x00000020,
        0x00000000, 0x00000001, 0x00000003, 0x00000000, 0x0000000f, 0x505f5653, 0x5449534f,
        0x004e4f49,
    ];
    // RWTexture2D<int> u; InterlockedAdd(u[uint2(0, 0)], 1);
    const PS: [u32; 39] = [
        0x43425844, 0x237a8398, 0xe7b34c17, 0xa28c91a4, 0xb3614d73, 0x00000001, 0x0000009c,
        0x00000003, 0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000,
        0x00000008, 0x4e47534f, 0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x00000048,
        0x00000050, 0x00000012, 0x0100086a, 0x0400189c, 0x0011e000, 0x00000000, 0x00003333,
        0x0a0000ad, 0x0011e000, 0x00000000, 0x00004002, 0x00000000, 0x00000000, 0x00000000,
        0x00000000, 0x00004001, 0x00000001, 0x0100003e,
    ];
    let bytes = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let (vs_b, ps_b) = (bytes(&VS), bytes(&PS));
    let (dev, ctx) = device();
    let tdesc = |usage, bind, cpu| D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R32_SINT,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let quad: [f32; 12] = [
        -1.0, -1.0, 0.0, -1.0, 1.0, 0.0, 1.0, -1.0, 0.0, 1.0, 1.0, 0.0,
    ];
    let (mut tex, mut uav, mut vs, mut ps, mut il, mut vb) = (None, None, None, None, None, None);
    let elems = [D3D11_INPUT_ELEMENT_DESC {
        SemanticName: windows_core::s!("POSITION"),
        SemanticIndex: 0,
        Format: DXGI_FORMAT_R32G32B32_FLOAT,
        InputSlot: 0,
        AlignedByteOffset: 0,
        InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
        InstanceDataStepRate: 0,
    }];
    let vbd = D3D11_BUFFER_DESC {
        ByteWidth: 48,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: quad.as_ptr().cast(),
        ..Default::default()
    };
    // SAFETY: plain COM calls with valid descriptions and bytecode.
    unsafe {
        let d = tdesc(D3D11_USAGE_DEFAULT, D3D11_BIND_UNORDERED_ACCESS.0 as u32, 0);
        dev.CreateTexture2D(&d, None, Some(&mut tex)).unwrap();
        dev.CreateUnorderedAccessView(tex.as_ref().unwrap(), None, Some(&mut uav))
            .unwrap();
        dev.CreateVertexShader(&vs_b, None, Some(&mut vs)).unwrap();
        dev.CreatePixelShader(&ps_b, None, Some(&mut ps)).unwrap();
        dev.CreateInputLayout(&elems, &vs_b, Some(&mut il)).unwrap();
        dev.CreateBuffer(&vbd, Some(&init), Some(&mut vb)).unwrap();
    }
    let (tex, uav) = (tex.unwrap(), uav.unwrap());
    let read = || -> i32 {
        let mut st = None;
        let d = tdesc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
        // SAFETY: plain COM calls; the mapping is read at texel (0, 0).
        unsafe {
            dev.CreateTexture2D(&d, None, Some(&mut st)).unwrap();
            let st = st.unwrap();
            ctx.CopyResource(&st, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let v = (m.pData as *const i32).read_unaligned();
            ctx.Unmap(&st, 0);
            v
        }
    };
    let draw = || {
        // SAFETY: plain COM calls (the Wine test's draw_quad).
        unsafe {
            ctx.IASetInputLayout(il.as_ref());
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetVertexBuffers(0, 1, Some(&vb), Some(&12), Some(&0));
            ctx.VSSetShader(vs.as_ref(), None);
            ctx.Draw(4, 0);
        }
    };
    let rounds = std::env::var("VMM_UAV_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100u32);
    let mut bad = Vec::new();
    for round in 0..rounds {
        // SAFETY: plain COM calls (the Wine test's sequence).
        unsafe {
            ctx.PSSetShader(ps.as_ref(), None);
            let views = [Some(uav.clone())];
            ctx.OMSetRenderTargetsAndUnorderedAccessViews(
                None,
                None::<&ID3D11DepthStencilView>,
                0,
                1,
                Some(views.as_ptr()),
                None,
            );
            let zero = [0u32; 4];
            ctx.ClearUnorderedAccessViewUint(&uav, &zero);
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 10.0,
                Height: 10.0,
                MinDepth: 0.0,
                MaxDepth: 0.0,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.ClearUnorderedAccessViewUint(&uav, &zero);
        }
        draw();
        let one = read();
        for _ in 0..4 {
            draw();
        }
        let five = read();
        if (one, five) != (100, 500) && bad.len() < 16 {
            bad.push((round, one, five));
        }
    }
    assert_eq!(
        bad,
        Vec::new(),
        "(round, after 1 draw, after 5) of {rounds}"
    );
}
