//! ID3D11Device2-5, ID3D11DeviceContext2-4 and ID3D11Fence under Wine (scripts/d3d-wine-tests.py):
//! interface identity (every chain member is the one object, the newest vtable), the `*1`
//! creation methods and their descriptions, fences signalled after the GPU work before them,
//! D3D11.2's mappable default buffers.

use super::release_tests::device;
use super::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// The raw pointer QueryInterface hands out for `I` (a reference, released here).
fn qi<I: Interface>(u: &IUnknown) -> Option<usize> {
    u.cast::<I>().ok().map(|i| i.as_raw() as usize)
}

#[test]
fn device_and_context_answer_the_newer_interfaces_as_one_object() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let du: IUnknown = dev.cast().unwrap();
    let d5 = qi::<ID3D11Device5>(&du).expect("ID3D11Device5");
    for p in [
        qi::<ID3D11Device>(&du),
        qi::<ID3D11Device1>(&du),
        qi::<ID3D11Device2>(&du),
        qi::<ID3D11Device3>(&du),
        qi::<ID3D11Device4>(&du),
    ] {
        assert_eq!(p, Some(d5), "one vtable for the whole chain");
    }
    // the identity IUnknown is the same through every interface
    let d5i: ID3D11Device5 = dev.cast().unwrap();
    assert_eq!(
        d5i.cast::<IUnknown>().unwrap().as_raw(),
        du.as_raw(),
        "IUnknown identity"
    );
    let cu: IUnknown = ctx.cast().unwrap();
    let c4 = qi::<ID3D11DeviceContext4>(&cu).expect("ID3D11DeviceContext4");
    for p in [
        qi::<ID3D11DeviceContext>(&cu),
        qi::<ID3D11DeviceContext1>(&cu),
        qi::<ID3D11DeviceContext2>(&cu),
        qi::<ID3D11DeviceContext3>(&cu),
    ] {
        assert_eq!(p, Some(c4));
    }
    // GetImmediateContext2/3 give the same context; deferred contexts are context 4 too
    // SAFETY: plain COM calls.
    unsafe {
        let d3: ID3D11Device3 = dev.cast().unwrap();
        let c3 = d3.GetImmediateContext3().unwrap();
        assert_eq!(c3.as_raw() as usize, c4);
        let mut deferred = None;
        d3.CreateDeferredContext3(0, Some(&mut deferred)).unwrap();
        let deferred = deferred.unwrap();
        assert!(deferred.cast::<ID3D11DeviceContext4>().is_ok());
        assert_eq!(deferred.GetType(), D3D11_DEVICE_CONTEXT_DEFERRED);
    }
}

#[test]
fn device_answers_idxgidevice4_and_keeps_offered_resources() {
    let _devices = crate::com::test_devices::shared();
    // Paint.NET wraps every DXGI device as IDXGIDevice4 (F-391b).
    let (dev, _ctx) = device();
    let du: IUnknown = dev.cast().unwrap();
    let d4 = qi::<IDXGIDevice4>(&du).expect("IDXGIDevice4");
    for p in [
        qi::<IDXGIDevice>(&du),
        qi::<IDXGIDevice1>(&du),
        qi::<IDXGIDevice2>(&du),
        qi::<IDXGIDevice3>(&du),
    ] {
        assert_eq!(p, Some(d4), "one vtable for the DXGI device chain");
    }
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut buf = None;
    // SAFETY: valid description, out pointer to a local.
    unsafe { dev.CreateBuffer(&desc, None, Some(&mut buf)) }.unwrap();
    let res: IDXGIResource = buf.unwrap().cast().unwrap();
    let dxgi: IDXGIDevice4 = dev.cast().unwrap();
    let list = [Some(res)];
    let mut results = [DXGI_RECLAIM_RESOURCE_RESULTS(7)];
    // SAFETY: one resource, one result slot.
    unsafe {
        dxgi.OfferResources1(
            &list,
            DXGI_OFFER_RESOURCE_PRIORITY_LOW,
            DXGI_OFFER_RESOURCE_FLAGS(0),
        )
        .unwrap();
        dxgi.ReclaimResources1(1, list.as_ptr(), results.as_mut_ptr())
            .unwrap();
    }
    assert_eq!(results[0], DXGI_RECLAIM_RESOURCE_RESULT_OK, "contents kept");
}

