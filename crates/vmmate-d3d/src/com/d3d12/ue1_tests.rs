//! Block UE1 (VMMATE_D3D12_NYI2): placement alignment by D3D12's rules, render target and depth
//! views of every texture dimension, OpenExistingHeapFromAddress. The answers with the switch
//! off stay today's (checked here beside the new ones).

use super::objects::D12Device;
use super::ue1::*;
use super::*;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE,
    VirtualAlloc, VirtualFree,
};

fn tex(w: u64, h: u32, format: DXGI_FORMAT, align: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: align,
        Width: w,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn buf(w: u64, align: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: align,
        Width: w,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn msaa(mut d: D3D12_RESOURCE_DESC) -> D3D12_RESOURCE_DESC {
    d.SampleDesc.Count = 4;
    d.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    d
}

/// D3D12_RESOURCE_DESC::Alignment's rules (the D3D12 docs, vkd3d-proton's tests on Windows).
#[test]
fn placement_alignment_follows_d3d12_rules() {
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    // buffers: 64 KiB, and only 0 or 64 KiB may be asked
    assert_eq!(placement_alignment(&buf(100, 0)), Some(DEFAULT_ALIGN));
    assert_eq!(
        placement_alignment(&buf(100, DEFAULT_ALIGN)),
        Some(DEFAULT_ALIGN)
    );
    assert_eq!(placement_alignment(&buf(100, SMALL_ALIGN)), None);
    assert_eq!(placement_alignment(&buf(100, 256)), None);
    // textures: 64 KiB by default, 4 MiB for MSAA
    assert_eq!(
        placement_alignment(&tex(4096, 4096, rgba, 0)),
        Some(DEFAULT_ALIGN)
    );
    assert_eq!(
        placement_alignment(&msaa(tex(64, 64, rgba, 0))),
        Some(MSAA_ALIGN)
    );
    assert_eq!(
        placement_alignment(&msaa(tex(64, 64, rgba, DEFAULT_ALIGN))),
        Some(DEFAULT_ALIGN)
    );
    assert_eq!(
        placement_alignment(&msaa(tex(64, 64, rgba, MSAA_ALIGN))),
        Some(MSAA_ALIGN)
    );
    assert_eq!(
        placement_alignment(&tex(64, 64, rgba, MSAA_ALIGN)),
        None,
        "4 MiB needs MSAA"
    );
    assert_eq!(placement_alignment(&tex(64, 64, rgba, 8192)), None);
    // small textures may ask 4 KiB when the top level's slice is at most 64 KiB, and get it
    // (as on Windows; UE2: UE asserts on a larger answer)
    assert_eq!(
        placement_alignment(&tex(128, 128, rgba, SMALL_ALIGN)),
        Some(SMALL_ALIGN)
    );
    assert_eq!(
        placement_alignment(&tex(129, 128, rgba, SMALL_ALIGN)),
        None,
        "66048 bytes"
    );
    // the plain slice size, as Windows estimates it: thin and 1D textures are small too
    assert!(small_texture(&tex(4096, 1, rgba, SMALL_ALIGN)));
    assert!(small_texture(&tex(
        16384,
        1,
        DXGI_FORMAT_R8_UNORM,
        SMALL_ALIGN
    )));
    assert!(!small_texture(&tex(16385, 1, rgba, SMALL_ALIGN)));
    let mut one_d = tex(4096, 1, rgba, SMALL_ALIGN);
    one_d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE1D;
    assert!(small_texture(&one_d));
    assert!(
        !small_texture(&tex(u64::MAX, u32::MAX, rgba, SMALL_ALIGN)),
        "no overflow"
    );
    assert_eq!(placement_alignment(&tex(256, 256, rgba, SMALL_ALIGN)), None);
    let mut rt = tex(16, 16, rgba, SMALL_ALIGN);
    rt.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    assert_eq!(
        placement_alignment(&rt),
        None,
        "render targets are never small"
    );
    let mut layout = tex(16, 16, rgba, SMALL_ALIGN);
    layout.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE;
    assert_eq!(placement_alignment(&layout), None);
    // BC1 (8 bytes per 4x4 block): 256x256 texels are 32 KiB
    let bc1 = tex(256, 256, DXGI_FORMAT_BC1_UNORM, SMALL_ALIGN);
    assert_eq!(placement_alignment(&bc1), Some(SMALL_ALIGN));
    assert!(small_texture(&tex(
        256,
        512,
        DXGI_FORMAT_BC1_UNORM,
        SMALL_ALIGN
    )));
    assert_eq!(
        placement_alignment(&tex(1024, 512, DXGI_FORMAT_BC1_UNORM, SMALL_ALIGN)),
        None
    );
    // array slices and 3D depth do not count (Windows estimates one slice)
    let mut arr = tex(128, 128, rgba, SMALL_ALIGN);
    arr.DepthOrArraySize = 64;
    assert_eq!(placement_alignment(&arr), Some(SMALL_ALIGN));
    // 96-bit formats: their linear size too
    assert!(small_texture(&tex(
        64,
        64,
        DXGI_FORMAT_R32G32B32_FLOAT,
        SMALL_ALIGN
    )));
    assert!(!small_texture(&tex(
        128,
        64,
        DXGI_FORMAT_R32G32B32_FLOAT,
        SMALL_ALIGN
    )));
}

/// GetResourceAllocationInfo: today's answers unchanged with the switch off; D3D12's with it.
#[test]
fn allocation_info_by_mode() {
    let rgba = DXGI_FORMAT_R8G8B8A8_UNORM;
    let small = tex(64, 64, rgba, SMALL_ALIGN);
    let big_small = tex(1024, 1024, rgba, SMALL_ALIGN);
    let ms = msaa(tex(256, 256, rgba, 0));
    let null = std::ptr::null_mut();

    // off: the requested alignment echoed per resource, at least 64 KiB overall
    let cur = allocation_info_in(&[small], null, false);
    assert_eq!(cur.Alignment, DEFAULT_ALIGN);
    let cur = allocation_info_in(&[big_small], null, false);
    assert_eq!(cur.Alignment, DEFAULT_ALIGN);
    assert_ne!(cur.SizeInBytes, u64::MAX, "today: granted");
    assert_eq!(
        allocation_info_in(&[ms], null, false).Alignment,
        DEFAULT_ALIGN
    );

    // on: small granted 4 KiB with a 4 KiB-multiple size, not-small refused as the runtime
    // does, MSAA 4 MiB
    let s = allocation_info_in(&[small], null, true);
    assert_eq!(s.Alignment, SMALL_ALIGN);
    assert_eq!(s.SizeInBytes, 64 * 64 * 4, "one 16 KiB level");
    let r = allocation_info_in(&[big_small], null, true);
    assert_eq!((r.SizeInBytes, r.Alignment), (u64::MAX, DEFAULT_ALIGN));
    let m = allocation_info_in(&[ms], null, true);
    assert_eq!(m.Alignment, MSAA_ALIGN);
    assert!(m.SizeInBytes.is_multiple_of(MSAA_ALIGN));
    let r = allocation_info_in(&[ms, big_small], null, true);
    assert_eq!((r.SizeInBytes, r.Alignment), (u64::MAX, MSAA_ALIGN));
    assert_eq!(
        allocation_info_in(&[buf(100, 256)], null, true).SizeInBytes,
        u64::MAX,
        "buffers take 0 or 64 KiB"
    );
    assert_eq!(
        allocation_info_in(&[buf(u64::MAX, 0)], null, true).SizeInBytes,
        u64::MAX,
        "an impossible buffer is refused, not wrapped"
    );

    // on, several: each placed at its own alignment, the whole at the largest
    let mut info1 = [D3D12_RESOURCE_ALLOCATION_INFO1::default(); 3];
    let descs = [small, buf(70_000, 0), small];
    let all = allocation_info_in(&descs, info1.as_mut_ptr(), true);
    assert_eq!(all.Alignment, DEFAULT_ALIGN);
    assert_eq!(info1[0].Offset, 0);
    assert_eq!(info1[0].Alignment, SMALL_ALIGN);
    assert_eq!(info1[2].Alignment, SMALL_ALIGN);
    assert!(info1[2].Offset.is_multiple_of(SMALL_ALIGN));
    assert!(
        info1[1].Offset.is_multiple_of(DEFAULT_ALIGN) && info1[1].Offset >= info1[0].SizeInBytes
    );
    assert!(info1[2].Offset >= info1[1].Offset + info1[1].SizeInBytes);
    assert!(all.SizeInBytes >= info1[2].Offset + info1[2].SizeInBytes);

    // the log names only answers that are not the plain default
    assert!(plain_allocation(
        &[buf(100, 0)],
        &allocation_info_in(&[buf(100, 0)], null, true)
    ));
    assert!(!plain_allocation(&[small], &s));
    assert!(!plain_allocation(&[ms], &m));
}

fn rtv(dim: D3D12_RTV_DIMENSION) -> D3D12_RENDER_TARGET_VIEW_DESC {
    D3D12_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        ViewDimension: dim,
        ..Default::default()
    }
}

/// The RTV dimensions D3D11 has: 2D, 2D arrays and MSAA in both modes; 1D, 1D arrays, MSAA
/// arrays and 3D W slices only with the switch; buffers in neither.
#[test]
fn render_target_view_dimensions_by_mode() {
    let mut v3 = rtv(D3D12_RTV_DIMENSION_TEXTURE3D);
    v3.Anonymous.Texture3D = D3D12_TEX3D_RTV {
        MipSlice: 1,
        FirstWSlice: 2,
        WSize: u32::MAX,
    };
    assert!(rtv_desc11(&v3, false).is_none());
    let d = rtv_desc11(&v3, true).expect("3D");
    assert_eq!(d.ViewDimension, D3D11_RTV_DIMENSION_TEXTURE3D);
    assert_eq!(d.Format, DXGI_FORMAT_R16G16B16A16_FLOAT);
    // SAFETY: the member ViewDimension names.
    let t = unsafe { d.Anonymous.Texture3D };
    assert_eq!((t.MipSlice, t.FirstWSlice, t.WSize), (1, 2, u32::MAX));

    let mut ma = rtv(D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY);
    ma.Anonymous.Texture2DMSArray = D3D12_TEX2DMS_ARRAY_RTV {
        FirstArraySlice: 3,
        ArraySize: 2,
    };
    assert!(rtv_desc11(&ma, false).is_none());
    // SAFETY: as above.
    let t = unsafe {
        rtv_desc11(&ma, true)
            .expect("MS array")
            .Anonymous
            .Texture2DMSArray
    };
    assert_eq!((t.FirstArraySlice, t.ArraySize), (3, 2));

    let mut a1 = rtv(D3D12_RTV_DIMENSION_TEXTURE1DARRAY);
    a1.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_RTV {
        MipSlice: 2,
        FirstArraySlice: 1,
        ArraySize: 4,
    };
    // SAFETY: as above.
    let t = unsafe {
        rtv_desc11(&a1, true)
            .expect("1D array")
            .Anonymous
            .Texture1DArray
    };
    assert_eq!((t.MipSlice, t.FirstArraySlice, t.ArraySize), (2, 1, 4));
    let mut t1 = rtv(D3D12_RTV_DIMENSION_TEXTURE1D);
    t1.Anonymous.Texture1D = D3D12_TEX1D_RTV { MipSlice: 3 };
    assert!(rtv_desc11(&t1, false).is_none());
    // SAFETY: as above.
    assert_eq!(
        unsafe {
            rtv_desc11(&t1, true)
                .expect("1D")
                .Anonymous
                .Texture1D
                .MipSlice
        },
        3
    );

    let mut t2 = rtv(D3D12_RTV_DIMENSION_TEXTURE2DARRAY);
    t2.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_RTV {
        MipSlice: 1,
        FirstArraySlice: 5,
        ArraySize: 1,
        PlaneSlice: 0,
    };
    for more in [false, true] {
        let d = rtv_desc11(&t2, more).expect("2D array in both modes");
        // SAFETY: as above.
        let t = unsafe { d.Anonymous.Texture2DArray };
        assert_eq!((t.MipSlice, t.FirstArraySlice, t.ArraySize), (1, 5, 1));
        assert!(rtv_desc11(&rtv(D3D12_RTV_DIMENSION_BUFFER), more).is_none());
        assert!(rtv_desc11(&rtv(D3D12_RTV_DIMENSION_TEXTURE2DMS), more).is_some());
    }

    // the refusal names the view
    let s = rtv_text(&v3);
    assert!(
        s.contains("format 10") && s.contains("dimension 8") && s.contains("wslices 2+-1"),
        "{s}"
    );
    assert!(rtv_text(&ma).contains("slices 3+2"));
}

/// DSV dimensions: 1D, 1D arrays and MSAA arrays only with the switch.
#[test]
fn depth_view_dimensions_by_mode() {
    let mut d = D3D12_DEPTH_STENCIL_VIEW_DESC {
        Format: DXGI_FORMAT_D32_FLOAT,
        ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DMSARRAY,
        Flags: D3D12_DSV_FLAG_READ_ONLY_DEPTH,
        ..Default::default()
    };
    d.Anonymous.Texture2DMSArray = D3D12_TEX2DMS_ARRAY_DSV {
        FirstArraySlice: 1,
        ArraySize: 6,
    };
    assert!(dsv_desc11(&d, false).is_none());
    let o = dsv_desc11(&d, true).expect("MS array");
    assert_eq!(o.ViewDimension, D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY);
    assert_eq!(o.Flags, D3D12_DSV_FLAG_READ_ONLY_DEPTH.0 as u32);
    // SAFETY: the member ViewDimension names.
    let t = unsafe { o.Anonymous.Texture2DMSArray };
    assert_eq!((t.FirstArraySlice, t.ArraySize), (1, 6));
    assert!(dsv_text(&d).contains("slices 1+6"));
    d.ViewDimension = D3D12_DSV_DIMENSION_TEXTURE1D;
    d.Anonymous.Texture1D = D3D12_TEX1D_DSV { MipSlice: 2 };
    assert!(dsv_desc11(&d, false).is_none());
    // SAFETY: as above.
    assert_eq!(
        unsafe {
            dsv_desc11(&d, true)
                .expect("1D")
                .Anonymous
                .Texture1D
                .MipSlice
        },
        2
    );
}

fn committed(dev: &ID3D12Device, d: &D3D12_RESOURCE_DESC) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            d,
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            None,
            &mut r,
        )
    }
    .expect("committed texture");
    r.expect("resource")
}

