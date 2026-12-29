use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use crate::guest::Arena;

const ESP: u32 = 0x13_0000;
const DESC: u32 = 0x13_0100;
const FULL: u32 = 0x13_0200;
const OUT: u32 = 0x13_0300;
const OUT2: u32 = 0x13_0310;
const RO: u32 = 0x13_0400;
const BUF: u32 = 0x13_1000;
const BAD: u32 = 0x13_8000;

fn id_of(iface: &str, name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

fn words(g: &Arena, at: u32, w: &[u32]) {
    let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(at, &b);
}

fn stack(g: &Arena, words: &[u32]) {
    let b: Vec<u8> = [0xdead_beef]
        .iter()
        .chain(words)
        .flat_map(|x| x.to_le_bytes())
        .collect();
    g.poke(ESP, &b);
}

fn invoke(w: &World, iface: &str, name: &str, args: &[u32]) -> Res {
    let id = id_of(iface, name);
    stack(&w.g, args);
    call(w.t, &w.g, id, ESP, handler_for(id))
}

fn make_swapchain(w: &World) -> (crate::device::Created, crate::dxgi::Created, u32) {
    let dev = w.device();
    let f = dxgi::factory_create(w.t, &w.g, &w.slab, 0).unwrap();
    words(
        &w.g,
        DESC,
        &[
            64,
            32,
            28,
            0,
            1,
            0,
            0x20,
            2,
            0,
            swapchain::effect::FLIP_DISCARD,
            0,
            0,
        ],
    );
    words(&w.g, FULL, &[60, 1, 1, 2, 1]);
    assert_eq!(
        swapchain::create_swap_chain_for_hwnd(
            w.t,
            &w.g,
            f.factory,
            dev.device_face,
            0x1040,
            DESC,
            FULL,
            0,
            OUT,
        ),
        Ok(hr::S_OK)
    );
    (dev, f, w.g.peek_u32(OUT))
}

fn make_buffer(w: &World, dev_face: u32) -> u32 {
    words(&w.g, DESC, &[64, 0, 0x1, 0, 0, 0]);
    assert_eq!(
        invoke(w, "ID3D11Device", "CreateBuffer", &[dev_face, DESC, 0, OUT]),
        Ok(hr::S_OK)
    );
    w.g.peek_u32(OUT)
}

#[test]
fn every_method_fits_the_argument_buffer() {
    assert!(METHODS.iter().all(|m| m.pop <= 64));
}

#[test]
fn every_row_names_a_contract_method() {
    let served = METHODS
        .iter()
        .filter(|m| handler::<Arena>(m.iface, m.name).is_some())
        .count();
    assert!(served >= 15, "{served}");
    assert!(handler_for::<Arena>(id_of("ID3D11Device", "CreateBuffer")).is_some());
    assert!(handler_for::<Arena>(u16::MAX).is_none());
}

#[test]
fn a_stale_this_fails_by_return_type() {
    let w = World::new();
    stack(&w.g, &[0x12_3450, 0, 0, 0]);
    let id = id_of("ID3D11Device", "CreateBuffer");
    assert_eq!(
        call(w.t, &w.g, id, ESP, handler_for(id)).unwrap(),
        hr::E_INVALIDARG
    );
    let id = id_of("ID3D11DeviceChild", "GetDevice");
    assert_eq!(call(w.t, &w.g, id, ESP, handler_for(id)).unwrap(), 0);
}

#[test]
fn a_call_reaches_its_handler_with_its_arguments() {
    let w = World::new();
    let c = w.device();
    let (_, child) = w.child(c.device);
    stack(&w.g, &[child, 0x13_0100]);
    let id = id_of("ID3D11DeviceChild", "GetDevice");
    assert_eq!(call(w.t, &w.g, id, ESP, handler_for(id)).unwrap(), 0);
    assert_eq!(w.g.peek_u32(0x13_0100), c.device_face);
}

#[test]
fn an_unserved_method_is_not_implemented() {
    let w = World::new();
    let c = w.device();
    stack(&w.g, &[c.device_face, 0, 0, 0, 0, 0, 0, 0]);
    let id = id_of("ID3D11Device", "CreateClassLinkage");
    assert_eq!(call(w.t, &w.g, id, ESP, None).unwrap(), hr::E_NOTIMPL);
}
#[test]
fn every_row_reads_only_its_own_arguments() {
    let w = World::new();
    let c = w.device();
    for (id, m) in METHODS.iter().enumerate() {
        let Some(h) = handler::<Arena>(m.iface, m.name) else {
            continue;
        };
        if m.name == "Release" {
            continue;
        }
        let mut words = vec![0u32; usize::from(m.pop / 4)];
        words[0] = c.device_face;
        stack(&w.g, &words);
        let _ = call(w.t, &w.g, id as u16, ESP, Some(h));
    }
    assert!(w.t.peek(c.device).is_some());
}

#[test]
fn dispatch_device_get_adapter_and_get_parent() {
    let w = World::new();
    let c = w.device();
    let dxgi_dev = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice", "GetAdapter", &[dxgi_dev, 0]),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        invoke(&w, "IDXGIDevice", "GetAdapter", &[dxgi_dev, OUT]),
        Ok(hr::S_OK)
    );
    let a = w.g.peek_u32(OUT);
    assert_eq!(
        w.t.peek(Handle(w.g.peek_u32(a + 8))).map(|p| p.kind),
        Some(Kind::Adapter)
    );
    let iid = dxgi::guid_bytes(0x2411e7e1_12ac_4ccf_bd14_9798e8534dc0);
    w.g.poke(BUF, &iid);
    assert_eq!(
        invoke(&w, "IDXGIObject", "GetParent", &[dxgi_dev, BUF, OUT2]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT2), a);
    assert_eq!(w.count(a), 3);
}

