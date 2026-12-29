//! VMMATE_D3D11_CAPS (docs/designs/d3d11-caps.md, crate::d3d11caps) under Wine
//! (scripts/d3d-wine-tests.py): the answers per mode, and the methods behind the raised ones
//! (ClearView, deferred-context discards, NO_OVERWRITE maps, default textures with CPU
//! access) as the clears, uploads and discards they ask of the recorder. No GPU executor is
//! needed: the host-dependent answers (CopyWithOverlap, typed UAV loads) stay FALSE without
//! a hello, and the Mac's engine runs the same tests with one.

use super::release_tests::device;
use super::*;
use crate::recorder::TestOp;
use vmmate_gpucmd::cmd::Box3;

/// A device (and its immediate context) with `VMMATE_D3D11_CAPS=next` whatever the
/// environment says.
fn next_device() -> (ID3D11Device, ID3D11DeviceContext) {
    let (d, c) = device();
    let dev = d.cast_object_ref::<Device>().expect("our device");
    dev.caps11_next.store(true, Ordering::SeqCst);
    (d, c)
}

fn current_device() -> (ID3D11Device, ID3D11DeviceContext) {
    let (d, c) = device();
    let dev = d.cast_object_ref::<Device>().expect("our device");
    dev.caps11_next.store(false, Ordering::SeqCst);
    (d, c)
}

/// The clears, uploads and discards `f` makes the immediate context's recorder do.
/// Command lists replay from their closures (`VMMATE_D3D11_DEFERRED_PAR` mode 0) while held:
/// [`recorded`] sees the immediate context's own calls, and a spliced chunk's were recorded on
/// its own recorder (deferred_par_tests.rs compares the spliced effects with the replayed ones).
/// The mode is process-wide: the pin holds the devices' exclusive lock (`test_devices`), so no
/// other deferred test runs in it; the pinning test takes no `shared()` itself.
pub(super) struct ReplayLists(
    #[allow(dead_code, reason = "held for the pin's lifetime")]
    std::sync::RwLockWriteGuard<'static, ()>,
);

impl ReplayLists {
    pub(super) fn pin() -> ReplayLists {
        let devices = crate::com::test_devices::exclusive();
        super::deferred::par::TEST_MODE.store(1, Ordering::SeqCst);
        ReplayLists(devices)
    }
}

impl Drop for ReplayLists {
    fn drop(&mut self) {
        super::deferred::par::TEST_MODE.store(0, Ordering::SeqCst);
    }
}

fn recorded(c: &ID3D11DeviceContext, f: impl FnOnce()) -> Vec<TestOp> {
    let cx = c.cast_object_ref::<Context>().expect("our context");
    cx.gpu.lock().unwrap().test_ops.clear();
    f();
    std::mem::take(&mut cx.gpu.lock().unwrap().test_ops)
}

fn feature<T: Default>(d: &ID3D11Device, f: D3D11_FEATURE) -> T {
    let mut t = T::default();
    // SAFETY: a struct of the feature's type and size.
    unsafe { d.CheckFeatureSupport(f, (&mut t as *mut T).cast(), size_of::<T>() as u32) }
        .expect("CheckFeatureSupport");
    t
}

fn texture(
    d: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    usage: D3D11_USAGE,
    bind: u32,
    cpu: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: a valid description, no initial data.
    unsafe { d.CreateTexture2D(&desc, None, Some(&mut t)) }?;
    Ok(t.expect("texture"))
}

fn rtv(d: &ID3D11Device, t: &ID3D11Texture2D) -> ID3D11RenderTargetView {
    let mut v = None;
    // SAFETY: a render-target texture, the default view.
    unsafe { d.CreateRenderTargetView(t, None, Some(&mut v)) }.expect("rtv");
    v.expect("rtv")
}

fn id(r: &impl Interface) -> u32 {
    resource_info(&r.cast::<ID3D11Resource>().expect("resource")).id
}