#[test]
fn creation_methods_1_make_objects_with_the_newer_descriptions() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    let d3: ID3D11Device3 = dev.cast().unwrap();
    let td = D3D11_TEXTURE2D_DESC1 {
        Width: 8,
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
        TextureLayout: D3D11_TEXTURE_LAYOUT_UNDEFINED,
    };
    // SAFETY: plain COM calls with valid descriptions and out pointers.
    unsafe {
        let mut t = None;
        d3.CreateTexture2D1(&td, None, Some(&mut t)).unwrap();
        let t = t.unwrap();
        let mut got = D3D11_TEXTURE2D_DESC1::default();
        t.GetDesc1(&mut got);
        assert_eq!((got.Width, got.Height, got.Format), (8, 4, td.Format));
        assert_eq!(got.TextureLayout, D3D11_TEXTURE_LAYOUT_UNDEFINED);
        // a texture made the D3D11.0 way answers ID3D11Texture2D1 too
        let old: ID3D11Texture2D = t.cast().unwrap();
        assert_eq!(old.as_raw(), t.as_raw(), "one vtable");

        // layouts the device does not support
        let mut bad = td;
        bad.TextureLayout = D3D11_TEXTURE_LAYOUT_ROW_MAJOR;
        let mut none = None;
        assert_eq!(
            d3.CreateTexture2D1(&bad, None, Some(&mut none))
                .unwrap_err()
                .code(),
            E_INVALIDARG
        );

        // views with plane slice 0 on a single-plane texture; plane 1 refused
        let srvd = D3D11_SHADER_RESOURCE_VIEW_DESC1 {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC1_0 {
                Texture2D: D3D11_TEX2D_SRV1 {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                },
            },
        };
        let mut s = None;
        d3.CreateShaderResourceView1(&t, Some(&srvd), Some(&mut s))
            .unwrap();
        let mut sd = D3D11_SHADER_RESOURCE_VIEW_DESC1::default();
        s.unwrap().GetDesc1(&mut sd);
        assert_eq!(sd.ViewDimension, D3D11_SRV_DIMENSION_TEXTURE2D);
        assert_eq!(sd.Anonymous.Texture2D.MipLevels, 1);
        assert_eq!(sd.Anonymous.Texture2D.PlaneSlice, 0);
        let mut plane1 = srvd;
        plane1.Anonymous.Texture2D.PlaneSlice = 1;
        let mut s = None;
        assert!(
            d3.CreateShaderResourceView1(&t, Some(&plane1), Some(&mut s))
                .is_err()
        );

        let mut r = None;
        d3.CreateRenderTargetView1(&t, None, Some(&mut r)).unwrap();
        let mut rd = D3D11_RENDER_TARGET_VIEW_DESC1::default();
        r.unwrap().GetDesc1(&mut rd);
        assert_eq!(rd.ViewDimension, D3D11_RTV_DIMENSION_TEXTURE2D);
        assert_eq!(rd.Anonymous.Texture2D.PlaneSlice, 0);

        // queries: any context type, reported as ALL
        let qd = D3D11_QUERY_DESC1 {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
            ContextType: D3D11_CONTEXT_TYPE_3D,
        };
        let mut q = None;
        d3.CreateQuery1(&qd, Some(&mut q)).unwrap();
        let got = q.unwrap().GetDesc1();
        assert_eq!(got.Query, D3D11_QUERY_EVENT);
        assert_eq!(got.ContextType, D3D11_CONTEXT_TYPE_ALL);

        // rasterizer state 2 (Wine's test_create_rasterizer_state): conservative off only
        let rd2 = D3D11_RASTERIZER_DESC2 {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_BACK,
            DepthClipEnable: true.into(),
            ..Default::default()
        };
        let mut rs = None;
        d3.CreateRasterizerState2(&rd2, Some(&mut rs)).unwrap();
        let mut got = D3D11_RASTERIZER_DESC2::default();
        rs.unwrap().GetDesc2(&mut got);
        assert_eq!(got.CullMode, D3D11_CULL_BACK);
        assert_eq!(
            got.ConservativeRaster,
            D3D11_CONSERVATIVE_RASTERIZATION_MODE_OFF
        );
        let mut on = rd2;
        on.ConservativeRaster = D3D11_CONSERVATIVE_RASTERIZATION_MODE_ON;
        let mut rs = None;
        assert!(d3.CreateRasterizerState2(&on, Some(&mut rs)).is_err());
    }
}