#[test]
fn dispatch_swapchain_get_fullscreen_desc() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetFullscreenDesc", &[sc, 0]),
        Ok(hr::E_INVALIDARG)
    );
    let r = invoke(&w, "IDXGISwapChain1", "GetFullscreenDesc", &[sc, BUF]);
    if vmmate_switches::GAMMA.on() {
        assert_eq!(r, Ok(hr::S_OK));
        let got: Vec<u32> = (0..5).map(|i| w.g.peek_u32(BUF + 4 * i)).collect();
        assert_eq!(got, [60, 1, 1, 2, 1]);
        assert_eq!(
            invoke(&w, "IDXGISwapChain", "SetFullscreenState", &[sc, 1, 0]),
            Ok(hr::S_OK)
        );
        assert_eq!(
            invoke(&w, "IDXGISwapChain1", "GetFullscreenDesc", &[sc, BUF]),
            Ok(hr::S_OK)
        );
        assert_eq!(w.g.peek_u32(BUF + 16), 0, "Windowed follows fullscreen");
    } else {
        assert_eq!(r, Ok(hr::E_NOTIMPL));
    }
}

#[test]
fn dispatch_swapchain_set_background_color() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "SetBackgroundColor", &[sc, 0]),
        Ok(hr::E_INVALIDARG)
    );
    w.g.unmap(BAD, 0x1000);
    assert!(matches!(
        invoke(&w, "IDXGISwapChain1", "SetBackgroundColor", &[sc, BAD]),
        Err(Stop::Av(_))
    ));
    let rgba = [0.25f32, 0.5, 0.75, 1.0].map(f32::to_bits);
    words(&w.g, BUF, &rgba);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "SetBackgroundColor", &[sc, BUF]),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_swapchain_get_background_color() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetBackgroundColor", &[sc, 0]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    words(&w.g, BUF, &[0xffff_ffff; 4]);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetBackgroundColor", &[sc, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (0..4)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [0; 4]
    );
    let rgba = [1.0f32, 0.25, 0.5, 0.75].map(f32::to_bits);
    words(&w.g, BUF + 0x20, &rgba);
    assert_eq!(
        invoke(
            &w,
            "IDXGISwapChain1",
            "SetBackgroundColor",
            &[sc, BUF + 0x20]
        ),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetBackgroundColor", &[sc, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (0..4)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        rgba
    );
}

#[test]
fn dispatch_swapchain_set_rotation() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "SetRotation", &[sc, 0]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "SetRotation", &[sc, 1]),
        Ok(hr::S_OK)
    );
    for bad in [2, 3, 4] {
        assert_eq!(
            invoke(&w, "IDXGISwapChain1", "SetRotation", &[sc, bad]),
            Ok(hr::DXGI_ERROR_INVALID_CALL)
        );
    }
}