const RT: u32 = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
const RW: u32 = (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32;

#[test]
fn feature_answers_follow_the_switch() {
    for next in [false, true] {
        let (d, _c) = if next {
            next_device()
        } else {
            current_device()
        };
        let o: D3D11_FEATURE_DATA_D3D11_OPTIONS = feature(&d, D3D11_FEATURE_D3D11_OPTIONS);
        assert!(o.ConstantBufferOffsetting.as_bool() && o.ConstantBufferPartialUpdate.as_bool());
        assert_eq!(o.MapNoOverwriteOnDynamicConstantBuffer.as_bool(), next);
        assert_eq!(o.MapNoOverwriteOnDynamicBufferSRV.as_bool(), next);
        assert_eq!(o.DiscardAPIsSeenByDriver.as_bool(), next);
        assert_eq!(o.ClearView.as_bool(), next);
        // kept FALSE (contract rows), and host answers without a hello
        assert!(!o.FlagsForUpdateAndCopySeenByDriver.as_bool());
        assert!(!o.OutputMergerLogicOp.as_bool() && !o.SAD4ShaderInstructions.as_bool());
        let hello = d
            .cast_object_ref::<Device>()
            .ok()
            .and_then(|dev| rec(&dev.gpu, |r| r.gpu_hello()).flatten());
        if hello.is_none() {
            assert!(!o.CopyWithOverlap.as_bool());
        }
        let t: D3D11_FEATURE_DATA_THREADING = feature(&d, D3D11_FEATURE_THREADING);
        assert!(t.DriverConcurrentCreates.as_bool());
        // TRUE also while deferred contexts record on the calling thread (VMMATE_D3D11_DEFERRED_PAR)
        assert_eq!(
            t.DriverCommandLists.as_bool(),
            next || super::deferred::par::env_mode() != 0
        );
        let o2: D3D11_FEATURE_DATA_D3D11_OPTIONS2 = feature(&d, D3D11_FEATURE_D3D11_OPTIONS2);
        // SAFETY: plain COM call.
        let fl11 = unsafe { d.GetFeatureLevel() }.0 >= D3D_FEATURE_LEVEL_11_0.0;
        assert_eq!(o2.MapOnDefaultTextures.as_bool(), next && fl11);
        assert!(!o2.UnifiedMemoryArchitecture.as_bool());
        if hello.is_none() {
            assert!(!o2.TypedUAVLoadAdditionalFormats.as_bool());
            let mut f = D3D11_FEATURE_DATA_FORMAT_SUPPORT2 {
                InFormat: DXGI_FORMAT_R8G8B8A8_UNORM,
                OutFormatSupport2: 0,
            };
            // SAFETY: the struct and its size.
            unsafe {
                d.CheckFeatureSupport(
                    D3D11_FEATURE_FORMAT_SUPPORT2,
                    (&mut f as *mut D3D11_FEATURE_DATA_FORMAT_SUPPORT2).cast(),
                    size_of::<D3D11_FEATURE_DATA_FORMAT_SUPPORT2>() as u32,
                )
            }
            .expect("FORMAT_SUPPORT2");
            assert_eq!(f.OutFormatSupport2 & crate::d3d11caps::UAV_TYPED_LOAD, 0);
        }
    }
}

/// NO_OVERWRITE on a dynamic constant buffer and a dynamic SRV buffer (the D3D11.1 ring):
/// accepted, the same memory each time (no rename), earlier appends kept, across frames.
#[test]
fn no_overwrite_appends_on_dynamic_constant_and_srv_buffers() {
    let (d, c) = next_device();
    for (bind, misc) in [
        (D3D11_BIND_CONSTANT_BUFFER.0 as u32, 0),
        (
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        ),
    ] {
        for size in [4096u32, 65536] {
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: size,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: bind,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: misc,
                StructureByteStride: 0,
            };
            let mut b = None;
            // SAFETY: a valid description.
            unsafe { d.CreateBuffer(&desc, None, Some(&mut b)) }.expect("buffer");
            let b = b.expect("buffer");
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: plain COM calls; each map's memory holds ByteWidth bytes.
            unsafe {
                c.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                    .expect("discard");
                let base = m.pData as *mut u8;
                base.write_bytes(0, size as usize);
                c.Unmap(&b, 0);
                for frame in 0..2u8 {
                    for k in 0..4usize {
                        c.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                            .expect("no overwrite");
                        assert_eq!(
                            m.pData as *mut u8, base,
                            "renamed (bind {bind:#x} size {size})"
                        );
                        let p = base.add(k * 256 + usize::from(frame) * 1024);
                        p.write_bytes(k as u8 + 1 + frame * 8, 256);
                        c.Unmap(&b, 0);
                    }
                    // every append so far is still there
                    for f in 0..=frame {
                        for k in 0..4usize {
                            let v = *base.add(k * 256 + usize::from(f) * 1024);
                            assert_eq!(v, k as u8 + 1 + f * 8, "frame {f} append {k}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn clear_view_clears_whole_views_and_rectangles() {
    let (d, c) = next_device();
    let c1: ID3D11DeviceContext1 = c.cast().expect("context1");
    let t = texture(
        &d,
        8,
        8,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        D3D11_USAGE_DEFAULT,
        RT,
        0,
    )
    .expect("texture");
    let v = rtv(&d, &t);
    let (tid, vid) = (id(&t), id_of!(Rtv, Some(&v)));
    let red = [1.0f32, 0.0, 0.0, 1.0];
    // SAFETY: plain COM calls on live objects.
    unsafe {
        // no rectangles, or one covering the view (after clamping): a whole clear
        assert_eq!(
            recorded(&c, || c1.ClearView(&v, &red, None)),
            [TestOp::ClearRtv(vid, red)]
        );
        let cover = [RECT {
            left: -4,
            top: -1,
            right: 100,
            bottom: 8,
        }];
        assert_eq!(
            recorded(&c, || c1.ClearView(&v, &red, Some(&cover))),
            [TestOp::ClearRtv(vid, red)]
        );
        // rectangles: ordered after earlier clears, one upload each, clamped; empty dropped
        let rects = [
            RECT {
                left: 2,
                top: 2,
                right: 4,
                bottom: 4,
            },
            RECT {
                left: 6,
                top: 7,
                right: 12,
                bottom: 12,
            },
            RECT {
                left: 3,
                top: 3,
                right: 3,
                bottom: 5,
            },
        ];
        let texel = [255u8, 0, 0, 255];
        let four: Vec<u8> = texel.iter().copied().cycle().take(16).collect();
        let b = |l, t, r, bo| {
            Some(Box3 {
                left: l,
                top: t,
                front: 0,
                right: r,
                bottom: bo,
                back: 1,
            })
        };
        assert_eq!(
            recorded(&c, || c1.ClearView(&v, &red, Some(&rects))),
            [
                TestOp::Ordered,
                TestOp::Update(tid, 0, b(2, 2, 4, 4), four.clone()),
                TestOp::Update(tid, 0, b(6, 7, 8, 8), four[..8].to_vec()),
            ]
        );
        // the view's format decides the texel: BGRA swaps red and blue
        let tb = texture(
            &d,
            4,
            4,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            RT,
            0,
        )
        .expect("bgra");
        let vb = rtv(&d, &tb);
        let one = [RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        }];
        assert_eq!(
            recorded(&c, || c1.ClearView(&vb, &red, Some(&one))),
            [
                TestOp::Ordered,
                TestOp::Update(id(&tb), 0, b(0, 0, 1, 1), vec![0, 0, 255, 255])
            ]
        );
        // an integer UAV: the whole view clears with the colour as integers
        let tu = texture(
            &d,
            4,
            4,
            DXGI_FORMAT_R32_UINT,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            0,
        )
        .expect("uav texture");
        let mut u = None;
        d.CreateUnorderedAccessView(&tu, None, Some(&mut u))
            .expect("uav");
        let u = u.expect("uav");
        let uid = id_of!(Uav, Some(&u));
        assert_eq!(
            recorded(&c, || c1.ClearView(&u, &[7.9, 2.0, -1.0, 1e10], None)),
            [TestOp::ClearUav(uid, false, [7, 2, 0, u32::MAX])]
        );
    }
}

#[test]
fn clear_view_drops_invalid_calls() {
    let (d, c) = next_device();
    let c1: ID3D11DeviceContext1 = c.cast().expect("context1");
    let t = texture(
        &d,
        8,
        8,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        D3D11_USAGE_DEFAULT,
        RT,
        0,
    )
    .expect("texture");
    let v = rtv(&d, &t);
    let red = [1.0f32, 0.0, 0.0, 1.0];
    // SAFETY: plain COM calls on live objects; the raw vtable call passes what an app may.
    unsafe {
        let outside = [RECT {
            left: 9,
            top: 0,
            right: 12,
            bottom: 4,
        }];
        assert_eq!(recorded(&c, || c1.ClearView(&v, &red, Some(&outside))), []);
        // a count with no rectangles, and no colour
        let vt = Interface::vtable(&c1);
        let raw = c1.as_raw();
        assert_eq!(
            recorded(&c, || (vt.ClearView)(
                raw,
                v.as_raw(),
                red.as_ptr(),
                std::ptr::null(),
                2
            )),
            []
        );
        assert_eq!(
            recorded(&c, || (vt.ClearView)(
                raw,
                v.as_raw(),
                std::ptr::null(),
                std::ptr::null(),
                0
            )),
            []
        );
        // depth-stencil views (ClearViewAlsoSupportsDepthOnlyFormats is FALSE)
        let td = texture(
            &d,
            8,
            8,
            DXGI_FORMAT_D32_FLOAT,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_DEPTH_STENCIL.0 as u32,
            0,
        )
        .expect("depth");
        let mut dsv = None;
        d.CreateDepthStencilView(&td, None, Some(&mut dsv))
            .expect("dsv");
        let dsv = dsv.expect("dsv");
        assert_eq!(recorded(&c, || c1.ClearView(&dsv, &red, None)), []);
    }
    // off: not implemented, as before
    let (d, c) = current_device();
    let c1: ID3D11DeviceContext1 = c.cast().expect("context1");
    let t = texture(
        &d,
        8,
        8,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        D3D11_USAGE_DEFAULT,
        RT,
        0,
    )
    .expect("texture");
    let v = rtv(&d, &t);
    // SAFETY: as above.
    assert_eq!(recorded(&c, || unsafe { c1.ClearView(&v, &red, None) }), []);
}

/// Deferred contexts record discards and ClearView (next) and the immediate context replays
/// them in order; off, they are dropped as before.
#[test]
fn deferred_discards_and_clear_view_replay_in_order() {
    let _replay = ReplayLists::pin();
    for next in [true, false] {
        let (d, c) = if next {
            next_device()
        } else {
            current_device()
        };
        let t = texture(
            &d,
            8,
            8,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            RT,
            0,
        )
        .expect("texture");
        let v = rtv(&d, &t);
        let (tid, vid) = (id(&t), id_of!(Rtv, Some(&v)));
        let red = [1.0f32, 0.0, 0.0, 1.0];
        // SAFETY: plain COM calls on live objects.
        unsafe {
            let mut dc = None;
            d.CreateDeferredContext(0, Some(&mut dc)).expect("deferred");
            let dc: ID3D11DeviceContext1 = dc.expect("deferred").cast().expect("deferred1");
            dc.DiscardResource(&t);
            dc.ClearView(&v, &red, None);
            dc.DiscardView(&v);
            dc.DiscardView1(
                &v,
                Some(&[RECT {
                    left: 0,
                    top: 0,
                    right: 1,
                    bottom: 1,
                }]),
            );
            let mut list = None;
            dc.FinishCommandList(false, Some(&mut list)).expect("list");
            let list = list.expect("list");
            let ops = recorded(&c, || c.ExecuteCommandList(&list, true));
            let want = if next {
                // DiscardView1 with rectangles keeps the contents (sends nothing)
                vec![
                    TestOp::Discard(tid),
                    TestOp::ClearRtv(vid, red),
                    TestOp::Discard(vid),
                ]
            } else {
                vec![]
            };
            assert_eq!(ops, want, "next {next}");
        }
    }
}

/// MapOnDefaultTextures: a default SRV texture with CPU access is created (next, FL 11_0),
/// maps with a null pointer, takes WriteToSubresource and gives it back through
/// ReadFromSubresource; Unmap uploads it. Off, or on a staging texture, the null map and
/// the creation are refused as before.
#[test]
fn default_textures_map_null_and_take_write_and_read() {
    let srv = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    let (d, _c) = current_device();
    assert!(
        texture(
            &d,
            4,
            4,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            srv,
            RW
        )
        .is_err()
    );
    let (d, c) = next_device();
    // SAFETY: plain COM call.
    if unsafe { d.GetFeatureLevel() }.0 < D3D_FEATURE_LEVEL_11_0.0 {
        return;
    }
    let t = texture(
        &d,
        4,
        4,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        D3D11_USAGE_DEFAULT,
        srv,
        RW,
    )
    .expect("default texture with CPU access");
    // render targets, depth and dynamic textures keep the old rules
    assert!(
        texture(
            &d,
            4,
            4,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D11_USAGE_DEFAULT,
            RT,
            RW
        )
        .is_err()
    );
    let d3: ID3D11Device3 = d.cast().expect("device3");
    let src: Vec<u8> = (0u8..16).collect(); // 2x2 texels, row pitch 8
    let b = D3D11_BOX {
        left: 1,
        top: 1,
        front: 0,
        right: 3,
        bottom: 3,
        back: 1,
    };
    // SAFETY: plain COM calls; the app buffers hold the box's rows at the given pitches.
    unsafe {
        // not mapped: an implicit map, write and unmap (as Wine)
        d3.WriteToSubresource(&t, 0, Some(&b), src.as_ptr().cast(), 8, 16);
        c.Map(&t, 0, D3D11_MAP_READ_WRITE, 0, None)
            .expect("map with a null pointer");
        d3.WriteToSubresource(&t, 0, Some(&b), src.as_ptr().cast(), 8, 16);
        let mut back = vec![0u8; 16];
        d3.ReadFromSubresource(back.as_mut_ptr().cast(), 8, 16, &t, 0, Some(&b));
        assert_eq!(back, src);
        // a box off the subresource reads nothing
        let mut none = vec![0xaau8; 16];
        let bad = D3D11_BOX { right: 5, ..b };
        d3.ReadFromSubresource(none.as_mut_ptr().cast(), 8, 16, &t, 0, Some(&bad));
        assert_eq!(none, [0xaa; 16]);
        let ops = recorded(&c, || c.Unmap(&t, 0));
        assert!(
            matches!(ops.as_slice(), [TestOp::Update(i, 0, None, _)] if *i == id(&t)),
            "{ops:?}"
        );
        // the texels landed at (1,1)..(3,3): a pointer map sees them (no executor: the
        // shadow; with one, the GPU's copy read back)
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&t, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
        let row1 = std::slice::from_raw_parts((m.pData as *const u8).add(m.RowPitch as usize), 16);
        assert_eq!(&row1[4..12], &src[..8]);
        c.Unmap(&t, 0);
        // a staging texture never maps with a null pointer
        let st = texture(
            &d,
            4,
            4,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D11_USAGE_STAGING,
            0,
            RW,
        )
        .expect("staging");
        assert!(c.Map(&st, 0, D3D11_MAP_READ, 0, None).is_err());
    }
}

/// ClearView's rectangles on UAVs: a texture view uploads the texel per rectangle, a typed
/// buffer view the elements left..right from its first element.
#[test]
fn clear_view_rectangles_on_uavs() {
    let (d, c) = next_device();
    let c1: ID3D11DeviceContext1 = c.cast().expect("context1");
    let uav_bind = D3D11_BIND_UNORDERED_ACCESS.0 as u32;
    let t = texture(
        &d,
        8,
        8,
        DXGI_FORMAT_R32_FLOAT,
        D3D11_USAGE_DEFAULT,
        uav_bind,
        0,
    )
    .expect("texture");
    let half = 0.5f32.to_le_bytes().to_vec();
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let mut u = None;
        d.CreateUnorderedAccessView(&t, None, Some(&mut u))
            .expect("uav");
        let u = u.expect("uav");
        let r = [RECT {
            left: 1,
            top: 1,
            right: 3,
            bottom: 2,
        }];
        let b = Box3 {
            left: 1,
            top: 1,
            front: 0,
            right: 3,
            bottom: 2,
            back: 1,
        };
        let both: Vec<u8> = half.iter().chain(&half).copied().collect();
        assert_eq!(
            recorded(&c, || c1.ClearView(&u, &[0.5, 0.0, 0.0, 0.0], Some(&r))),
            [TestOp::Ordered, TestOp::Update(id(&t), 0, Some(b), both)]
        );
        // a typed buffer view of elements 8..72 of an R32_UINT buffer
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 512,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: uav_bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut buf = None;
        d.CreateBuffer(&desc, None, Some(&mut buf)).expect("buffer");
        let buf = buf.expect("buffer");
        let mut vd = D3D11_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
            ..Default::default()
        };
        vd.Anonymous.Buffer = D3D11_BUFFER_UAV {
            FirstElement: 8,
            NumElements: 64,
            Flags: 0,
        };
        let mut bu = None;
        d.CreateUnorderedAccessView(&buf, Some(&vd), Some(&mut bu))
            .expect("buffer uav");
        let bu = bu.expect("buffer uav");
        let r = [RECT {
            left: 4,
            top: 0,
            right: 6,
            bottom: 1,
        }];
        let nine: Vec<u8> = [9u32, 9].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(
            recorded(&c, || c1.ClearView(&bu, &[9.0, 0.0, 0.0, 0.0], Some(&r))),
            [
                TestOp::Ordered,
                TestOp::UpdateBuffer(id(&buf), (8 + 4) * 4, nine)
            ]
        );
    }
}

/// Write/ReadFromSubresource on a subresource other than 0 (the map's own buffer), and a
/// Write refused on a READ map.
#[test]
fn default_texture_write_and_read_on_a_mip_and_by_map_type() {
    let (d, c) = next_device();
    // SAFETY: plain COM call.
    if unsafe { d.GetFeatureLevel() }.0 < D3D_FEATURE_LEVEL_11_0.0 {
        return;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 4,
        Height: 4,
        MipLevels: 2,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: RW,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: a valid description.
    unsafe { d.CreateTexture2D(&desc, None, Some(&mut t)) }.expect("texture");
    let t = t.expect("texture");
    let d3: ID3D11Device3 = d.cast().expect("device3");
    let src: Vec<u8> = (1u8..=16).collect(); // mip 1: 2x2 texels, row pitch 8
    // SAFETY: plain COM calls; the buffers hold the rows at the given pitches.
    unsafe {
        c.Map(&t, 1, D3D11_MAP_WRITE, 0, None).expect("map mip 1");
        // a null-pointer WRITE map: each box goes to the GPU at once, in stream order
        let whole = Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 2,
            bottom: 2,
            back: 1,
        };
        assert_eq!(
            recorded(&c, || d3.WriteToSubresource(
                &t,
                1,
                None,
                src.as_ptr().cast(),
                8,
                16
            )),
            [
                TestOp::Ordered,
                TestOp::Update(id(&t), 1, Some(whole), src.clone())
            ]
        );
        // a WRITE map does not read
        let mut back = vec![0u8; 16];
        d3.ReadFromSubresource(back.as_mut_ptr().cast(), 8, 16, &t, 1, None);
        assert_eq!(back, [0; 16]);
        // and Unmap uploads nothing more
        assert_eq!(recorded(&c, || c.Unmap(&t, 1)), []);
        // without a map: an implicit WRITE map uploads the box alone, READ reads it back
        let b = D3D11_BOX {
            left: 1,
            top: 0,
            front: 0,
            right: 2,
            bottom: 1,
            back: 1,
        };
        let one = [9u8, 8, 7, 6];
        let bx = Box3 {
            left: 1,
            top: 0,
            front: 0,
            right: 2,
            bottom: 1,
            back: 1,
        };
        assert_eq!(
            recorded(&c, || d3.WriteToSubresource(
                &t,
                1,
                Some(&b),
                one.as_ptr().cast(),
                4,
                4
            )),
            [
                TestOp::Ordered,
                TestOp::Update(id(&t), 1, Some(bx), one.to_vec())
            ]
        );
        // READ: reads, never writes
        c.Map(&t, 0, D3D11_MAP_READ, 0, None).expect("map read");
        let junk = [0xeeu8; 64];
        d3.WriteToSubresource(&t, 0, None, junk.as_ptr().cast(), 16, 64);
        let mut all = vec![0u8; 64];
        d3.ReadFromSubresource(all.as_mut_ptr().cast(), 16, 64, &t, 0, None);
        assert!(all.iter().all(|&b| b != 0xee), "a READ map took a write");
        assert_eq!(recorded(&c, || c.Unmap(&t, 0)), []);
    }
}

/// The D3D11.1 constant-buffer ring on a deferred context (next): a NO_OVERWRITE map
/// starts from what the list's last Unmap left (earlier slots kept, not zeros), needs an
/// earlier DISCARD in the list, and replays only the bytes it changed.
#[test]
fn deferred_no_overwrite_ring_keeps_earlier_slots() {
    let (d, c) = next_device();
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 65536,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    // SAFETY: plain COM calls; every map's memory holds ByteWidth bytes.
    unsafe {
        let mut b = None;
        d.CreateBuffer(&desc, None, Some(&mut b)).expect("buffer");
        let b = b.expect("buffer");
        let mut dc = None;
        d.CreateDeferredContext(0, Some(&mut dc)).expect("deferred");
        let dc = dc.expect("deferred");
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // no DISCARD before it in this list
        assert!(
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .is_err()
        );
        dc.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("discard");
        (m.pData as *mut u8).write_bytes(1, 256);
        dc.Unmap(&b, 0);
        for slot in 1..4usize {
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .expect("no overwrite");
            let p = m.pData as *mut u8;
            for s in 0..slot {
                assert_eq!(
                    *p.add(s * 256),
                    s as u8 + 1,
                    "slot {s} lost before slot {slot}"
                );
            }
            p.add(slot * 256).write_bytes(slot as u8 + 1, 256);
            dc.Unmap(&b, 0);
        }
        let mut list = None;
        dc.FinishCommandList(false, Some(&mut list)).expect("list");
        let list = list.expect("list");
        // an immediate DISCARD between recording and execution; the replay brings back
        // every slot the list wrote (DISCARD whole, then each NO_OVERWRITE's own bytes)
        c.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("immediate");
        c.Unmap(&b, 0);
        let ops = recorded(&c, || c.ExecuteCommandList(&list, false));
        c.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
            .expect("after");
        let p = m.pData as *const u8;
        for s in 0..4usize {
            assert_eq!(
                *p.add(s * 256),
                s as u8 + 1,
                "slot {s} after the replay ({ops:?})"
            );
            assert_eq!(*p.add(s * 256 + 255), s as u8 + 1);
        }
        (p as *mut u8).add(9 * 256).write_bytes(0x99, 256);
        c.Unmap(&b, 0);
        // the next list starts over: NO_OVERWRITE first is refused again
        assert!(
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .is_err()
        );
        // the next list: DISCARD, then one NO_OVERWRITE append
        dc.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("discard 2");
        dc.Unmap(&b, 0);
        dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
            .expect("append");
        (m.pData as *mut u8).add(10 * 256).write_bytes(0xaa, 256);
        dc.Unmap(&b, 0);
        let mut list2 = None;
        dc.FinishCommandList(false, Some(&mut list2))
            .expect("list 2");
        let list2 = list2.expect("list 2");
        c.ExecuteCommandList(&list2, false);
        c.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
            .expect("after 2");
        assert_eq!(*(m.pData as *const u8).add(10 * 256), 0xaa);
        c.Unmap(&b, 0);
    }
}

/// Whole-view ClearView of 3D and buffer render-target views and 3D UAVs clears; their
/// rectangles are a listed gap (nothing).
#[test]
fn clear_view_whole_views_of_every_dimension() {
    let (d, c) = next_device();
    let c1: ID3D11DeviceContext1 = c.cast().expect("context1");
    let red = [1.0f32, 0.0, 0.0, 1.0];
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let desc = D3D11_TEXTURE3D_DESC {
            Width: 4,
            Height: 4,
            Depth: 4,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_UNORDERED_ACCESS.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut t = None;
        d.CreateTexture3D(&desc, None, Some(&mut t)).expect("3d");
        let t = t.expect("3d");
        let mut v = None;
        d.CreateRenderTargetView(&t, None, Some(&mut v))
            .expect("3d rtv");
        let v = v.expect("3d rtv");
        let vid = id_of!(Rtv, Some(&v));
        assert_eq!(
            recorded(&c, || c1.ClearView(&v, &red, None)),
            [TestOp::ClearRtv(vid, red)]
        );
        let part = [RECT {
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
        }];
        assert_eq!(recorded(&c, || c1.ClearView(&v, &red, Some(&part))), []);
        let mut u = None;
        d.CreateUnorderedAccessView(&t, None, Some(&mut u))
            .expect("3d uav");
        let u = u.expect("3d uav");
        let uid = id_of!(Uav, Some(&u));
        assert_eq!(
            recorded(&c, || c1.ClearView(&u, &red, None)),
            [TestOp::ClearUav(uid, true, red.map(f32::to_bits))]
        );
        assert_eq!(recorded(&c, || c1.ClearView(&u, &red, Some(&part))), []);
    }
}

fn dynamic_buffer(d: &ID3D11Device, size: u32) -> ID3D11Buffer {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut b = None;
    // SAFETY: a valid description.
    unsafe { d.CreateBuffer(&desc, None, Some(&mut b)) }.expect("buffer");
    b.expect("buffer")
}

fn deferred(d: &ID3D11Device) -> ID3D11DeviceContext {
    let mut dc = None;
    // SAFETY: plain COM call.
    unsafe { d.CreateDeferredContext(0, Some(&mut dc)) }.expect("deferred");
    dc.expect("deferred")
}

fn finish(dc: &ID3D11DeviceContext) -> ID3D11CommandList {
    let mut l = None;
    // SAFETY: plain COM call.
    unsafe { dc.FinishCommandList(false, Some(&mut l)) }.expect("list");
    l.expect("list")
}

/// The deferred NO_OVERWRITE buffer fix holds with the switch off too (a vertex ring), and
/// a list executed twice brings back the same bytes both times.
#[test]
fn deferred_vertex_ring_without_the_switch_and_executed_twice() {
    for next in [false, true] {
        let (d, c) = if next {
            next_device()
        } else {
            current_device()
        };
        let b = dynamic_buffer(&d, 4096);
        let dc = deferred(&d);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: plain COM calls; every map's memory holds ByteWidth bytes.
        unsafe {
            assert!(
                dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                    .is_err()
            );
            dc.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                .expect("discard");
            (m.pData as *mut u8).write_bytes(1, 512);
            dc.Unmap(&b, 0);
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .expect("append");
            assert_eq!(
                *(m.pData as *const u8),
                1,
                "next {next}: the append saw zeros"
            );
            (m.pData as *mut u8).add(512).write_bytes(2, 512);
            dc.Unmap(&b, 0);
            let list = finish(&dc);
            for run in 0..2 {
                c.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                    .expect("immediate");
                (m.pData as *mut u8).write_bytes(0x77, 4096);
                c.Unmap(&b, 0);
                c.ExecuteCommandList(&list, false);
                c.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                    .expect("read");
                let p = m.pData as *const u8;
                assert_eq!((*p, *p.add(511)), (1, 1), "next {next} run {run}");
                assert_eq!((*p.add(512), *p.add(1023)), (2, 2), "next {next} run {run}");
                c.Unmap(&b, 0);
            }
        }
    }
}

/// NO_OVERWRITE on a deferred texture map is refused under next (zeros as before off).
#[test]
fn deferred_no_overwrite_on_textures_is_refused_under_next() {
    for next in [false, true] {
        let (d, _c) = if next {
            next_device()
        } else {
            current_device()
        };
        let t = texture(
            &d,
            4,
            4,
            DXGI_FORMAT_R8G8B8A8_UNORM,
            D3D11_USAGE_DYNAMIC,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            D3D11_CPU_ACCESS_WRITE.0 as u32,
        )
        .expect("dynamic texture");
        let dc = deferred(&d);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: plain COM calls.
        unsafe {
            dc.Map(&t, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                .expect("discard");
            dc.Unmap(&t, 0);
            let r = dc.Map(&t, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m));
            assert_eq!(r.is_err(), next, "next {next}");
            if r.is_ok() {
                dc.Unmap(&t, 0);
            }
        }
    }
}

/// The list's kept bytes reset when a nested list runs (it may DISCARD the buffer) and at
/// FinishCommandList, where a map still open is dropped: NO_OVERWRITE needs a new DISCARD.
#[test]
fn deferred_rings_reset_on_nested_lists_and_open_maps() {
    let (d, _c) = current_device();
    let b = dynamic_buffer(&d, 4096);
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: plain COM calls.
    unsafe {
        let inner_dc = deferred(&d);
        inner_dc
            .Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("inner");
        inner_dc.Unmap(&b, 0);
        let inner = finish(&inner_dc);
        let dc = deferred(&d);
        dc.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("discard");
        dc.Unmap(&b, 0);
        dc.ExecuteCommandList(&inner, false);
        assert!(
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .is_err(),
            "kept bytes survived a nested list"
        );
        // a map open at Finish: its Unmap afterwards seeds nothing
        dc.Map(&b, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
            .expect("open");
        let _ = finish(&dc);
        dc.Unmap(&b, 0);
        assert!(
            dc.Map(&b, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, Some(&mut m))
                .is_err(),
            "a map open at Finish seeded the next list"
        );
        let empty = finish(&dc);
        drop(empty);
    }
}