#[test]
fn fences_complete_after_the_work_before_their_signal() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let d5: ID3D11Device5 = dev.cast().unwrap();
    let c4: ID3D11DeviceContext4 = ctx.cast().unwrap();
    // SAFETY: plain COM calls; the event handle is ours and closed at the end.
    unsafe {
        let mut f: Option<ID3D11Fence> = None;
        d5.CreateFence(5, D3D11_FENCE_FLAG_NONE, &mut f).unwrap();
        let f = f.unwrap();
        assert_eq!(f.GetCompletedValue(), 5);
        let fd = f.GetDevice().unwrap();
        assert_eq!(
            fd.cast::<IUnknown>().unwrap().as_raw(),
            dev.cast::<IUnknown>().unwrap().as_raw()
        );
        // a non-shared fence has no shared handle
        assert_eq!(
            f.CreateSharedHandle(None, 0x1000_0000, PCWSTR::null())
                .unwrap_err()
                .code(),
            E_INVALIDARG
        );
        // some GPU work, then the signal: the fence reaches 9 once it is done
        let e = CreateEventW(None, true, false, PCWSTR::null()).unwrap();
        f.SetEventOnCompletion(9, e).unwrap();
        let rt = {
            let d = D3D11_TEXTURE2D_DESC {
                Width: 64,
                Height: 64,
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
            dev.CreateTexture2D(&d, None, Some(&mut t)).unwrap();
            let mut v = None;
            dev.CreateRenderTargetView(&t.unwrap(), None, Some(&mut v))
                .unwrap();
            v.unwrap()
        };
        ctx.ClearRenderTargetView(&rt, &[0.25, 0.5, 0.75, 1.0]);
        c4.Signal(&f, 9).unwrap();
        // waiting on our own fence never blocks (it is ahead in the one queue)
        c4.Wait(&f, 9).unwrap();
        assert_eq!(
            WaitForSingleObject(e, 10_000).0,
            0,
            "event set on completion"
        );
        assert_eq!(f.GetCompletedValue(), 9);
        // a value already reached sets the event at once
        let e2 = CreateEventW(None, true, false, PCWSTR::null()).unwrap();
        f.SetEventOnCompletion(7, e2).unwrap();
        assert_eq!(WaitForSingleObject(e2, 0).0, 0);
        let _ = CloseHandle(e);
        let _ = CloseHandle(e2);
        // no shared fences with the switch off (VMMATE_D3D_SHARED_FENCE, on since the all-on
        // build: the shared fence tests in shared_tests.rs)
        super::shared::test_switch::FENCE.with(|c| c.set(Some(false)));
        for fl in [
            D3D11_FENCE_FLAG_SHARED,
            D3D11_FENCE_FLAG_SHARED_CROSS_ADAPTER,
        ] {
            let mut g: Option<ID3D11Fence> = None;
            assert_eq!(
                d5.CreateFence(0, fl, &mut g).unwrap_err().code(),
                E_INVALIDARG
            );
            assert!(g.is_none());
        }
        let mut g: Option<ID3D11Fence> = None;
        assert!(
            d5.OpenSharedFence(HANDLE(0x1234 as *mut c_void), &mut g)
                .is_err()
        );
        assert!(g.is_none());
    }
}

#[test]
fn default_buffers_bound_as_shader_resources_map_on_the_11_2_runtime() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    // SAFETY: plain COM calls.
    unsafe {
        let mut o = D3D11_FEATURE_DATA_D3D11_OPTIONS1::default();
        dev.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS1,
            &mut o as *mut _ as *mut c_void,
            size_of_val(&o) as u32,
        )
        .unwrap();
        assert!(o.MapOnDefaultBuffers.as_bool());
        let data: Vec<u8> = (0..64u8).collect();
        let d = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            StructureByteStride: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr() as *const c_void,
            ..Default::default()
        };
        let mut b = None;
        dev.CreateBuffer(&d, Some(&init), Some(&mut b)).unwrap();
        let b = b.unwrap();
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&b, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut m))
            .unwrap();
        let got = std::slice::from_raw_parts(m.pData as *const u8, 64);
        assert_eq!(got, &data[..]);
        ctx.Unmap(&b, 0);
        // a vertex buffer stays unmappable on the default heap
        let vb = D3D11_BUFFER_DESC {
            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
            MiscFlags: 0,
            ..d
        };
        let mut b = None;
        assert!(dev.CreateBuffer(&vb, None, Some(&mut b)).is_err());
    }
}