#[test]
fn dispatch_swapchain_get_rotation() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetRotation", &[sc, 0]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetRotation", &[sc, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 1);
}

#[test]
fn dispatch_swapchain_set_source_size() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    for (sw, sh) in [(0, 16), (16, 0), (65, 32), (64, 33)] {
        assert_eq!(
            invoke(&w, "IDXGISwapChain2", "SetSourceSize", &[sc, sw, sh]),
            Ok(hr::E_INVALIDARG)
        );
    }
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "SetSourceSize", &[sc, 40, 20]),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_swapchain_get_source_size() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "GetSourceSize", &[sc, 0, OUT2]),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "GetSourceSize", &[sc, OUT, 0]),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "GetSourceSize", &[sc, OUT, OUT2]),
        Ok(hr::S_OK)
    );
    assert_eq!((w.g.peek_u32(OUT), w.g.peek_u32(OUT2)), (64, 32));
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "SetSourceSize", &[sc, 32, 16]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "GetSourceSize", &[sc, OUT, OUT2]),
        Ok(hr::S_OK)
    );
    assert_eq!((w.g.peek_u32(OUT), w.g.peek_u32(OUT2)), (32, 16));
}

#[test]
fn dispatch_swapchain_set_matrix_transform() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "SetMatrixTransform", &[sc, BUF]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
}

#[test]
fn dispatch_swapchain_get_matrix_transform() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain2", "GetMatrixTransform", &[sc, BUF]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
}

#[test]
fn dispatch_swapchain_check_color_space_support() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain3", "CheckColorSpaceSupport", &[sc, 0, 0]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        invoke(
            &w,
            "IDXGISwapChain3",
            "CheckColorSpaceSupport",
            &[sc, 0, OUT]
        ),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 1);
    assert_eq!(
        invoke(
            &w,
            "IDXGISwapChain3",
            "CheckColorSpaceSupport",
            &[sc, 12, OUT]
        ),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
}

#[test]
fn dispatch_swapchain_set_color_space1() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain3", "SetColorSpace1", &[sc, 0]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain3", "SetColorSpace1", &[sc, 12]),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn dispatch_swapchain_resize_buffers1() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(
            &w,
            "IDXGISwapChain3",
            "ResizeBuffers1",
            &[sc, 3, 128, 96, 87, 0, 0, 0],
        ),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGISwapChain1", "GetDesc1", &[sc, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (
            w.g.peek_u32(BUF),
            w.g.peek_u32(BUF + 4),
            w.g.peek_u32(BUF + 8),
            w.g.peek_u32(BUF + 28),
        ),
        (128, 96, 87, 3)
    );
}

#[test]
fn dispatch_swapchain_set_hdr_meta_data() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain4", "SetHDRMetaData", &[sc, 1, 0, 0]),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_device_set_gpu_thread_priority() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice",
            "SetGPUThreadPriority",
            &[c.device_face + 16, (-2i32) as u32],
        ),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_device_get_gpu_thread_priority() {
    let w = World::new();
    let c = w.device();
    let d = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice", "GetGPUThreadPriority", &[d, 0]),
        Ok(hr::E_INVALIDARG)
    );
    words(&w.g, OUT, &[7]);
    assert_eq!(
        invoke(&w, "IDXGIDevice", "GetGPUThreadPriority", &[d, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
}

#[test]
fn dispatch_device_offer_resources() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice2",
            "OfferResources",
            &[c.device_face + 16, 1, 0, 1],
        ),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_device_reclaim_resources() {
    let w = World::new();
    let c = w.device();
    let d = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice2", "ReclaimResources", &[d, 4, 0, 0]),
        Ok(hr::S_OK)
    );
    words(&w.g, BUF, &[1, 2, 3, 4]);
    assert_eq!(
        invoke(&w, "IDXGIDevice2", "ReclaimResources", &[d, 3, 0, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (0..4)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [0, 0, 0, 4]
    );
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice2",
            "ReclaimResources",
            &[d, 0x4000_0001, 0, BUF],
        ),
        Ok(hr::E_INVALIDARG),
        "checked byte-count overflow"
    );
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice2",
            "ReclaimResources",
            &[d, 4, 0, 0xffff_fff8],
        ),
        Ok(hr::E_INVALIDARG),
        "wraps past 32-bit address space"
    );
    w.g.protect(RO, 4);
    assert!(matches!(
        invoke(&w, "IDXGIDevice2", "ReclaimResources", &[d, 1, 0, RO]),
        Err(Stop::Av(f)) if f.write
    ));
}