/// A 3D render target's W-slice view and a 2D MSAA array's view reach D3D11 views of the
/// right shape with the switch (UE's volume targets, Lumen); without it they stay refused.
#[test]
fn volume_and_msaa_array_render_targets_make_views() {
    let _devices = crate::com::test_devices::shared();
    let dev = D12Device::create(None).expect("our D3D12 device");
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("ours")
        .core
        .clone();
    let mut d3 = tex(32, 32, DXGI_FORMAT_R16G16B16A16_FLOAT, 0);
    d3.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    d3.DepthOrArraySize = 16;
    d3.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    let r3 = committed(&dev, &d3);
    let inner = r3
        .cast_object_ref::<D12Resource>()
        .expect("ours")
        .inner
        .clone();
    let mut v = rtv(D3D12_RTV_DIMENSION_TEXTURE3D);
    v.Anonymous.Texture3D = D3D12_TEX3D_RTV {
        MipSlice: 0,
        FirstWSlice: 4,
        WSize: 8,
    };
    assert!(inner.make_rtv_with(&core, Some(&v), false).is_none());
    let view = inner.make_rtv_with(&core, Some(&v), true).expect("3D RTV");
    let mut got = D3D11_RENDER_TARGET_VIEW_DESC::default();
    // SAFETY: plain COM call on our view.
    unsafe { view.GetDesc(&mut got) };
    assert_eq!(got.ViewDimension, D3D11_RTV_DIMENSION_TEXTURE3D);
    // SAFETY: the member ViewDimension names.
    let t = unsafe { got.Anonymous.Texture3D };
    assert_eq!((t.FirstWSlice, t.WSize), (4, 8));

    let mut dm = msaa(tex(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, 0));
    dm.DepthOrArraySize = 4;
    let rm = committed(&dev, &dm);
    let inner = rm
        .cast_object_ref::<D12Resource>()
        .expect("ours")
        .inner
        .clone();
    let mut v = rtv(D3D12_RTV_DIMENSION_TEXTURE2DMSARRAY);
    v.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    v.Anonymous.Texture2DMSArray = D3D12_TEX2DMS_ARRAY_RTV {
        FirstArraySlice: 1,
        ArraySize: 2,
    };
    let view = inner
        .make_rtv_with(&core, Some(&v), true)
        .expect("MS array RTV");
    let mut got = D3D11_RENDER_TARGET_VIEW_DESC::default();
    // SAFETY: as above.
    unsafe { view.GetDesc(&mut got) };
    assert_eq!(got.ViewDimension, D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY);
}