/// Wine d3d11 test_uav_store_immediate_constant's cs_store_int_code: `RWBuffer<int> u;
/// [numthreads(1, 1, 1)] void main() { u[0] = 42; }`.
pub(crate) const CS_STORE_42: [u32; 46] = [
    0x43425844, 0x7246d785, 0x3f4ccbd6, 0x6a7cdbc0, 0xe2b58c72, 0x00000001, 0x000000b8, 0x00000003,
    0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000, 0x00000008, 0x4e47534f,
    0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x00000064, 0x00050050, 0x00000019, 0x0100086a,
    0x0400089c, 0x0011e000, 0x00000000, 0x00003333, 0x0400009b, 0x00000001, 0x00000001, 0x00000001,
    0x0d0000a4, 0x0011e0f2, 0x00000000, 0x00004002, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
    0x00004002, 0x0000002a, 0x0000002a, 0x0000002a, 0x0000002a, 0x0100003e,
];

/// Default buffers are written by the GPU through UAVs (Dispatch, clears), which no copy
/// marks: every Map reads them back, and Unmap's upload keeps what the CPU left alone.
#[test]
fn mapped_default_buffers_see_and_keep_gpu_writes() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("mapped_default_buffers_see_and_keep_gpu_writes") {
        return;
    }
    let (dev, ctx) = device();
    // SAFETY: plain COM calls; mapped pointers used before Unmap only.
    unsafe {
        let init: Vec<u32> = (100..116).collect();
        let d = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let sd = D3D11_SUBRESOURCE_DATA {
            pSysMem: init.as_ptr() as *const c_void,
            ..Default::default()
        };
        let mut b = None;
        dev.CreateBuffer(&d, Some(&sd), Some(&mut b)).unwrap();
        let b = b.unwrap();
        let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_SINT,
            ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 16,
                    Flags: 0,
                },
            },
        };
        let mut uav = None;
        dev.CreateUnorderedAccessView(&b, Some(&ud), Some(&mut uav))
            .unwrap();
        let uav = uav.unwrap();
        let code: Vec<u8> = CS_STORE_42.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut cs = None;
        dev.CreateComputeShader(&code, None, Some(&mut cs)).unwrap();
        let cs = cs.unwrap();
        let map = |ty: D3D11_MAP| -> (Vec<u32>, *mut u32) {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&b, 0, ty, 0, Some(&mut m)).unwrap();
            let p = m.pData as *mut u32;
            (std::slice::from_raw_parts(p, 16).to_vec(), p)
        };
        // a compute shader writes element 0: Map(READ) sees it
        ctx.CSSetShader(&cs, None);
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(uav.clone())), None);
        ctx.Dispatch(1, 1, 1);
        let (got, _) = map(D3D11_MAP_READ);
        ctx.Unmap(&b, 0);
        let mut want = init.clone();
        want[0] = 42;
        assert_eq!(got, want, "Map(READ) after Dispatch");
        // a UAV clear writes every element: Map(READ_WRITE) sees it, and the CPU's one
        // element joins the GPU's others at Unmap
        ctx.ClearUnorderedAccessViewUint(&uav, &[7, 7, 7, 7]);
        let (got, p) = map(D3D11_MAP_READ_WRITE);
        assert_eq!(got, vec![7u32; 16], "Map(READ_WRITE) after a UAV clear");
        *p.add(15) = 99;
        ctx.Unmap(&b, 0);
        // the GPU writes element 0 again; Map(WRITE) without CPU writes keeps everything
        ctx.Dispatch(1, 1, 1);
        let _ = map(D3D11_MAP_WRITE);
        ctx.Unmap(&b, 0);
        let (got, _) = map(D3D11_MAP_READ);
        ctx.Unmap(&b, 0);
        let mut want = vec![7u32; 16];
        want[0] = 42;
        want[15] = 99;
        assert_eq!(got, want, "GPU and CPU writes both kept");
    }
}

/// Synchronous buffer readbacks of `dev` so far.
fn buffer_readbacks(dev: &ID3D11Device) -> u64 {
    let (gpu, _) = device_gpu(dev).unwrap();
    gpu.lock().unwrap().stats().buffer_readbacks
}