#[test]
fn dispatch_device_trim() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        invoke(&w, "IDXGIDevice3", "Trim", &[c.device_face + 16]),
        Ok(0)
    );
}

#[test]
fn dispatch_device_offer_resources1() {
    let w = World::new();
    let c = w.device();
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice4",
            "OfferResources1",
            &[c.device_face + 16, 1, 0, 1, 0],
        ),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_device_reclaim_resources1() {
    let w = World::new();
    let c = w.device();
    let d = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice4", "ReclaimResources1", &[d, 2, 0, 0]),
        Ok(hr::S_OK)
    );
    words(&w.g, BUF, &[9, 9, 9]);
    assert_eq!(
        invoke(&w, "IDXGIDevice4", "ReclaimResources1", &[d, 2, 0, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (0..3)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [0, 0, 9]
    );
}

#[test]
fn dispatch_resource_set_eviction_priority() {
    let w = World::new();
    let c = w.device();
    let b = make_buffer(&w, c.device_face);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Resource",
            "SetEvictionPriority",
            &[b, 0x7800_0000]
        ),
        Ok(0)
    );
}

#[test]
fn dispatch_resource_get_eviction_priority() {
    let w = World::new();
    let c = w.device();
    let b = make_buffer(&w, c.device_face);
    assert_eq!(
        invoke(&w, "ID3D11Resource", "GetEvictionPriority", &[b]),
        Ok(0)
    );
}

#[test]
fn dispatch_dxgi_resource_set_eviction_priority() {
    let w = World::new();
    let c = w.device();
    let r = make_buffer(&w, c.device_face) + 16;
    assert_eq!(
        invoke(
            &w,
            "IDXGIResource",
            "SetEvictionPriority",
            &[r, 0x5000_0000]
        ),
        Ok(hr::S_OK)
    );
}

#[test]
fn dispatch_dxgi_resource_get_eviction_priority() {
    let w = World::new();
    let c = w.device();
    let r = make_buffer(&w, c.device_face) + 16;
    assert_eq!(
        invoke(&w, "IDXGIResource", "GetEvictionPriority", &[r, 0]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        invoke(&w, "IDXGIResource", "GetEvictionPriority", &[r, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), common::DXGI_RESOURCE_PRIORITY_NORMAL);
}

#[test]
fn dispatch_annotation_begin_event() {
    let w = World::new();
    let c = w.device();
    let ann = c.context.unwrap().1 + 16;
    assert_eq!(
        invoke(&w, "ID3DUserDefinedAnnotation", "BeginEvent", &[ann, 0]),
        Ok(u32::MAX)
    );
}

#[test]
fn dispatch_annotation_end_event() {
    let w = World::new();
    let c = w.device();
    let ann = c.context.unwrap().1 + 16;
    assert_eq!(
        invoke(&w, "ID3DUserDefinedAnnotation", "EndEvent", &[ann]),
        Ok(u32::MAX)
    );
}

#[test]
fn dispatch_annotation_set_marker() {
    let w = World::new();
    let c = w.device();
    let ann = c.context.unwrap().1 + 16;
    assert_eq!(
        invoke(&w, "ID3DUserDefinedAnnotation", "SetMarker", &[ann, 0]),
        Ok(0)
    );
}

#[test]
fn dispatch_annotation_get_status() {
    let w = World::new();
    let c = w.device();
    let ann = c.context.unwrap().1 + 16;
    assert_eq!(
        invoke(&w, "ID3DUserDefinedAnnotation", "GetStatus", &[ann]),
        Ok(0)
    );
}

#[test]
fn dispatch_create_texture2d1() {
    let w = World::new();
    let c = w.device();
    // D3D11_TEXTURE2D_DESC1: 11 words of DESC + TextureLayout
    words(&w.g, DESC, &[16, 8, 1, 1, 28, 1, 0, 0, 0x8, 0, 0, 1]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture2D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::E_INVALIDARG),
        "non-UNDEFINED TextureLayout is refused"
    );
    words(&w.g, DESC, &[16, 8, 1, 1, 28, 1, 0, 0, 0x8, 0, 0, 0]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture2D1",
            &[c.device_face, DESC, 0, 0],
        ),
        Ok(hr::S_FALSE),
        "validation only"
    );
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture2D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    assert_eq!(
        w.t.peek(Handle(w.g.peek_u32(face + 8))).map(|p| p.kind),
        Some(Kind::Texture2D)
    );
}