/// OpenExistingHeapFromAddress over a VirtualAlloc allocation: a custom write-back heap of
/// that size whose placed buffer maps to the app's own memory; other addresses refused.
#[test]
fn existing_heap_wraps_app_memory() {
    let _devices = crate::com::test_devices::shared();
    let dev = D12Device::create(None).expect("our D3D12 device");
    let d = dev.cast_object_ref::<D12Device>().expect("ours");
    const LEN: usize = 128 << 10;
    // SAFETY: plain allocation; checked, freed at the end.
    let mem = unsafe { VirtualAlloc(None, LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    assert!(!mem.is_null());

    // the switch off: not implemented, as before; on: the heap below
    let mut raw: *mut c_void = std::ptr::null_mut();
    let r = d.open_existing_heap_from_address(mem, &ID3D12Heap::IID, &mut raw);
    if nyi2_on() {
        r.expect("heap with the switch on");
        // SAFETY: the out pointer holds one ID3D12Heap reference.
        drop(unsafe { ID3D12Heap::from_raw(raw) });
    } else {
        assert_eq!(r.map_err(|e| e.code()), Err(E_NOTIMPL));
    }

    // inside an allocation, or a null address: refused
    // SAFETY: an address inside our allocation (only queried).
    let inside = unsafe { mem.cast::<u8>().add(4096) }.cast::<c_void>();
    for a in [inside, std::ptr::null()] {
        let r = d.open_existing_heap(a, &ID3D12Heap::IID, &mut raw);
        assert_eq!(r.map_err(|e| e.code()), Err(E_INVALIDARG));
    }
    // read-only memory: refused
    // SAFETY: as above.
    let ro = unsafe { VirtualAlloc(None, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READONLY) };
    let r = d.open_existing_heap(ro, &ID3D12Heap::IID, &mut raw);
    assert_eq!(r.map_err(|e| e.code()), Err(E_INVALIDARG));
    // guard and uncached pages: refused (the executor writes readbacks into this memory)
    for extra in [PAGE_GUARD, PAGE_NOCACHE] {
        // SAFETY: as above.
        let m =
            unsafe { VirtualAlloc(None, 4096, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE | extra) };
        assert!(!m.is_null(), "{extra:?}");
        let r = d.open_existing_heap(m, &ID3D12Heap::IID, &mut raw);
        assert_eq!(r.map_err(|e| e.code()), Err(E_INVALIDARG), "{extra:?}");
        // SAFETY: our allocation, never touched.
        unsafe { VirtualFree(m, 0, MEM_RELEASE) }.expect("free");
    }

    d.open_existing_heap(mem, &ID3D12Heap::IID, &mut raw)
        .expect("heap");
    // SAFETY: the out pointer holds one ID3D12Heap reference.
    let heap = unsafe { ID3D12Heap::from_raw(raw) };
    // SAFETY: plain COM call.
    let hd = unsafe { heap.GetDesc() };
    assert_eq!(hd.SizeInBytes, LEN as u64);
    assert_eq!(hd.Properties.Type, D3D12_HEAP_TYPE_CUSTOM);
    assert_eq!(
        hd.Properties.CPUPageProperty,
        D3D12_CPU_PAGE_PROPERTY_WRITE_BACK
    );
    assert_eq!(hd.Properties.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
    assert_ne!(hd.Flags.0 & D3D12_HEAP_FLAG_SHARED.0, 0);

    // a buffer placed at 64 KiB maps to the app's bytes there
    let mut b: Option<ID3D12Resource> = None;
    let mut desc = buf(4096, 0);
    desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
    // SAFETY: valid arguments.
    unsafe {
        dev.CreatePlacedResource(
            &heap,
            64 << 10,
            &desc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut b,
        )
    }
    .expect("placed breadcrumb buffer");
    let b = b.expect("buffer");
    let mut p: *mut c_void = std::ptr::null_mut();
    // SAFETY: plain COM call with a valid out pointer.
    unsafe { b.Map(0, None, Some(&mut p)) }.expect("map");
    // SAFETY: the same bytes, mapped through two names.
    unsafe {
        assert_eq!(p.cast::<u8>(), mem.cast::<u8>().add(64 << 10));
        *p.cast::<u32>() = 0x5eed_cafe;
        assert_eq!(*mem.cast::<u8>().add(64 << 10).cast::<u32>(), 0x5eed_cafe);
    }
    drop(b);
    drop(heap);
    // SAFETY: our allocations, no longer referenced.
    unsafe {
        VirtualFree(mem, 0, MEM_RELEASE).expect("free");
        VirtualFree(ro, 0, MEM_RELEASE).expect("free");
    }
}

/// `vmmate_metal::Heap::fits` (heap.rs), the executor's placement check: that crate builds
/// only for macOS, where `small_textures_place_at_d3d12_answers` (vmmate-gpu tests/heaps.rs)
/// places real textures at these answers.
fn metal_fits(heap: u64, size: u64, align: u64, offset: u64) -> bool {
    size != 0
        && (align == 0 || offset.is_multiple_of(align))
        && offset.checked_add(size).is_some_and(|e| e <= heap)
}

/// Small textures that ask for 4 KiB, placed back to back the way UE's 4 KiB pool places them
/// from GetResourceAllocationInfo's answers: each offset is a 4 KiB multiple that the D3D12 face's
/// placement check accepts (the same `placement_bytes` as the answer, so it fits the heap),
/// and where Metal's own alignment (16 KiB pages on Apple GPUs, up to 64 KiB) refuses the offset
/// the executor gives the texture storage of its own (`unplaced`); nothing overlaps.
#[test]
fn small_texture_answers_place_or_fall_back_on_metal_heaps() {
    let null = std::ptr::null_mut();
    let small = [
        tex(1, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS, SMALL_ALIGN),
        tex(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN),
        tex(128, 128, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN),
        tex(256, 256, DXGI_FORMAT_BC1_UNORM, SMALL_ALIGN),
        tex(4096, 1, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN),
    ];
    const HEAP: u64 = 4 << 20;
    let mut fell_back = 0;
    for metal_align in [16u64 << 10, 32 << 10, 64 << 10] {
        let mut offset = 0u64;
        for d in small.iter().cycle().take(16) {
            let a = allocation_info_in(std::slice::from_ref(d), null, true);
            assert_eq!(a.Alignment, SMALL_ALIGN, "small: granted 4 KiB");
            assert!(a.SizeInBytes.is_multiple_of(SMALL_ALIGN) && a.SizeInBytes != u64::MAX);
            assert_eq!(
                a.SizeInBytes,
                placement_bytes(d, true),
                "answer = reservation"
            );
            offset = offset.next_multiple_of(a.Alignment);
            assert!(offset + a.SizeInBytes <= HEAP, "fits the heap");
            if !metal_fits(HEAP, a.SizeInBytes, metal_align, offset) {
                fell_back += 1;
            }
            offset += a.SizeInBytes;
        }
    }
    assert!(
        fell_back > 0,
        "4 KiB offsets that Metal refuses take the own-storage path"
    );
    // today's mode keeps its 64 KiB-page reservation
    let one = tex(1, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS, SMALL_ALIGN);
    assert_eq!(placement_bytes(&one, false), 128 << 10);
    assert!(placement_bytes(&one, false).is_multiple_of(DEFAULT_ALIGN));
}

/// The allocation and view logs: once per distinct line, and past the cap a line is not even
/// formatted.
#[test]
fn capped_logs_skip_formatting() {
    let log = LogOnce::new(2);
    let calls = std::cell::Cell::new(0);
    let line = |s: &'static str| {
        calls.set(calls.get() + 1);
        s.to_string()
    };
    log.log(|| line("ue1 test a"));
    log.log(|| line("ue1 test a"));
    assert!(!log.is_full(), "a repeated line takes no slot");
    log.log(|| line("ue1 test b"));
    assert!(log.is_full());
    log.log(|| line("ue1 test c"));
    assert_eq!(calls.get(), 3, "the line past the cap was not formatted");
}

/// ALLOW_ONLY_BUFFERS heaps (OpenExistingHeapFromAddress's among them) take buffers only.
#[test]
fn textures_refused_in_buffer_only_heaps() {
    let heap = existing_heap_desc(1 << 20).Flags;
    let t = tex(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, 0);
    assert!(texture_in_buffer_heap(heap, &t));
    assert!(!texture_in_buffer_heap(heap, &buf(4096, 0)));
    assert!(!texture_in_buffer_heap(D3D12_HEAP_FLAG_NONE, &t));
    assert!(!texture_in_buffer_heap(
        D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES,
        &t
    ));
}

/// Microsoft's estimate for 4 KiB placement (D3D12_RESOURCE_DESC, "Alignment"): the most
/// detailed level in 4 KiB standard-swizzle tiles (elements per tile 4096 / bytes, split as
/// 64x64 at 8 bpp ... 16x16 at 128 bpp), at most 16 tiles.
fn microsoft_small(d: &D3D12_RESOURCE_DESC) -> bool {
    let b = block_of(d.Format);
    let bytes = u64::from(b.bytes);
    if !bytes.is_power_of_two() || bytes > 16 {
        return small_texture(d);
    }
    let n = SMALL_ALIGN / bytes;
    let tw = 1u64 << n.ilog2().div_ceil(2);
    let th = n / tw;
    let bw = d.Width.div_ceil(u64::from(b.w.max(1)));
    let bh = u64::from(d.Height.max(1)).div_ceil(u64::from(b.h.max(1)));
    bw.div_ceil(tw) * bh.div_ceil(th) <= 16
}

/// UE2's rule table: Marble's 1x1 R8G8B8A8_TYPELESS 4 KiB request (d3d.log
/// "dim 3 1x1x1 ... format 27 ... align 4096": dimension 3 is TEXTURE2D) is granted 4 KiB with a
/// 4 KiB-multiple size; a render target, a 512x512 BGRA8 texture and a 4 KiB MSAA request are
/// refused as the runtime refuses them; MSAA asking 64 KiB gets it; array slices and 3D depth do
/// not count; the switch off keeps today's 64 KiB answers.
#[test]
fn small_placement_rule_table() {
    let null = std::ptr::null_mut();
    let info = |d: D3D12_RESOURCE_DESC, spec| {
        let i = allocation_info_in(&[d], null, spec);
        (i.Alignment, i.SizeInBytes)
    };
    let typeless = DXGI_FORMAT_R8G8B8A8_TYPELESS;
    let marble = tex(1, 1, typeless, SMALL_ALIGN);
    assert_eq!(DXGI_FORMAT_R8G8B8A8_TYPELESS.0, 27);
    assert_eq!(D3D12_RESOURCE_DIMENSION_TEXTURE2D.0, 3);
    assert_eq!(
        info(marble, true),
        (SMALL_ALIGN, SMALL_ALIGN),
        "Marble's texture"
    );
    assert_eq!(
        info(marble, false),
        (DEFAULT_ALIGN, 128 << 10),
        "today: unchanged"
    );

    let mut vol = marble;
    vol.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    assert_eq!(
        info(vol, true),
        (SMALL_ALIGN, SMALL_ALIGN),
        "a 1x1x1 volume"
    );
    vol.Width = 32;
    vol.Height = 32;
    vol.DepthOrArraySize = 32;
    let (a, s) = info(vol, true);
    assert_eq!(a, SMALL_ALIGN, "3D depth does not count");
    assert!(
        s >= 32 * 32 * 32 * 4 && s.is_multiple_of(SMALL_ALIGN),
        "{s}"
    );

    let mut rt = marble;
    rt.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    assert_eq!(info(rt, true), (DEFAULT_ALIGN, u64::MAX), "render target");
    let mut ds = tex(16, 16, DXGI_FORMAT_D32_FLOAT, SMALL_ALIGN);
    ds.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    assert_eq!(info(ds, true), (DEFAULT_ALIGN, u64::MAX), "depth stencil");
    let big = tex(512, 512, DXGI_FORMAT_B8G8R8A8_UNORM, SMALL_ALIGN);
    assert_eq!(
        info(big, true),
        (DEFAULT_ALIGN, u64::MAX),
        "1 MiB is not small"
    );
    assert_eq!(
        info(big, false).0,
        DEFAULT_ALIGN,
        "today: granted at 64 KiB"
    );

    let ms4k = msaa(tex(16, 16, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN));
    assert_eq!(
        info(ms4k, true),
        (MSAA_ALIGN, u64::MAX),
        "MSAA never takes 4 KiB"
    );
    let ms64 = msaa(tex(256, 256, DXGI_FORMAT_R8G8B8A8_UNORM, DEFAULT_ALIGN));
    let (a, s) = info(ms64, true);
    assert_eq!(a, DEFAULT_ALIGN, "small MSAA asks 64 KiB and gets it");
    assert!(s.is_multiple_of(DEFAULT_ALIGN) && s >= 256 * 256 * 4 * 4);
    assert_eq!(
        info(msaa(tex(256, 256, DXGI_FORMAT_R8G8B8A8_UNORM, 0)), true).0,
        MSAA_ALIGN
    );

    let mut arr = tex(64, 64, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN);
    arr.DepthOrArraySize = 6;
    arr.MipLevels = 0;
    let (a, s) = info(arr, true);
    assert_eq!(a, SMALL_ALIGN, "array slices do not count");
    assert!(
        s >= 6 * 64 * 64 * 4 && s.is_multiple_of(SMALL_ALIGN),
        "covers every slice and mip: {s}"
    );

    // the grant covers Microsoft's tile rule: every texture it calls small is small here
    for format in [
        DXGI_FORMAT_R8_UNORM,
        DXGI_FORMAT_R16_FLOAT,
        DXGI_FORMAT_R8G8B8A8_TYPELESS,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32G32B32A32_FLOAT,
        DXGI_FORMAT_BC1_UNORM,
        DXGI_FORMAT_BC7_UNORM,
    ] {
        for w in [1u64, 3, 16, 32, 64, 100, 128, 256, 512, 1024, 4096] {
            for h in [1u32, 4, 16, 32, 64, 128, 256, 512] {
                let d = tex(w, h, format, SMALL_ALIGN);
                if microsoft_small(&d) {
                    assert_eq!(
                        placement_alignment(&d),
                        Some(SMALL_ALIGN),
                        "{w}x{h} {format:?}"
                    );
                }
            }
        }
    }
    assert!(microsoft_small(&tex(
        128,
        128,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        SMALL_ALIGN
    )));
    assert!(!microsoft_small(&tex(
        4096,
        1,
        DXGI_FORMAT_R8G8B8A8_UNORM,
        SMALL_ALIGN
    )));
}

/// CreatePlacedResource takes a small texture at a 4 KiB offset (the offset UE's 4 KiB pool
/// hands it), next to another one, in a default heap.
#[test]
fn small_textures_place_at_4k_offsets() {
    let _devices = crate::com::test_devices::shared();
    let dev = D12Device::create(None).expect("our D3D12 device");
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: 1 << 20,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
    };
    let mut h: Option<ID3D12Heap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateHeap(&desc, &mut h) }.expect("heap");
    let h = h.expect("heap");
    let t = tex(1, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS, SMALL_ALIGN);
    for off in [0u64, SMALL_ALIGN, 3 * SMALL_ALIGN] {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid arguments.
        unsafe { dev.CreatePlacedResource(&h, off, &t, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }
            .unwrap_or_else(|e| panic!("offset {off}: {e:?}"));
        assert!(r.is_some());
    }
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: as above; 2 KiB is no placement alignment.
    let bad = unsafe {
        dev.CreatePlacedResource(&h, 2048, &t, D3D12_RESOURCE_STATE_COMMON, None, &mut r)
    };
    assert!(bad.is_err());
}

/// UE2 review: with the switch, CreatePlacedResource refuses a 4 KiB alignment that
/// GetResourceAllocationInfo rejects (a texture that is not small), as the D3D12 runtime does;
/// small textures and every other alignment are placed as before, and without the switch the
/// refusal is off (today's answer).
#[test]
fn placed_4k_alignment_refused_unless_small() {
    let big = tex(256, 256, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN);
    let mut rt = tex(16, 16, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN);
    rt.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    let ms = msaa(tex(16, 16, DXGI_FORMAT_R8G8B8A8_UNORM, SMALL_ALIGN));
    for d in [&big, &rt, &ms] {
        assert!(small_alignment_refused(d), "{}", resource_text(d));
        assert_eq!(placement_alignment(d), None, "{}", resource_text(d));
    }
    let small = tex(1, 1, DXGI_FORMAT_R8G8B8A8_TYPELESS, SMALL_ALIGN);
    for d in [
        small,
        tex(256, 256, DXGI_FORMAT_R8G8B8A8_UNORM, 0),
        tex(256, 256, DXGI_FORMAT_R8G8B8A8_UNORM, DEFAULT_ALIGN),
        buf(4096, SMALL_ALIGN),
    ] {
        assert!(!small_alignment_refused(&d), "{}", resource_text(&d));
    }

    let _devices = crate::com::test_devices::shared();
    let dev = D12Device::create(None).expect("our D3D12 device");
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: 1 << 20,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
    };
    let mut h: Option<ID3D12Heap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateHeap(&desc, &mut h) }.expect("heap");
    let h = h.expect("heap");
    let place = |d: &D3D12_RESOURCE_DESC, off: u64| {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid arguments.
        unsafe { dev.CreatePlacedResource(&h, off, d, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }
            .map(|()| r.is_some())
    };
    assert_eq!(place(&big, SMALL_ALIGN).is_err(), nyi2_on());
    assert_eq!(place(&small, SMALL_ALIGN), Ok(true));
    let mut big64 = big;
    big64.Alignment = DEFAULT_ALIGN;
    assert_eq!(place(&big64, DEFAULT_ALIGN), Ok(true));
}

/// `VMMATE_D3D12_TARGET_PARK`: on with `VMMATE_D3D12_NYI2=1` unless set to 0; `1` turns it on alone.
#[test]
fn target_park_follows_nyi2_unless_set() {
    use super::list::target_park_mode;
    assert!(!target_park_mode(None, false));
    assert!(target_park_mode(None, true));
    assert!(!target_park_mode(Some("0"), true));
    assert!(target_park_mode(Some("1"), false));
    assert!(target_park_mode(Some("yes"), true));
    assert!(!target_park_mode(Some("yes"), false));
}