/// A mapped default buffer is read back only when the GPU may have written it since its
/// last readback (UAV writes, copies), and Map(DO_NOT_WAIT) answers WAS_STILL_DRAWING
/// instead of waiting for that readback.
#[test]
fn mapped_default_buffers_read_back_only_after_gpu_writes() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let (_, executor) = device_gpu(&dev).unwrap();
    if !executor {
        return; // the shadow is all there is
    }
    // SAFETY: plain COM calls; mapped pointers used before Unmap only.
    unsafe {
        let init: Vec<u32> = (100..116).collect();
        let d = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let sd = D3D11_SUBRESOURCE_DATA {
            pSysMem: init.as_ptr() as *const c_void,
            ..Default::default()
        };
        let mut b = None;
        dev.CreateBuffer(&d, Some(&sd), Some(&mut b)).unwrap();
        let b = b.unwrap();
        // an SRV-only twin: the GPU writes it only through copies
        let srv_desc = D3D11_BUFFER_DESC {
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            ..d
        };
        let mut s = None;
        dev.CreateBuffer(&srv_desc, Some(&sd), Some(&mut s))
            .unwrap();
        let s = s.unwrap();
        let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_SINT,
            ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 16,
                    Flags: 0,
                },
            },
        };
        let mut uav = None;
        dev.CreateUnorderedAccessView(&b, Some(&ud), Some(&mut uav))
            .unwrap();
        let uav = uav.unwrap();
        let code: Vec<u8> = CS_STORE_42.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut cs = None;
        dev.CreateComputeShader(&code, None, Some(&mut cs)).unwrap();
        let cs = cs.unwrap();
        let read = |r: &ID3D11Buffer| -> Vec<u32> {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(r, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let v = std::slice::from_raw_parts(m.pData as *const u32, 16).to_vec();
            ctx.Unmap(r, 0);
            v
        };
        // first Map of the UAV buffer: read back once (nothing known yet), then not again
        let n0 = buffer_readbacks(&dev);
        assert_eq!(read(&b), init);
        let n1 = buffer_readbacks(&dev);
        assert!(n1 <= n0 + 1, "{n0} -> {n1}");
        assert_eq!(read(&b), init);
        assert_eq!(
            buffer_readbacks(&dev),
            n1,
            "no GPU write since the last readback"
        );
        // the SRV-only buffer: never read back
        assert_eq!(read(&s), init);
        assert_eq!(
            buffer_readbacks(&dev),
            n1,
            "SRV-only buffer: the shadow is current"
        );
        // a copy into it: read back
        ctx.CopyResource(&s, &b);
        assert_eq!(read(&s), init);
        assert_eq!(buffer_readbacks(&dev), n1 + 1, "copied into: read back");
        // a dispatch writes the UAV buffer: Map(READ | DO_NOT_WAIT) answers
        // WAS_STILL_DRAWING until the GPU is there, then the data, without a synchronous
        // readback
        ctx.CSSetShader(&cs, None);
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&Some(uav.clone())), None);
        ctx.Dispatch(1, 1, 1);
        const DO_NOT_WAIT: u32 = 0x10_0000;
        let t = std::time::Instant::now();
        let mut busy = 0;
        let got = loop {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            match ctx.Map(&b, 0, D3D11_MAP_READ, DO_NOT_WAIT, Some(&mut m)) {
                Ok(()) => {
                    let v = std::slice::from_raw_parts(m.pData as *const u32, 16).to_vec();
                    ctx.Unmap(&b, 0);
                    break v;
                }
                Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    busy += 1;
                    assert!(t.elapsed().as_secs() < 10, "never ready");
                    std::thread::yield_now();
                }
                Err(e) => panic!("Map(DO_NOT_WAIT): {e:?}"),
            }
        };
        let mut want = init.clone();
        want[0] = 42;
        assert_eq!(got, want, "after {busy} WAS_STILL_DRAWING");
        assert_eq!(
            buffer_readbacks(&dev),
            n1 + 1,
            "taken from the readback issued ahead"
        );
        // nothing written since: the next Map reads the shadow
        assert_eq!(read(&b), want);
        assert_eq!(buffer_readbacks(&dev), n1 + 1);
    }
}