#[test]
fn dispatch_create_texture3d1() {
    let w = World::new();
    let c = w.device();
    // D3D11_TEXTURE3D_DESC1: 9 words of DESC + TextureLayout
    words(&w.g, DESC, &[4, 4, 4, 1, 28, 0, 0x8, 0, 0, 2]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture3D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::E_INVALIDARG),
        "non-UNDEFINED TextureLayout is refused"
    );
    words(&w.g, DESC, &[4, 4, 4, 1, 28, 0, 0x8, 0, 0, 0]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture3D1",
            &[c.device_face, DESC, 0, 0],
        ),
        Ok(hr::S_FALSE)
    );
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture3D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    assert_eq!(
        w.t.peek(Handle(w.g.peek_u32(face + 8))).map(|p| p.kind),
        Some(Kind::Texture3D)
    );
}

#[test]
fn dispatch_device_set_maximum_frame_latency() {
    let w = World::new();
    let c = w.device();
    let d = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "SetMaximumFrameLatency", &[d, 0]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice1",
            "SetMaximumFrameLatency",
            &[d, swapchain::MAX_FRAME_LATENCY],
        ),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(
            &w,
            "IDXGIDevice1",
            "SetMaximumFrameLatency",
            &[d, swapchain::MAX_FRAME_LATENCY + 1],
        ),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
}

#[test]
fn dispatch_device_get_maximum_frame_latency() {
    let w = World::new();
    let c = w.device();
    let d = c.device_face + 16;
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "GetMaximumFrameLatency", &[d, 0]),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "GetMaximumFrameLatency", &[d, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), swapchain::DEFAULT_MAX_LATENCY);
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "SetMaximumFrameLatency", &[d, 5]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "GetMaximumFrameLatency", &[d, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), 5);
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "SetMaximumFrameLatency", &[d, 0]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        invoke(&w, "IDXGIDevice1", "GetMaximumFrameLatency", &[d, OUT]),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), swapchain::DEFAULT_MAX_LATENCY);
}

#[test]
fn dispatch_dxgi_surface_get_desc() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[32, 16, 1, 1, 28, 1, 0, 0, 0x20, 0, 0]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device",
            "CreateTexture2D",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::S_OK)
    );
    // Texture2D faces: [ID3D11Texture2D1, IDXGIResource1, IDXGISurface1]
    let surf = w.g.peek_u32(OUT) + 32;
    assert_eq!(
        invoke(&w, "IDXGISurface", "GetDesc", &[surf, 0]),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        invoke(&w, "IDXGISurface", "GetDesc", &[surf, BUF]),
        Ok(hr::S_OK)
    );
    assert_eq!(
        (0..5)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [32, 16, 28, 1, 0]
    );
    // A buffer does not expose IDXGISurface
    let b = make_buffer(&w, c.device_face);
    assert_eq!(
        invoke(&w, "IDXGISurface", "GetDesc", &[b, BUF]),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn dispatch_texture2d1_get_desc1() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[16, 8, 1, 1, 28, 1, 0, 0, 0x8, 0, 0, 0]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture2D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::S_OK)
    );
    let tex = w.g.peek_u32(OUT);
    assert_eq!(invoke(&w, "ID3D11Texture2D1", "GetDesc1", &[tex, 0]), Ok(0));
    words(&w.g, BUF, &[0xffff_ffff; 12]);
    assert_eq!(
        invoke(&w, "ID3D11Texture2D1", "GetDesc1", &[tex, BUF]),
        Ok(0)
    );
    assert_eq!(
        (0..12)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [16, 8, 1, 1, 28, 1, 0, 0, 0x8, 0, 0, 0]
    );
}