/// A default buffer created with `desc` and `init`.
fn buffer_with(dev: &ID3D11Device, desc: &D3D11_BUFFER_DESC, init: &[u32]) -> ID3D11Buffer {
    let sd = D3D11_SUBRESOURCE_DATA {
        pSysMem: init.as_ptr() as *const c_void,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM call; `init` outlives it.
    unsafe { dev.CreateBuffer(desc, Some(&sd), Some(&mut b)) }.unwrap();
    b.unwrap()
}

/// What the GPU holds in 64-byte buffer `b` (through a staging copy).
fn gpu_words(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, b: &ID3D11Buffer) -> Vec<u32> {
    let d = D3D11_BUFFER_DESC {
        ByteWidth: 64,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let st = buffer_with(dev, &d, &[0; 16]);
    // SAFETY: plain COM calls; the mapped pointer used before Unmap only.
    unsafe {
        ctx.CopyResource(&st, b);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
        let v = std::slice::from_raw_parts(m.pData as *const u32, 16).to_vec();
        ctx.Unmap(&st, 0);
        v
    }
}

/// A write-only mappable default buffer that a copy wrote: Map(WRITE) starts from the copy's
/// result, so Unmap's upload keeps the copied bytes the CPU left alone (both copy paths).
#[test]
fn copies_into_write_only_mapped_default_buffers_survive_map_write() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "copies_into_write_only_mapped_default_buffers_survive_map_write",
    ) {
        return;
    }
    let (dev, ctx) = device();
    // SAFETY: plain COM calls; mapped pointers used before Unmap only.
    unsafe {
        // the source: GPU-only, element 0 written by a dispatch (its CPU shadow is stale)
        let src_init: Vec<u32> = (0..16).collect();
        let sdesc = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let src = buffer_with(&dev, &sdesc, &src_init);
        let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_SINT,
            ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 16,
                    Flags: 0,
                },
            },
        };
        let mut uav = None;
        dev.CreateUnorderedAccessView(&src, Some(&ud), Some(&mut uav))
            .unwrap();
        let code: Vec<u8> = CS_STORE_42.iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut cs = None;
        dev.CreateComputeShader(&code, None, Some(&mut cs)).unwrap();
        ctx.CSSetShader(cs.as_ref(), None);
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&uav), None);
        ctx.Dispatch(1, 1, 1);
        let mut src_gpu = src_init.clone();
        src_gpu[0] = 42;
        assert_eq!(gpu_words(&dev, &ctx, &src), src_gpu);
        // the destination: default, SRV-only, CPU write access only
        let ddesc = D3D11_BUFFER_DESC {
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            ..sdesc
        };
        let write_15 = |b: &ID3D11Buffer| {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(b, 0, D3D11_MAP_WRITE, 0, Some(&mut m)).unwrap();
            *(m.pData as *mut u32).add(15) = 99;
            ctx.Unmap(b, 0);
        };
        // CopyResource
        let d1 = buffer_with(&dev, &ddesc, &[7; 16]);
        write_15(&d1); // the shadow is current before the copy
        ctx.CopyResource(&d1, &src);
        write_15(&d1);
        let mut want = src_gpu.clone();
        want[15] = 99;
        assert_eq!(gpu_words(&dev, &ctx, &d1), want, "CopyResource");
        // CopySubresourceRegion: elements 0..8 of the source to 4..12
        let d2 = buffer_with(&dev, &ddesc, &[7; 16]);
        write_15(&d2);
        let bx = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 32,
            bottom: 1,
            back: 1,
        };
        ctx.CopySubresourceRegion(&d2, 0, 16, 0, 0, &src, 0, Some(&bx));
        write_15(&d2);
        let mut want = vec![7u32; 16];
        want[4..12].copy_from_slice(&src_gpu[..8]);
        want[15] = 99;
        assert_eq!(gpu_words(&dev, &ctx, &d2), want, "CopySubresourceRegion");
    }
}

/// CopyStructureCount into a mappable default buffer (SRV-bound, no UAV): Map(READ) sees
/// the count.
#[test]
fn copy_structure_count_into_mapped_default_buffers_is_read_back() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip(
        "copy_structure_count_into_mapped_default_buffers_is_read_back",
    ) {
        return;
    }
    let (dev, ctx) = device();
    // SAFETY: plain COM calls; mapped pointers used before Unmap only.
    unsafe {
        let adesc = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: 4,
        };
        let a = buffer_with(&dev, &adesc, &[0; 16]);
        let ud = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 16,
                    Flags: D3D11_BUFFER_UAV_FLAG_APPEND.0 as u32,
                },
            },
        };
        let mut uav = None;
        dev.CreateUnorderedAccessView(&a, Some(&ud), Some(&mut uav))
            .unwrap();
        let ddesc = D3D11_BUFFER_DESC {
            ByteWidth: 64,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            StructureByteStride: 0,
        };
        let dst = buffer_with(&dev, &ddesc, &[7; 16]);
        let read = || -> Vec<u32> {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let v = std::slice::from_raw_parts(m.pData as *const u32, 16).to_vec();
            ctx.Unmap(&dst, 0);
            v
        };
        assert_eq!(read(), vec![7; 16]);
        ctx.CSSetUnorderedAccessViews(0, 1, Some(&uav), Some(&5));
        ctx.CopyStructureCount(&dst, 4, uav.as_ref());
        let mut want = vec![7u32; 16];
        want[1] = 5;
        assert_eq!(read(), want, "the count at offset 4");
    }
}

/// App-controlled input pointers and counts the windows-rs shims pass through raw: a null clear
/// color on a deferred context is ignored (as on the immediate one) and an input layout of more
/// than 32 elements is E_INVALIDARG, neither a crash nor a read past the app's array (lane
/// nullin1).
#[test]
fn null_and_oversized_inputs_are_refused_not_dereferenced() {
    let _devices = crate::com::test_devices::shared();
    let (dev, _ctx) = device();
    // SAFETY: COM calls on live objects; the null pointers and the count are what is tested
    // (the raw vtable slots take them as an app would pass them).
    unsafe {
        let d = D3D11_TEXTURE2D_DESC {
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
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
            ..Default::default()
        };
        let mut t = None;
        dev.CreateTexture2D(&d, None, Some(&mut t)).unwrap();
        let t = t.unwrap();
        let (mut rtv, mut uav) = (None, None);
        dev.CreateRenderTargetView(&t, None, Some(&mut rtv))
            .unwrap();
        dev.CreateUnorderedAccessView(&t, None, Some(&mut uav))
            .unwrap();
        let (rtv, uav) = (rtv.unwrap(), uav.unwrap());
        let mut deferred = None;
        dev.CreateDeferredContext(0, Some(&mut deferred)).unwrap();
        let deferred = deferred.unwrap();
        let vt = deferred.vtable();
        (vt.ClearRenderTargetView)(deferred.as_raw(), rtv.as_raw(), std::ptr::null());
        (vt.ClearUnorderedAccessViewUint)(deferred.as_raw(), uav.as_raw(), std::ptr::null());
        (vt.ClearUnorderedAccessViewFloat)(deferred.as_raw(), uav.as_raw(), std::ptr::null());
        let mut list = None;
        deferred.FinishCommandList(false, Some(&mut list)).unwrap();
        // 33 elements (one real one): refused before the array is read
        let e = [D3D11_INPUT_ELEMENT_DESC {
            SemanticName: windows::core::s!("POSITION"),
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            ..Default::default()
        }];
        let mut out = std::ptr::dangling_mut::<c_void>();
        let hr = (dev.vtable().CreateInputLayout)(
            dev.as_raw(),
            e.as_ptr(),
            33,
            [0u8; 4].as_ptr().cast(),
            4,
            &mut out,
        );
        assert_eq!(hr, E_INVALIDARG);
        assert!(out.is_null());
    }
}