#[test]
fn dispatch_texture3d1_get_desc1() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[4, 8, 2, 1, 28, 0, 0x8, 0, 0, 0]);
    assert_eq!(
        invoke(
            &w,
            "ID3D11Device3",
            "CreateTexture3D1",
            &[c.device_face, DESC, 0, OUT],
        ),
        Ok(hr::S_OK)
    );
    let tex = w.g.peek_u32(OUT);
    assert_eq!(invoke(&w, "ID3D11Texture3D1", "GetDesc1", &[tex, 0]), Ok(0));
    words(&w.g, BUF, &[0xffff_ffff; 10]);
    assert_eq!(
        invoke(&w, "ID3D11Texture3D1", "GetDesc1", &[tex, BUF]),
        Ok(0)
    );
    assert_eq!(
        (0..10)
            .map(|i| w.g.peek_u32(BUF + 4 * i))
            .collect::<Vec<_>>(),
        [4, 8, 2, 1, 28, 0, 0x8, 0, 0, 0]
    );
}

#[test]
fn dispatch_swapchain_get_current_back_buffer_index() {
    let w = World::new();
    let (_, _, sc) = make_swapchain(&w);
    assert_eq!(
        invoke(&w, "IDXGISwapChain3", "GetCurrentBackBufferIndex", &[sc]),
        Ok(0)
    );
}

#[test]
fn dispatch_command_list_get_context_flags() {
    let w = World::new();
    let c = w.device();
    let cl = {
        let mut guard = crate::device::lock_of(w.t, c.device).unwrap().unwrap();
        crate::device::add_child(
            &w.g,
            &mut guard,
            Kind::CommandList,
            crate::objects::Obj::CommandList(Box::default()),
            0,
        )
        .unwrap()
        .1
        .first
    };
    assert_eq!(
        invoke(&w, "ID3D11CommandList", "GetContextFlags", &[cl]),
        Ok(0)
    );
}

#[test]
fn unhandled_d3d11_and_dxgi_methods_match_expected_list() {
    let actual: Vec<(&str, &str)> = METHODS
        .iter()
        .filter(|m| m.id < FIRST9)
        .filter(|m| {
            handler::<Arena>(m.iface, m.name).is_none()
                && crate::ctx::methods::handler::<Arena>(m.id).is_none()
        })
        .map(|m| (m.iface, m.name))
        .collect();
    let expected: &[(&str, &str)] = &[
        ("IDXGIOutput", "TakeOwnership"),
        ("IDXGIOutput", "ReleaseOwnership"),
        ("IDXGIOutput", "SetDisplaySurface"),
        ("IDXGIOutput", "GetDisplaySurfaceData"),
        ("IDXGIOutput1", "GetDisplaySurfaceData1"),
        ("IDXGISwapChain", "ResizeTarget"),
        ("IDXGISwapChain1", "GetCoreWindow"),
        ("IDXGISwapChain1", "IsTemporaryMonoSupported"),
        ("IDXGISwapChain1", "GetRestrictToOutput"),
        ("ID3D11Device", "CreateClassLinkage"),
        ("ID3D11Device", "OpenSharedResource"),
        ("ID3D11Device1", "OpenSharedResource1"),
        ("ID3D11Device1", "OpenSharedResourceByName"),
        ("ID3D11Device5", "OpenSharedFence"),
        ("ID3D11Device5", "CreateFence"),
        ("IDXGIDevice", "CreateSurface"),
        ("IDXGIDevice", "QueryResourceResidency"),
        ("IDXGIDevice2", "EnqueueSetEvent"),
        ("ID3D11DeviceContext", "GetResourceMinLOD"),
        ("ID3D11DeviceContext4", "Signal"),
        ("ID3D11DeviceContext4", "Wait"),
        ("IDXGIResource", "GetSharedHandle"),
        ("IDXGIResource1", "CreateSubresourceSurface"),
        ("IDXGIResource1", "CreateSharedHandle"),
        ("IDXGISurface", "Map"),
        ("IDXGISurface", "Unmap"),
        ("IDXGISurface1", "GetDC"),
        ("IDXGISurface1", "ReleaseDC"),
        ("ID3D11Fence", "CreateSharedHandle"),
        ("ID3D11Fence", "GetCompletedValue"),
        ("ID3D11Fence", "SetEventOnCompletion"),
    ];
    assert_eq!(actual, expected);
}