/// UpdateSubresource with a box past the subresource's extent (right = u32::MAX, a bottom
/// below the last row, a mip's own size exceeded) or a subresource past the last updates
/// nothing: D3D11 drops the call, and the rows such a box names are not the app's data (the
/// app's 16-byte source must never be read past). An in-range box still lands.
#[test]
fn update_subresource_boxes_past_the_extent_are_dropped() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let (w, h) = (8u32, 4u32);
    let init = vec![0x11u8; (w * h * 4) as usize];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 2,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let sd = [
        D3D11_SUBRESOURCE_DATA {
            pSysMem: init.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        },
        D3D11_SUBRESOURCE_DATA {
            pSysMem: init.as_ptr().cast(),
            SysMemPitch: w * 2,
            SysMemSlicePitch: 0,
        },
    ];
    let mut t = None;
    // SAFETY: valid description, initial data for both mips, out pointer.
    unsafe { dev.CreateTexture2D(&desc, Some(sd.as_ptr()), Some(&mut t)) }.expect("texture");
    let t = t.expect("texture");
    let src = [0xeeu8; 16];
    let bx = |l, tp, r, b| D3D11_BOX {
        left: l,
        top: tp,
        front: 0,
        right: r,
        bottom: b,
        back: 1,
    };
    // SAFETY: each in-range box covers at most 4 texels of `src` at pitch 16; the others
    // must be dropped before any read.
    unsafe {
        ctx.UpdateSubresource(
            &t,
            0,
            Some(&bx(0, 0, u32::MAX, 1)),
            src.as_ptr().cast(),
            16,
            0,
        );
        ctx.UpdateSubresource(&t, 0, Some(&bx(0, 0, 1, h + 1)), src.as_ptr().cast(), 16, 0);
        ctx.UpdateSubresource(&t, 1, Some(&bx(0, 0, w, 1)), src.as_ptr().cast(), 16, 0);
        ctx.UpdateSubresource(&t, 2, None, src.as_ptr().cast(), 16, 0);
        ctx.UpdateSubresource(&t, 0, Some(&bx(4, 3, 8, 4)), src.as_ptr().cast(), 16, 0);
    }
    let sdesc = D3D11_TEXTURE2D_DESC {
        MipLevels: 1,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..desc
    };
    let mut s = None;
    // SAFETY: valid description, out pointer.
    unsafe { dev.CreateTexture2D(&sdesc, None, Some(&mut s)) }.expect("staging");
    let s = s.expect("staging");
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: live resources; mip 0 of both is w x h; mapped for reading, unmapped below.
    unsafe {
        ctx.CopySubresourceRegion(&s, 0, 0, 0, 0, &t, 0, None);
        ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .expect("map");
        for y in 0..h {
            let row = std::slice::from_raw_parts(
                (m.pData as *const u8).add((y * m.RowPitch) as usize),
                (w * 4) as usize,
            );
            for x in 0..w {
                let want = if y == 3 && x >= 4 { 0xee } else { 0x11 };
                assert_eq!(row[(x * 4) as usize], want, "texel {x},{y}");
            }
        }
        ctx.Unmap(&s, 0);
    }
}

/// UpdateSubresource of a staging texture at a box with left = 0 lands at column 0 of its
/// CPU copy (the shadow a Map reads): the column offset is texels x bytes, not a row pitch
/// (which is at least one block).
#[test]
fn update_subresource_box_at_column_zero_lands_there_in_the_shadow() {
    let _devices = crate::com::test_devices::shared();
    let (dev, ctx) = device();
    let (w, h) = (8u32, 2u32);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: valid description, out pointer.
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t)) }.expect("staging");
    let t = t.expect("staging");
    let src = [0x7au8; 8];
    let b = D3D11_BOX {
        left: 0,
        top: 1,
        front: 0,
        right: 2,
        bottom: 2,
        back: 1,
    };
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the box is 2 texels of `src`; mapped for reading, unmapped below.
    unsafe {
        ctx.UpdateSubresource(&t, 0, Some(&b), src.as_ptr().cast(), 8, 0);
        ctx.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .expect("map");
        let row = std::slice::from_raw_parts(
            (m.pData as *const u8).add(m.RowPitch as usize),
            (w * 4) as usize,
        );
        assert_eq!(&row[..8], &[0x7a; 8], "texels 0..2 of row 1");
        assert_eq!(&row[8..12], &[0; 4], "texel 2 untouched");
        ctx.Unmap(&t, 0);
    }
}

/// VMMATE_D3D12_RASTER off (the default): D3D11's PS stencil ref and VS array index
/// answers stay FALSE (docs/designs/d3d12-raster.md).
#[test]
fn raster_answers_stay_false_with_the_switch_off() {
    if crate::com::hostcaps::raster() {
        eprintln!("raster_answers_stay_false_with_the_switch_off: skipped: VMMATE_D3D12_RASTER=1");
        return;
    }
    let (dev, _ctx) = device();
    let mut o2 = D3D11_FEATURE_DATA_D3D11_OPTIONS2::default();
    let mut o3 = D3D11_FEATURE_DATA_D3D11_OPTIONS3::default();
    // SAFETY: plain COM calls with structs of the sizes passed.
    unsafe {
        dev.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS2,
            &mut o2 as *mut _ as *mut c_void,
            size_of_val(&o2) as u32,
        )
        .unwrap();
        dev.CheckFeatureSupport(
            D3D11_FEATURE_D3D11_OPTIONS3,
            &mut o3 as *mut _ as *mut c_void,
            size_of_val(&o3) as u32,
        )
        .unwrap();
    }
    assert!(!o2.PSSpecifiedStencilRefSupported.as_bool());
    assert!(!o2.ROVsSupported.as_bool());
    assert!(!o3.VPAndRTArrayIndexFromAnyShaderFeedingRasterizer.as_bool());
}
