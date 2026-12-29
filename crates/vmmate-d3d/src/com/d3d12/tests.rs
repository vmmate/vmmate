//! Direct3D 12 objects (Windows target; run under Wine with scripts/d3d-wine-tests.py under
//! the gpu-tests lock: a device opens the GPU executor).

use super::objects::D12Device;
use super::*;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

fn device12() -> ID3D12Device {
    D12Device::create(None).expect("our D3D12 device")
}

/// `dev`'s occlusion queries are not counted (`VMMATE_GPU_OCCLUSION`, on since the all-on build):
/// they resolve to "visible", the fallback these tests check. Counted queries read 0 for an empty
/// query and predicate over a pending result by drawing (recorder_tests.rs, d3d12 list.rs).
fn visible_occlusion(dev: &ID3D12Device) {
    if let Ok(d) = dev.cast_object_ref::<D12Device>() {
        let _ = rec(&d.core.gpu, |r| r.set_occlusion(false, 0));
    }
}

/// Whether the engine's GPU executor runs protocol 1.19 descriptor heaps (and, with `tess`,
/// 1.20 tessellation). check.sh runs these tests on the reference engine, whose winemagic
/// (the executor) lags main until the next engine install: a test of a newer protocol is
/// skipped there, with a line saying so, instead of failing on features the DLL turned off.
fn executor_runs(dev: &ID3D12Device, tess: bool, test: &str) -> bool {
    let ok = dev
        .cast_object_ref::<D12Device>()
        .ok()
        .and_then(|d| {
            rec(&d.core.gpu, |r| {
                r.supports_heaps() && (!tess || r.executes_tessellation())
            })
        })
        .unwrap_or(false);
    if !ok {
        let need = if tess { "1.20" } else { "1.19" };
        eprintln!("{test}: skipped: the engine's GPU executor is older than protocol {need}");
    }
    ok
}

fn heap(dev: &ID3D12Device, ty: D3D12_HEAP_TYPE, size: u64) -> windows_core::Result<ID3D12Heap> {
    heap_flags(dev, ty, size, D3D12_HEAP_FLAG_NONE)
}

fn heap_flags(
    dev: &ID3D12Device,
    ty: D3D12_HEAP_TYPE,
    size: u64,
    flags: D3D12_HEAP_FLAGS,
) -> windows_core::Result<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: ty,
            ..Default::default()
        },
        Alignment: 0,
        Flags: flags,
    };
    let mut h: Option<ID3D12Heap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateHeap(&desc, &mut h) }?;
    Ok(h.expect("heap"))
}

fn buffer_desc(width: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: width,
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

fn placed(
    dev: &ID3D12Device,
    h: &ID3D12Heap,
    off: u64,
    d: &D3D12_RESOURCE_DESC,
) -> windows_core::Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreatePlacedResource(h, off, d, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut r)
    }?;
    Ok(r.expect("resource"))
}

fn map(r: &ID3D12Resource) -> *mut u8 {
    let mut p = std::ptr::null_mut();
    // SAFETY: a CPU-visible buffer, out pointer.
    unsafe { r.Map(0, None, Some(&mut p)) }.expect("Map");
    p.cast()
}

/// Buffers placed in one upload heap share its memory: a buffer at the same offset sees what
/// another wrote, and neighbours do not overlap.
#[test]
fn placed_upload_buffers_alias_the_heaps_memory() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let h = heap(&dev, D3D12_HEAP_TYPE_UPLOAD, 1 << 20).expect("CreateHeap");
    // SAFETY: plain COM call (the struct-return shim hands the description back).
    let desc = unsafe { h.GetDesc() };
    assert_eq!(desc.SizeInBytes, 1 << 20);
    assert_eq!(desc.Alignment, 64 << 10, "default alignment filled in");
    let a = placed(&dev, &h, 0, &buffer_desc(64 << 10)).expect("a");
    let b = placed(&dev, &h, 64 << 10, &buffer_desc(64 << 10)).expect("b");
    let a2 = placed(&dev, &h, 0, &buffer_desc(256)).expect("a2");
    let (pa, pb, pa2) = (map(&a), map(&b), map(&a2));
    assert_eq!(pa, pa2, "same offset, same memory");
    assert_eq!(pb as usize - pa as usize, 64 << 10);
    // SAFETY: inside the mapped buffers.
    unsafe {
        *pa.add(8) = 0x5A;
        assert_eq!(*pa2.add(8), 0x5A);
    }
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: out pointer.
    unsafe { b.GetHeapProperties(Some(&mut props), None) }.expect("GetHeapProperties");
    assert_eq!(props.Type, D3D12_HEAP_TYPE_UPLOAD);
    // GPU addresses are distinct per resource
    // SAFETY: plain COM calls.
    unsafe {
        assert_ne!(a.GetGPUVirtualAddress(), 0);
        assert_ne!(a.GetGPUVirtualAddress(), b.GetGPUVirtualAddress());
    }
}

/// A resource that does not fit the heap at its offset is refused (memory safety for CPU
/// heaps: a mapping past the heap's end).
#[test]
fn placed_resources_outside_the_heap_are_refused() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let h = heap(&dev, D3D12_HEAP_TYPE_READBACK, 128 << 10).expect("CreateHeap");
    assert!(placed(&dev, &h, 64 << 10, &buffer_desc(64 << 10)).is_ok());
    assert!(placed(&dev, &h, 64 << 10, &buffer_desc((64 << 10) + 1)).is_err());
    assert!(placed(&dev, &h, u64::MAX - 10, &buffer_desc(64)).is_err());
    assert!(placed(&dev, &h, 1 << 20, &buffer_desc(4)).is_err());
    let d = D3D12_HEAP_DESC {
        SizeInBytes: 0,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut out: Option<ID3D12Heap> = None;
    // SAFETY: valid pointers (an empty heap is invalid).
    assert!(unsafe { dev.CreateHeap(&d, &mut out) }.is_err());
}

/// Default heaps take buffers and textures (each with its own storage).
#[test]
fn placed_default_heap_resources() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let h = heap(&dev, D3D12_HEAP_TYPE_DEFAULT, 4 << 20).expect("CreateHeap");
    let buf = placed(&dev, &h, 0, &buffer_desc(1 << 20)).expect("buffer");
    let tex = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 256,
        Height: 256,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    let t = placed(&dev, &h, 1 << 20, &tex).expect("texture");
    // aliasing the buffer's range: allowed (contents undefined until written, as on Windows)
    let t2 = placed(&dev, &h, 0, &tex).expect("aliased texture");
    let mut p = std::ptr::null_mut();
    // SAFETY: out pointer; default-heap memory is not mappable.
    assert!(unsafe { buf.Map(0, None, Some(&mut p)) }.is_err());
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(t.GetDesc().Width, 256);
        assert_eq!(t2.GetDesc().Height, 256);
    }
}

fn tex2d(w: u64, h: u32, samples: u32, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w,
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: samples,
            Quality: 0,
        },
        Flags: flags,
        ..Default::default()
    }
}

/// Tier 1 default heaps of one kind (buffers only, render target textures only) are executor
/// heaps (protocol 1.12): resources overlap where the app puts them when the executor gives
/// heaps memory (`VMMATE_PLACED_HEAPS`), and work either way.
#[test]
fn placed_resources_alias_in_typed_default_heaps() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let bufs = heap_flags(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        4 << 20,
        D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    )
    .expect("buffer heap");
    let a = placed(&dev, &bufs, 0, &buffer_desc(1 << 20)).expect("a");
    let b = placed(&dev, &bufs, 0, &buffer_desc(2 << 20)).expect("b over a");
    let rts = heap_flags(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        16 << 20,
        D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES,
    )
    .expect("render target heap");
    let rt = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    let mut ts = Vec::new();
    for i in 0..32u64 {
        // 1024x1024 RGBA8 (4 MiB + slack): two slots of 8 MiB
        let t = placed(&dev, &rts, (i % 2) * (8 << 20), &tex2d(1024, 1024, 1, rt))
            .expect("transient target");
        ts.push(t);
    }
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(a.GetDesc().Width, 1 << 20);
        assert_eq!(b.GetDesc().Width, 2 << 20);
        assert_eq!(ts[31].GetDesc().Width, 1024);
    }
}

/// Resource heap tier 2: a default heap without DENY flags (what D3D12MA's custom pools ask
/// for: Wicked Engine's UMA pool) takes a buffer and a texture side by side.
#[test]
fn heap_tier_2_default_heaps_hold_buffers_and_textures() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain COM call with a struct of the size passed.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut o).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32,
        )
    }
    .expect("OPTIONS");
    assert_eq!(o.ResourceHeapTier, D3D12_RESOURCE_HEAP_TIER_2);
    let both = heap_flags(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        16 << 20,
        D3D12_HEAP_FLAG_ALLOW_ALL_BUFFERS_AND_TEXTURES,
    )
    .expect("heap of both kinds");
    let b = placed(&dev, &both, 0, &buffer_desc(1 << 20)).expect("buffer");
    let t = placed(
        &dev,
        &both,
        4 << 20,
        &tex2d(256, 256, 1, D3D12_RESOURCE_FLAG_NONE),
    )
    .expect("texture");
    // SAFETY: plain COM calls.
    unsafe {
        assert_eq!(b.GetDesc().Width, 1 << 20);
        assert_eq!(t.GetDesc().Width, 256);
    }
}

/// Live heaps are capped (objects.rs `MAX_LIVE_HEAP_BYTES`, 16 GiB): CreateHeap past the
/// cap returns E_OUTOFMEMORY, and releasing a heap makes room again. (Default heaps of
/// both resource kinds hold no memory, so this allocates nothing.)
#[test]
fn heaps_past_the_live_cap_are_out_of_memory() {
    let _devices = crate::com::test_devices::shared();
    use windows::Win32::Foundation::E_OUTOFMEMORY;
    let dev = device12();
    let mut held = Vec::new();
    let refused = loop {
        match heap(&dev, D3D12_HEAP_TYPE_DEFAULT, 4 << 30) {
            Ok(h) => held.push(h),
            Err(e) => break e,
        }
        assert!(held.len() <= 4, "16 GiB of 4 GiB heaps accepted");
    };
    assert_eq!(refused.code(), E_OUTOFMEMORY);
    assert!(held.len() >= 3, "{} heaps of 4 GiB", held.len());
    held.pop();
    heap(&dev, D3D12_HEAP_TYPE_DEFAULT, 2 << 30).expect("room after a release");
}

/// Placement offsets are multiples of 64 KiB (4 MiB for multisampled textures).
#[test]
fn placed_offsets_are_aligned() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let h = heap(&dev, D3D12_HEAP_TYPE_DEFAULT, 16 << 20).expect("CreateHeap");
    assert!(placed(&dev, &h, 4096, &buffer_desc(4096)).is_err());
    assert!(placed(&dev, &h, 64 << 10, &buffer_desc(4096)).is_ok());
    let ms = tex2d(64, 64, 4, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
    assert!(placed(&dev, &h, 64 << 10, &ms).is_err());
    assert!(placed(&dev, &h, 4 << 20, &ms).is_ok());
    let up = heap(&dev, D3D12_HEAP_TYPE_UPLOAD, 1 << 20).expect("upload heap");
    assert!(placed(&dev, &up, 100, &buffer_desc(64)).is_err());
}

#[test]
fn component_mappings_decode_to_selectors() {
    let _devices = crate::com::test_devices::shared();
    use super::objects::component_mapping;
    // D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
    assert_eq!(component_mapping(0x1688), [0, 1, 2, 3]);
    assert_eq!(component_mapping(0), [0, 1, 2, 3]);
    // (R, R, R, FORCE_VALUE_1) with the always-set bit
    let m = (5 << 9) | (1 << 12);
    assert_eq!(component_mapping(m), [0, 0, 0, 5]);
    // (B, G, R, A)
    assert_eq!(
        component_mapping(2 | (1 << 3) | (3 << 9) | (1 << 12)),
        [2, 1, 0, 3]
    );
    // (FORCE_VALUE_0, ...) and out-of-range selectors 6/7 read one
    assert_eq!(
        component_mapping(4 | (7 << 3) | (6 << 6) | (3 << 9) | (1 << 12)),
        [4, 5, 5, 3]
    );
}

#[test]
fn null_event_waits_wake_at_the_signal_not_a_poll() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    // SAFETY: plain creation calls with valid arguments.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    let f2 = f.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(30));
        // SAFETY: a CPU signal on a live fence.
        unsafe { f2.Signal(1) }.expect("signal");
    });
    let start = std::time::Instant::now();
    // SAFETY: a null event: blocks until the fence reaches 1.
    unsafe { f.SetEventOnCompletion(1, HANDLE::default()) }.expect("wait");
    let waited = start.elapsed();
    t.join().expect("signaller");
    // SAFETY: plain getter.
    assert_eq!(unsafe { f.GetCompletedValue() }, 1);
    assert!(
        waited >= std::time::Duration::from_millis(25),
        "returned early: {waited:?}"
    );
    assert!(
        waited < std::time::Duration::from_secs(2),
        "not woken: {waited:?}"
    );
}

#[test]
fn queue_signals_complete_events_per_frame() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: an unnamed auto-reset event.
    let ev = unsafe { CreateEventW(None, false, false, None) }.expect("event");
    let start = std::time::Instant::now();
    for v in 1..=200u64 {
        // SAFETY: live queue, fence and event (HelloTexture's WaitForPreviousFrame).
        unsafe {
            q.Signal(&f, v).expect("signal");
            if f.GetCompletedValue() < v {
                f.SetEventOnCompletion(v, ev).expect("soc");
                assert_eq!(WaitForSingleObject(ev, 5000), WAIT_OBJECT_0, "frame {v}");
            }
        }
    }
    let per = start.elapsed() / 200;
    // SAFETY: our own event handle.
    let _ = unsafe { CloseHandle(ev) };
    eprintln!("queue signal round trip: {per:?}");
    // SAFETY: plain getter.
    assert_eq!(unsafe { f.GetCompletedValue() }, 200);
}

fn committed(dev: &ID3D12Device, ty: D3D12_HEAP_TYPE, width: u64) -> ID3D12Resource {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: ty,
        ..Default::default()
    };
    let state = match ty {
        D3D12_HEAP_TYPE_UPLOAD => D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_HEAP_TYPE_READBACK => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => D3D12_RESOURCE_STATE_COMMON,
    };
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(width),
            state,
            None,
            &mut r,
        )
    }
    .expect("CreateCommittedResource");
    r.expect("resource")
}

/// Upload and readback buffers are read and written by the GPU in place: a list copying
/// upload -> default -> readback, executed again after the app rewrote the upload memory,
/// reads the new bytes (nothing copied once and kept), and the readback memory holds them
/// once the fence completed (a buffer placed at an offset of a heap too).
#[test]
fn upload_and_readback_buffers_round_trip_in_place() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("upload_and_readback_buffers_round_trip_in_place") {
        return;
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    const N: u64 = 40_000; // not a page multiple
    let up_heap = heap(&dev, D3D12_HEAP_TYPE_UPLOAD, 4 << 20).expect("upload heap");
    let ups = [
        committed(&dev, D3D12_HEAP_TYPE_UPLOAD, N),
        placed(&dev, &up_heap, 1 << 20, &buffer_desc(N)).expect("placed upload"),
    ];
    let mid = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, N);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, N);
    let mut v = 0u64;
    for (k, up) in ups.iter().enumerate() {
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        // SAFETY: live buffers of N bytes each.
        unsafe {
            list.CopyBufferRegion(&mid, 0, up, 0, N);
            list.CopyBufferRegion(&back, 0, &mid, 0, N);
            list.Close().expect("close");
        }
        let src = map(up);
        let dst = map(&back);
        for round in 0..3u8 {
            let pat = |i: u64| (i as u8).wrapping_mul(7).wrapping_add(round + 13 * k as u8);
            v += 1;
            // SAFETY: N bytes of the persistent mappings; the GPU is done with them (fence).
            unsafe {
                for i in 0..N {
                    *src.add(i as usize) = pat(i);
                }
                q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
                q.Signal(&f, v).expect("signal");
                f.SetEventOnCompletion(v, HANDLE::default()).expect("wait");
                let got = std::slice::from_raw_parts(dst, N as usize);
                let bad = (0..N).find(|&i| got[i as usize] != pat(i));
                assert_eq!(bad, None, "buffer {k} round {round}: first wrong byte");
            }
        }
    }
}

/// Costs of the primitives the replay leans on, under this engine's x86 emulator (printed,
/// nothing asserted): an uncontended std Mutex, a critical section, an atomic swap pair,
/// Instant::now.
#[test]
fn primitive_costs_under_the_emulator() {
    let _devices = crate::com::test_devices::shared();
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::System::Threading::{
        CRITICAL_SECTION, DeleteCriticalSection, EnterCriticalSection, InitializeCriticalSection,
        LeaveCriticalSection,
    };
    const N: u32 = 200_000;
    let m = std::sync::Mutex::new(0u64);
    let t = std::time::Instant::now();
    for _ in 0..N {
        *m.lock().expect("lock") += 1;
    }
    let mutex = t.elapsed() / N;
    let mut cs = CRITICAL_SECTION::default();
    // SAFETY: a local critical section, initialized, used and deleted on this thread.
    let crit = unsafe {
        InitializeCriticalSection(&mut cs);
        let t = std::time::Instant::now();
        for _ in 0..N {
            EnterCriticalSection(&mut cs);
            LeaveCriticalSection(&mut cs);
        }
        let d = t.elapsed() / N;
        DeleteCriticalSection(&mut cs);
        d
    };
    let a = AtomicU32::new(0);
    let t = std::time::Instant::now();
    for _ in 0..N {
        while a.swap(1, Ordering::Acquire) != 0 {}
        a.store(0, Ordering::Release);
    }
    let atomic = t.elapsed() / N;
    let t = std::time::Instant::now();
    let mut x = 0u128;
    for _ in 0..N {
        x += std::time::Instant::now().elapsed().as_nanos();
    }
    let now = t.elapsed() / N / 2;
    eprintln!(
        "per op: std Mutex {mutex:?}, critical section {crit:?}, atomic lock {atomic:?}, Instant::now {now:?} ({x})"
    );
}

/// Texture -> readback footprint copies land in the readback memory once the fence completed
/// (issued to the GPU, no wait in ExecuteCommandLists), with the footprint's row pitch.
#[test]
fn texture_readback_footprints_land_after_the_fence() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("texture_readback_footprints_land_after_the_fence") {
        return;
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let (w, h, pitch) = (40u32, 24u32, 256u32);
    let mut tex: Option<ID3D12Resource> = None;
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE),
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut tex,
        )
    }
    .expect("texture");
    let tex = tex.expect("texture");
    let n = u64::from(pitch * h);
    let up = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, n);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Width: w,
            Height: h,
            Depth: 1,
            RowPitch: pitch,
        },
    };
    let src = map(&up);
    let pat = |x: u32, y: u32, c: u32| ((x * 7 + y * 13 + c * 3) & 0xff) as u8;
    // SAFETY: n bytes of the upload mapping.
    unsafe {
        for y in 0..h {
            for x in 0..w {
                for c in 0..4 {
                    *src.add((y * pitch + x * 4 + c) as usize) = pat(x, y, c);
                }
            }
        }
    }
    let loc_buf = |r: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: fp,
        },
    };
    let loc_tex = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let (lu, lb) = (loc_buf(&up), loc_buf(&back));
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: live resources, locations inside them.
    unsafe {
        list.CopyTextureRegion(&loc_tex, 0, 0, 0, &lu, None);
        list.CopyTextureRegion(&lb, 0, 0, 0, &loc_tex, None);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    let dst = map(&back);
    // SAFETY: n bytes of the readback mapping, the GPU is done (fence).
    let got = unsafe { std::slice::from_raw_parts(dst, n as usize) };
    for y in 0..h {
        for x in 0..w {
            for c in 0..4 {
                assert_eq!(
                    got[(y * pitch + x * 4 + c) as usize],
                    pat(x, y, c),
                    "texel {x},{y} channel {c}"
                );
            }
        }
    }
    for l in [lu, lb, loc_tex] {
        drop(std::mem::ManuallyDrop::into_inner(l.pResource));
    }
}

/// A texture in a CPU-visible custom heap (write-back, L0: D3D12MA's UMA pools, Wicked
/// Engine's): created, mapped without a pointer, written with WriteToSubresource (a box of
/// it), then copied to a readback buffer by the GPU in queue order. Upload heaps still refuse
/// textures.
#[test]
fn uma_heap_textures_take_write_to_subresource() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("uma_heap_textures_take_write_to_subresource") {
        return;
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let (w, h, pitch) = (16u32, 8u32, 256u32);
    let uma = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &uma,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE),
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut tex,
        )
    }
    .expect("texture in a UMA heap");
    let tex = tex.expect("texture");
    let mut refused: Option<ID3D12Resource> = None;
    let up = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    // SAFETY: as above.
    let r = unsafe {
        dev.CreateCommittedResource(
            &up,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE),
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut refused,
        )
    };
    assert!(r.is_err(), "a texture in an upload heap");
    let pat = |x: u32, y: u32, c: u32| ((x * 5 + y * 11 + c * 3 + 1) & 0xff) as u8;
    let mut rows = vec![0u8; (w * 4 * h) as usize];
    for y in 0..h {
        for x in 0..w {
            for c in 0..4 {
                rows[(y * w * 4 + x * 4 + c) as usize] = pat(x, y, c);
            }
        }
    }
    let n = u64::from(pitch * h);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    // SAFETY: live resources; the rows hold w x h texels at the pitch passed; boxes inside.
    unsafe {
        tex.Map(0, None, None).expect("map without a pointer");
        tex.WriteToSubresource(0, None, rows.as_ptr().cast(), w * 4, w * 4 * h)
            .expect("whole subresource");
        // the top-left 2x2 again, all 0x5a
        let b = D3D12_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: 2,
            bottom: 2,
            back: 1,
        };
        let ones = [0x5au8; 16];
        tex.WriteToSubresource(0, Some(&b), ones.as_ptr().cast(), 8, 16)
            .expect("box");
        assert!(
            tex.WriteToSubresource(1, None, rows.as_ptr().cast(), w * 4, 0)
                .is_err()
        );
        tex.Unmap(0, None);
    }
    let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Width: w,
            Height: h,
            Depth: 1,
            RowPitch: pitch,
        },
    };
    let lb = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(back.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: fp,
        },
    };
    let lt = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: live resources, locations inside them.
    unsafe {
        list.CopyTextureRegion(&lb, 0, 0, 0, &lt, None);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    let dst = map(&back);
    // SAFETY: n bytes of the readback mapping, the GPU is done (fence).
    let got = unsafe { std::slice::from_raw_parts(dst, n as usize) };
    for y in 0..h {
        for x in 0..w {
            for c in 0..4 {
                let want = if x < 2 && y < 2 { 0x5a } else { pat(x, y, c) };
                assert_eq!(
                    got[(y * pitch + x * 4 + c) as usize],
                    want,
                    "texel {x},{y} channel {c}"
                );
            }
        }
    }
    for l in [lb, lt] {
        drop(std::mem::ManuallyDrop::into_inner(l.pResource));
    }
}

/// CopyTextureRegion from buffer footprints, copied by the GPU in queue order (protocol
/// 1.16): an in-place upload buffer rewritten between frames lands each frame's rows, and
/// a GPU (default heap) buffer filled by a CopyBufferRegion earlier in the same list lands
/// in a box of the texture.
#[test]
fn buffer_footprints_copy_into_textures_in_queue_order() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("buffer_footprints_copy_into_textures_in_queue_order") {
        return;
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let (w, h, pitch) = (32u32, 16u32, 256u32);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE),
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut tex,
        )
    }
    .expect("texture");
    let tex = tex.expect("texture");
    let n = u64::from(pitch * h);
    let up = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, n);
    let gpu = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, n);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let fp = |width: u32, height: u32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Width: width,
            Height: height,
            Depth: 1,
            RowPitch: pitch,
        },
    };
    let loc_buf = |r: &ID3D12Resource, p| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: p },
    };
    let loc_tex = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let (lu, lg, lb) = (
        loc_buf(&up, fp(w, h)),
        loc_buf(&gpu, fp(8, 4)),
        loc_buf(&back, fp(w, h)),
    );
    let src = map(&up);
    let dst = map(&back);
    let pat = |x: u32, y: u32, c: u32, k: u32| ((x * 7 + y * 13 + c * 3 + k * 41) & 0xff) as u8;
    let fill = |k: u32| {
        // SAFETY: n bytes of the upload mapping; the GPU is done with them (fence).
        unsafe {
            for y in 0..h {
                for x in 0..w {
                    for c in 0..4 {
                        *src.add((y * pitch + x * 4 + c) as usize) = pat(x, y, c, k);
                    }
                }
            }
        }
    };
    let run = |v: u64, record: &dyn Fn(&ID3D12GraphicsCommandList)| {
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        record(&list);
        // SAFETY: a closed list of live resources; waits for its fence.
        unsafe {
            list.Close().expect("close");
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            q.Signal(&f, v).expect("signal");
            f.SetEventOnCompletion(v, HANDLE::default()).expect("wait");
        }
    };
    let texel_at = |x: u32, y: u32, c: u32| {
        // SAFETY: inside the readback mapping (n bytes); the GPU is done (fence).
        unsafe { *dst.add((y * pitch + x * 4 + c) as usize) }
    };
    // upload footprint -> texture, twice with new rows each frame
    for k in 0..2u32 {
        fill(k);
        run(u64::from(k) + 1, &|l| {
            // SAFETY: live resources, locations inside them.
            unsafe {
                l.CopyTextureRegion(&loc_tex, 0, 0, 0, &lu, None);
                l.CopyTextureRegion(&lb, 0, 0, 0, &loc_tex, None);
            }
        });
        for (x, y) in [(0, 0), (31, 0), (5, 9), (31, 15)] {
            for c in 0..4 {
                assert_eq!(
                    texel_at(x, y, c),
                    pat(x, y, c, k),
                    "frame {k} texel {x},{y}.{c}"
                );
            }
        }
    }
    // GPU buffer footprint (8x4 texels, filled from upload rows by a buffer copy in the same
    // list) -> box at (8, 4) of the texture
    fill(5);
    run(3, &|l| {
        // SAFETY: live resources, locations inside them.
        unsafe {
            l.CopyBufferRegion(&gpu, 0, &up, 0, n);
            l.CopyTextureRegion(&loc_tex, 8, 4, 0, &lg, None);
            l.CopyTextureRegion(&lb, 0, 0, 0, &loc_tex, None);
        }
    });
    for y in 0..h {
        for x in 0..w {
            let inside = (8..16).contains(&x) && (4..8).contains(&y);
            for c in 0..4 {
                let want = if inside {
                    pat(x - 8, y - 4, c, 5)
                } else {
                    pat(x, y, c, 1)
                };
                assert_eq!(texel_at(x, y, c), want, "texel {x},{y}.{c}");
            }
        }
    }
    for l in [lu, lg, lb, loc_tex] {
        drop(std::mem::ManuallyDrop::into_inner(l.pResource));
    }
}

/// Queue work runs in submission order on the queue thread: 24 frames, each copying its
/// own upload buffer into a readback buffer and signalling the frame's value, with no
/// wait in between; once the last value completes, every frame's bytes are in place.
#[test]
fn queued_executes_and_signals_complete_in_order() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("queued_executes_and_signals_complete_in_order") {
        return;
    }
    const FRAMES: usize = 24;
    const N: u64 = 4096;
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let ups: Vec<_> = (0..FRAMES)
        .map(|_| committed(&dev, D3D12_HEAP_TYPE_UPLOAD, N))
        .collect();
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, N * FRAMES as u64);
    let mid = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, N);
    for (k, up) in ups.iter().enumerate() {
        let src = map(up);
        // SAFETY: N bytes of the upload mapping, before any work uses it.
        unsafe { std::ptr::write_bytes(src, k as u8 + 1, N as usize) };
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        // SAFETY: live buffers, ranges inside them; no wait between frames.
        unsafe {
            list.CopyBufferRegion(&mid, 0, up, 0, N);
            list.CopyBufferRegion(&back, N * k as u64, &mid, 0, N);
            list.Close().expect("close");
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            q.Signal(&f, k as u64 + 1).expect("signal");
        }
    }
    // SAFETY: plain fence calls.
    unsafe {
        f.SetEventOnCompletion(FRAMES as u64, HANDLE::default())
            .expect("wait");
        assert_eq!(f.GetCompletedValue(), FRAMES as u64);
    }
    let dst = map(&back);
    // SAFETY: the readback mapping holds FRAMES * N bytes; the GPU is done (fence).
    let got = unsafe { std::slice::from_raw_parts(dst, N as usize * FRAMES) };
    for k in 0..FRAMES {
        let bad = got[k * N as usize..(k + 1) * N as usize]
            .iter()
            .position(|&b| b != k as u8 + 1);
        assert_eq!(bad, None, "frame {k}: first wrong byte");
    }
}

/// A CPU-visible custom heap buffer (write-back pages, L0: the readback equivalent) takes
/// GPU copies in queue order: upload -> default -> custom, twice with new bytes, read by
/// the CPU after each fence.
#[test]
fn custom_heap_buffers_take_gpu_copies() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("custom_heap_buffers_take_gpu_copies") {
        return;
    }
    const N: u64 = 20_000;
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let up = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, N);
    let mid = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, N);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let mut custom: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(N),
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut custom,
        )
    }
    .expect("custom heap buffer");
    let custom = custom.expect("custom heap buffer");
    let (src, dst) = (map(&up), map(&custom));
    for round in 0..2u8 {
        // SAFETY: N bytes of the upload mapping; the GPU is done with them (fence).
        unsafe { std::ptr::write_bytes(src, 0x40 + round, N as usize) };
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        let v = u64::from(round) + 1;
        // SAFETY: live buffers of N bytes; waits for the fence.
        unsafe {
            list.CopyBufferRegion(&mid, 0, &up, 0, N);
            list.CopyBufferRegion(&custom, 0, &mid, 0, N);
            list.Close().expect("close");
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            q.Signal(&f, v).expect("signal");
            f.SetEventOnCompletion(v, HANDLE::default()).expect("wait");
        }
        // SAFETY: N bytes of the custom heap mapping; the GPU is done (fence).
        let got = unsafe { std::slice::from_raw_parts(dst, N as usize) };
        assert_eq!(
            got.iter().position(|&b| b != 0x40 + round),
            None,
            "round {round}"
        );
    }
}

/// The later device interfaces (DGS nBodyGravity and Multithreading ask D3D12CreateDevice for
/// ID3D12Device10, Wicked Engine for ID3D12Device5: E_NOINTERFACE aborted them, exit code 3,
/// 2026-11-01), their struct-returning GetResourceAllocationInfo1 (the hidden return pointer),
/// CreateCommandList1 (created closed) and occlusion queries resolving "visible".
#[test]
fn later_device_interfaces_and_occlusion_queries() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    visible_occlusion(&dev);
    let d10: ID3D12Device10 = dev.cast().expect("ID3D12Device10");
    let _: ID3D12Device5 = dev.cast().expect("ID3D12Device5");
    let back: ID3D12Device = d10.cast().expect("back to ID3D12Device");
    assert_eq!(back.as_raw(), dev.as_raw(), "one object, one vtable");
    let descs = [buffer_desc(100), buffer_desc(70_000)];
    let mut info1 = [D3D12_RESOURCE_ALLOCATION_INFO1::default(); 2];
    // SAFETY: two descriptions, two info entries.
    let all =
        unsafe { d10.GetResourceAllocationInfo1(0, 2, descs.as_ptr(), Some(info1.as_mut_ptr())) };
    assert_eq!(info1[0].Offset, 0);
    assert_eq!(info1[1].Offset, 64 << 10, "64 KiB placement alignment");
    assert!(
        all.SizeInBytes >= info1[1].Offset + info1[1].SizeInBytes,
        "{all:?} {info1:?}"
    );
    // SAFETY: valid arguments.
    let l: ID3D12GraphicsCommandList = unsafe {
        d10.CreateCommandList1(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            D3D12_COMMAND_LIST_FLAG_NONE,
        )
    }
    .expect("CreateCommandList1");
    // SAFETY: as above; a list created closed refuses a second Close.
    assert!(
        unsafe { l.Close() }.is_err(),
        "CreateCommandList1 lists start closed"
    );

    let qd = D3D12_QUERY_HEAP_DESC {
        Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
        Count: 4,
        NodeMask: 0,
    };
    let mut qh: Option<ID3D12QueryHeap> = None;
    // SAFETY: valid description and out pointer.
    unsafe { dev.CreateQueryHeap(&qd, &mut qh) }.expect("occlusion heap");
    let qh = qh.expect("heap");
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, 64);
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: queries 0..4 of a 4-query heap, 32 bytes into a 64-byte buffer.
    unsafe {
        list.BeginQuery(&qh, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 0);
        list.EndQuery(&qh, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 0);
        list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 0, 2, &back, 0);
        list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_OCCLUSION, 2, 2, &back, 16);
        list.SetPredication(&back, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
        list.SetPredication(None, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    let p = map(&back).cast::<u64>();
    // SAFETY: 4 u64 of the 64-byte readback mapping, after the fence.
    let got = unsafe { std::slice::from_raw_parts(p, 4) };
    assert_eq!(&got[..2], &[1, 1], "binary occlusion reads visible");
    assert!(
        got[2] > 0 && got[3] > 0,
        "occlusion counts read visible: {got:?}"
    );
}

/// Review 2026-11-02: GetCopyableFootprints1 forwards to GetCopyableFootprints; the later
/// CheckFeatureSupport option sets answer (no raytracing, no mesh shaders) and validate
/// their size; CheckDriverMatchingIdentifier and CreatePipelineLibrary refuse honestly.
#[test]
fn later_device_queries_answer() {
    let _off = LibSwitch::set(false, None);
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let d8: ID3D12Device8 = dev.cast().expect("ID3D12Device8");
    let d0 = tex2d(300, 200, 1, D3D12_RESOURCE_FLAG_NONE);
    let d1 = D3D12_RESOURCE_DESC1 {
        Dimension: d0.Dimension,
        Alignment: d0.Alignment,
        Width: d0.Width,
        Height: d0.Height,
        DepthOrArraySize: d0.DepthOrArraySize,
        MipLevels: d0.MipLevels,
        Format: d0.Format,
        SampleDesc: d0.SampleDesc,
        Layout: d0.Layout,
        Flags: d0.Flags,
        ..Default::default()
    };
    let mut a = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 1];
    let mut b = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 1];
    let (mut ta, mut tb) = (0u64, 0u64);
    // SAFETY: one subresource, one layout entry each.
    unsafe {
        dev.GetCopyableFootprints(
            &d0,
            0,
            1,
            512,
            Some(a.as_mut_ptr()),
            None,
            None,
            Some(&mut ta),
        );
        d8.GetCopyableFootprints1(
            &d1,
            0,
            1,
            512,
            Some(b.as_mut_ptr()),
            None,
            None,
            Some(&mut tb),
        );
    }
    assert_eq!(a, b);
    assert_eq!(ta, tb);
    assert!(tb > 0 && b[0].Footprint.Width == 300, "{b:?}");

    let mut o5 = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: the struct and its exact size.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut o5).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS5>() as u32,
        )
    }
    .expect("OPTIONS5");
    assert_eq!(o5.RaytracingTier, D3D12_RAYTRACING_TIER_NOT_SUPPORTED);
    // SAFETY: a wrong size is refused before anything is written.
    let short =
        unsafe { dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut o5).cast(), 4) };
    assert!(short.is_err(), "a wrong DataSize is E_INVALIDARG");
    // OPTIONS22 (65, Agility SDK): 16 bytes, no SER / byte-offset views, 1D dispatch limit
    let mut o22 = [0xffu32; 4];
    // SAFETY: a 16-byte struct and its exact size.
    unsafe { dev.CheckFeatureSupport(D3D12_FEATURE(65), o22.as_mut_ptr().cast(), 16) }
        .expect("OPTIONS22");
    let mut o7 = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
    // SAFETY: the struct and its exact size.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS7,
            (&raw mut o7).cast(),
            size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS7>() as u32,
        )
    }
    .expect("OPTIONS7");
    let mesh = if o7.MeshShaderTier.0 >= 1 { 65535 } else { 0 };
    assert_eq!(o22, [0, 0, 65535, mesh]);
    // SAFETY: a wrong size is refused before anything is written.
    let short = unsafe { dev.CheckFeatureSupport(D3D12_FEATURE(65), o22.as_mut_ptr().cast(), 12) };
    assert!(short.is_err());
    // PROTECTED_RESOURCE_SESSION_TYPES (34) with the count TYPE_COUNT answers (0)
    let mut ty = D3D12_FEATURE_DATA_PROTECTED_RESOURCE_SESSION_TYPES::default();
    // { NodeIndex, Count, pTypes }: 12 bytes on 32-bit
    assert_eq!(size_of_val(&ty), 8 + size_of::<usize>());
    // SAFETY: the struct and its exact size; pTypes is null and Count 0.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_PROTECTED_RESOURCE_SESSION_TYPES,
            (&raw mut ty).cast(),
            size_of_val(&ty) as u32,
        )
    }
    .expect("PROTECTED_RESOURCE_SESSION_TYPES");
    ty.Count = 1;
    // SAFETY: as above; a count other than TYPE_COUNT's is refused before pTypes is used.
    let bad = unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_PROTECTED_RESOURCE_SESSION_TYPES,
            (&raw mut ty).cast(),
            size_of_val(&ty) as u32,
        )
    };
    assert!(bad.is_err());
    let mut o9 = D3D12_FEATURE_DATA_D3D12_OPTIONS9::default();
    let mut a1 = D3D12_FEATURE_DATA_ARCHITECTURE1::default();
    let mut qp = D3D12_FEATURE_DATA_COMMAND_QUEUE_PRIORITY {
        CommandListType: D3D12_COMMAND_LIST_TYPE_DIRECT,
        Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0 as u32,
        PriorityForTypeIsSupported: FALSE,
    };
    let mut sc = D3D12_FEATURE_DATA_SHADER_CACHE::default();
    let mut eh = D3D12_FEATURE_DATA_EXISTING_HEAPS::default();
    // SAFETY: each struct with its exact size.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS9,
            (&raw mut o9).cast(),
            size_of_val(&o9) as u32,
        )
        .expect("OPTIONS9");
        dev.CheckFeatureSupport(
            D3D12_FEATURE_ARCHITECTURE1,
            (&raw mut a1).cast(),
            size_of_val(&a1) as u32,
        )
        .expect("ARCHITECTURE1");
        dev.CheckFeatureSupport(
            D3D12_FEATURE_COMMAND_QUEUE_PRIORITY,
            (&raw mut qp).cast(),
            size_of_val(&qp) as u32,
        )
        .expect("COMMAND_QUEUE_PRIORITY");
        dev.CheckFeatureSupport(
            D3D12_FEATURE_SHADER_CACHE,
            (&raw mut sc).cast(),
            size_of_val(&sc) as u32,
        )
        .expect("SHADER_CACHE");
        dev.CheckFeatureSupport(
            D3D12_FEATURE_EXISTING_HEAPS,
            (&raw mut eh).cast(),
            size_of_val(&eh) as u32,
        )
        .expect("EXISTING_HEAPS");
    }
    assert!(a1.UMA.as_bool() && a1.TileBasedRenderer.as_bool());
    assert!(qp.PriorityForTypeIsSupported.as_bool());
    assert!(!eh.Supported.as_bool());
    assert_eq!(sc.SupportFlags, D3D12_SHADER_CACHE_SUPPORT_NONE);

    let d5: ID3D12Device5 = dev.cast().expect("ID3D12Device5");
    let id = D3D12_SERIALIZED_DATA_DRIVER_MATCHING_IDENTIFIER::default();
    // SAFETY: a valid identifier.
    let st = unsafe {
        d5.CheckDriverMatchingIdentifier(
            D3D12_SERIALIZED_DATA_RAYTRACING_ACCELERATION_STRUCTURE,
            &id,
        )
    };
    assert_eq!(st, D3D12_DRIVER_MATCHING_IDENTIFIER_UNSUPPORTED_TYPE);
    let d1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
    // SAFETY: an empty blob.
    let lib: windows_core::Result<ID3D12PipelineLibrary> = unsafe { d1.CreatePipelineLibrary(&[]) };
    assert_eq!(lib.err().map(|e| e.code()), Some(DXGI_ERROR_UNSUPPORTED));
}

/// SetPredication skips predicated commands (here copies) by the predicate's value: an
/// app-written predicate in upload memory read as it is, an occlusion result resolved in
/// the same Execute read "visible" (no GPU read), NOT_EQUAL_ZERO and EQUAL_ZERO each.
#[test]
fn predication_skips_by_the_predicate_value() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("predication_skips_by_the_predicate_value") {
        return;
    }
    let dev = device12();
    visible_occlusion(&dev);
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let qd = D3D12_QUERY_HEAP_DESC {
        Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
        Count: 1,
        NodeMask: 0,
    };
    let mut qh: Option<ID3D12QueryHeap> = None;
    // SAFETY: valid description and out pointer.
    unsafe { dev.CreateQueryHeap(&qd, &mut qh) }.expect("occlusion heap");
    let qh = qh.expect("heap");
    // predicates: [0] = 0, [8] = 5 (app-written, upload memory)
    let pred = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    let occ = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, 256);
    let src = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, 256);
    // SAFETY: 256-byte persistent mappings, before any GPU use.
    unsafe {
        let p = map(&pred).cast::<u64>();
        *p = 0;
        *p.add(1) = 5;
        let s = map(&src);
        for i in 0..256 {
            *s.add(i) = 0xA5;
        }
    }
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // copy k copies 8 bytes to back[8k]; the expected outcome per copy is listed below
    // SAFETY: offsets inside the 256-byte buffers.
    unsafe {
        list.ResolveQueryData(&qh, D3D12_QUERY_TYPE_OCCLUSION, 0, 1, &occ, 0);
        let mut k = 0u64;
        let mut copy = |l: &ID3D12GraphicsCommandList| {
            l.CopyBufferRegion(&back, 8 * k, &src, 0, 8);
            k += 1;
        };
        list.SetPredication(&pred, 0, D3D12_PREDICATION_OP_EQUAL_ZERO); // 0 == 0: skip
        copy(&list); // 0: skipped
        list.SetPredication(&pred, 0, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO);
        copy(&list); // 1: copied
        list.SetPredication(&pred, 8, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO); // 5 != 0: skip
        copy(&list); // 2: skipped
        list.SetPredication(&occ, 0, D3D12_PREDICATION_OP_EQUAL_ZERO); // visible: draw
        copy(&list); // 3: copied
        list.SetPredication(&occ, 0, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO); // visible: skip
        copy(&list); // 4: skipped
        list.SetPredication(None, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
        copy(&list); // 5: copied
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    // SAFETY: 6 u64 of the readback mapping, after the fence.
    let got = unsafe { std::slice::from_raw_parts(map(&back).cast::<u64>(), 6) };
    let copied: Vec<bool> = got.iter().map(|&v| v == 0xA5A5_A5A5_A5A5_A5A5).collect();
    assert_eq!(copied, [false, true, false, true, false, true], "{got:x?}");
}

/// DGS master's Multithreading asks CreateCommandList for ID3D12GraphicsCommandList8 (exit 3
/// on E_NOINTERFACE): lists offer 1..10; an empty render pass, enhanced barriers (none) and
/// the stencil-ref pair record and execute.
#[test]
fn lists_offer_later_interfaces_and_render_passes() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let l8: ID3D12GraphicsCommandList8 =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("CreateCommandList(ID3D12GraphicsCommandList8)");
    let _: ID3D12GraphicsCommandList10 = l8.cast().expect("ID3D12GraphicsCommandList10");
    // SAFETY: an empty pass (no targets), no barrier groups.
    unsafe {
        l8.BeginRenderPass(None, None, D3D12_RENDER_PASS_FLAG_NONE);
        l8.EndRenderPass();
        l8.Barrier(&[]);
        l8.OMSetFrontAndBackStencilRef(3, 3);
        l8.Close().expect("close");
        q.ExecuteCommandLists(&[Some(l8.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
}

/// D3D12CreateVersionedRootSignatureDeserializer (Wicked Engine reads its shaders' embedded
/// root signatures with it): a 1.1 blob gives its 1.1 description back unconverted with the
/// flags kept, a 1.0 description without them, and a 1.2 one with sampler flags 0.
#[test]
fn versioned_root_signature_deserializer() {
    let _devices = crate::com::test_devices::shared();
    let range = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 4,
        BaseShaderRegister: 1,
        RegisterSpace: 0,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: 2,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            },
        },
    };
    // (the exports forward to Wine unless VMMATE_D3D12=vmmate: the implementations directly)
    // SAFETY: a valid description whose pointers outlive the call.
    let model = unsafe { root_signature_model(&desc) }.expect("model");
    let blob = model.serialize().expect("serialize");
    let parsed = RootSignature::parse(&blob).expect("parse");
    let d: ID3D12VersionedRootSignatureDeserializer = VrsDeserializer::new(&parsed).into();
    // SAFETY: COM calls; the descriptions live as long as `d`.
    unsafe {
        let u = &*d.GetUnconvertedRootSignatureDesc();
        assert_eq!(u.Version, D3D_ROOT_SIGNATURE_VERSION_1_1);
        let p = std::slice::from_raw_parts(u.Anonymous.Desc_1_1.pParameters, 2);
        let r = &*p[0].Anonymous.DescriptorTable.pDescriptorRanges;
        assert_eq!((r.NumDescriptors, r.BaseShaderRegister), (4, 1));
        assert_eq!(r.Flags, D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC);
        assert_eq!(
            p[1].Anonymous.Descriptor.Flags,
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC
        );
        let v0 = &*d
            .GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_0)
            .expect("1.0");
        assert_eq!(v0.Version, D3D_ROOT_SIGNATURE_VERSION_1_0);
        assert_eq!(v0.Anonymous.Desc_1_0.NumParameters, 2);
        let v2 = &*d
            .GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_2)
            .expect("1.2");
        assert_eq!(v2.Anonymous.Desc_1_2.NumParameters, 2);
        assert!(
            d.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION(9))
                .is_err()
        );
    }
}

/// Bindless (protocol 1.19, d3d12.md 12.19-12.20): a compute shader with unbounded
/// `ByteAddressBuffer[]` / `RWByteAddressBuffer[]` tables in register spaces reads and writes
/// through the executor's copy of the shader-visible heap: descriptors created into the heap
/// and copied into it from a CPU heap, table handles into the middle of the heap, root
/// constants as indices, an upload-heap source read in place, and a rewrite of the source
/// descriptor between two executes.
#[test]
fn unbounded_tables_read_the_shader_visible_heap() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("unbounded_tables_read_the_shader_visible_heap") {
        return;
    }
    let dev = device12();
    if !executor_runs(&dev, false, "unbounded_tables_read_the_shader_visible_heap") {
        return;
    }
    let cs = include_bytes!("../../../../vmmate-dxil/tests/bindless/bindless-cs_buf.cso");
    let table = |ty, space| D3D12_DESCRIPTOR_RANGE1 {
        RangeType: ty,
        NumDescriptors: u32::MAX,
        BaseShaderRegister: 0,
        RegisterSpace: space,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let ranges = [
        table(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2),
        table(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 5),
    ];
    let tparam = |r: &D3D12_DESCRIPTOR_RANGE1| D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                NumDescriptorRanges: 1,
                pDescriptorRanges: r,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [
        tparam(&ranges[0]),
        tparam(&ranges[1]),
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 1,
                    RegisterSpace: 0,
                    Num32BitValues: 2,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            },
        },
    };
    // SAFETY: a valid description whose pointers outlive the call.
    let blob = unsafe { root_signature_model(&desc) }
        .expect("model")
        .serialize()
        .expect("serialize");
    // SAFETY: plain creation calls with valid arguments.
    let rs: ID3D12RootSignature = unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig");
    let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: cs.as_ptr().cast(),
            BytecodeLength: cs.len(),
        },
        ..Default::default()
    };
    // SAFETY: as above.
    let pso: ID3D12PipelineState =
        unsafe { dev.CreateComputePipelineState(&pso_desc) }.expect("compute PSO");
    const N: u64 = 16; // bytes per buffer: 4 words
    let src = [
        committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256),
        committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256),
    ];
    for (k, s) in src.iter().enumerate() {
        let p = map(s).cast::<u32>();
        // SAFETY: 4 words of the persistent mapping.
        unsafe {
            for i in 0..4 {
                *p.add(i) = 10 * (k as u32 + 1) + i as u32;
            }
        }
    }
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..buffer_desc(256)
            },
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            None,
            &mut out,
        )
    }
    .expect("UAV buffer");
    let out = out.expect("resource");
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, 256);
    let heap_desc = |flags| D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: 16,
        Flags: flags,
        NodeMask: 0,
    };
    // SAFETY: as above.
    let (gheap, cheap): (ID3D12DescriptorHeap, ID3D12DescriptorHeap) = unsafe {
        (
            dev.CreateDescriptorHeap(&heap_desc(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE))
                .expect("shader-visible heap"),
            dev.CreateDescriptorHeap(&heap_desc(D3D12_DESCRIPTOR_HEAP_FLAG_NONE))
                .expect("CPU heap"),
        )
    };
    let inc = u64::from(DESC_INC);
    // SAFETY: COM calls on live heaps.
    let (gcpu, ggpu, ccpu) = unsafe {
        (
            gheap.GetCPUDescriptorHandleForHeapStart(),
            gheap.GetGPUDescriptorHandleForHeapStart(),
            cheap.GetCPUDescriptorHandleForHeapStart(),
        )
    };
    let at = |h: D3D12_CPU_DESCRIPTOR_HANDLE, i: u64| D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: h.ptr + (i * inc) as usize,
    };
    let raw_srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 0,
                NumElements: (N / 4) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    };
    let raw_uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: (N / 4) as u32,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    };
    // SAFETY: views of live resources into live heaps.
    unsafe {
        // source 0 straight into the shader-visible heap at 5; source 1 staged in the CPU
        // heap at 0 and copied in later; the UAV via the CPU heap into record 9
        dev.CreateShaderResourceView(&src[0], Some(&raw_srv), at(gcpu, 5));
        dev.CreateShaderResourceView(&src[1], Some(&raw_srv), at(ccpu, 0));
        dev.CreateUnorderedAccessView(&out, None, Some(&raw_uav), at(ccpu, 1));
        dev.CopyDescriptorsSimple(
            1,
            at(gcpu, 9),
            at(ccpu, 1),
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        );
    }
    let q: ID3D12CommandQueue =
        // SAFETY: as above.
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso) }
            .expect("list");
    // SAFETY: COM calls with live objects; tables at heap records 3 and 9.
    unsafe {
        list.SetDescriptorHeaps(&[Some(gheap.clone())]);
        list.SetComputeRootSignature(&rs);
        list.SetComputeRootDescriptorTable(
            0,
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: ggpu.ptr + 3 * inc,
            },
        );
        list.SetComputeRootDescriptorTable(
            1,
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: ggpu.ptr + 9 * inc,
            },
        );
        // raw[2] = record 5, outs[0] = record 9
        list.SetComputeRoot32BitConstants(2, 2, [2u32, 0].as_ptr().cast(), 0);
        list.Dispatch(1, 1, 1);
        list.CopyBufferRegion(&back, 0, &out, 0, N);
        list.Close().expect("close");
    }
    let run = |v: u64| -> Vec<u32> {
        // SAFETY: COM calls; N bytes of the readback mapping once the fence completed.
        unsafe {
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            q.Signal(&f, v).expect("signal");
            f.SetEventOnCompletion(v, HANDLE::default()).expect("wait");
            let p = map(&back).cast::<u32>();
            (0..4).map(|i| *p.add(i)).collect()
        }
    };
    assert_eq!(run(1), [31, 34, 37, 40], "source 0 through record 5");
    // record 5 now names source 1 (copied from the CPU heap); the GPU is done with it
    // SAFETY: as above.
    unsafe {
        dev.CopyDescriptorsSimple(
            1,
            at(gcpu, 5),
            at(ccpu, 0),
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        );
    }
    assert_eq!(run(2), [61, 64, 67, 70], "source 1 after the rewrite");
}

/// SM 6.6 dynamic resources (`ResourceDescriptorHeap[i]`) under a root signature with
/// CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: the heaps SetDescriptorHeaps set are the shader's
/// (vmmate-dxil corpus sm66_bindless.hlsl CSMain: dst[i] = (src[i] + pairs[i].y) * 2 + 1).
#[test]
fn sm66_shaders_index_the_descriptor_heap_directly() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("sm66_shaders_index_the_descriptor_heap_directly") {
        return;
    }
    let dev = device12();
    if !executor_runs(
        &dev,
        false,
        "sm66_shaders_index_the_descriptor_heap_directly",
    ) {
        return;
    }
    let cs =
        include_bytes!("../../../../vmmate-dxil/tests/corpus/feature/sm66_bindless-CSMain.cso");
    let params = [D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: 4,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    }];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: 1,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAGS(0x400),
            },
        },
    };
    // SAFETY: a valid description whose pointers outlive the call.
    let blob = unsafe { root_signature_model(&desc) }
        .expect("model")
        .serialize()
        .expect("serialize");
    // SAFETY: plain creation calls with valid arguments.
    let rs: ID3D12RootSignature = unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig");
    let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: cs.as_ptr().cast(),
            BytecodeLength: cs.len(),
        },
        ..Default::default()
    };
    // SAFETY: as above.
    let pso: ID3D12PipelineState =
        unsafe { dev.CreateComputePipelineState(&pso_desc) }.expect("compute PSO");
    let src = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    let pairs = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 512);
    // SAFETY: the persistent mappings, 64 words and 64 pairs.
    unsafe {
        let (s, p) = (map(&src).cast::<u32>(), map(&pairs).cast::<u32>());
        for i in 0..64 {
            *s.add(i) = i as u32;
            *p.add(2 * i) = 0;
            *p.add(2 * i + 1) = 1000 + i as u32;
        }
    }
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..buffer_desc(256)
            },
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            None,
            &mut out,
        )
    }
    .expect("UAV buffer");
    let out = out.expect("resource");
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, 256);
    // SAFETY: as above.
    let heap: ID3D12DescriptorHeap = unsafe {
        dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 32,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })
    }
    .expect("heap");
    let inc = u64::from(DESC_INC);
    // SAFETY: COM call on a live heap.
    let cpu = unsafe { heap.GetCPUDescriptorHandleForHeapStart() };
    let at = |i: u64| D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: cpu.ptr + (i * inc) as usize,
    };
    let srv = |stride: u32| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: if stride == 0 {
            DXGI_FORMAT_R32_TYPELESS
        } else {
            DXGI_FORMAT_UNKNOWN
        },
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: 0,
                NumElements: 64,
                StructureByteStride: stride,
                Flags: if stride == 0 {
                    D3D12_BUFFER_SRV_FLAG_RAW
                } else {
                    D3D12_BUFFER_SRV_FLAG_NONE
                },
            },
        },
    };
    let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: 64,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: D3D12_BUFFER_UAV_FLAG_RAW,
            },
        },
    };
    // SAFETY: views of live resources into a live heap.
    unsafe {
        dev.CreateShaderResourceView(&src, Some(&srv(0)), at(7));
        dev.CreateShaderResourceView(&pairs, Some(&srv(8)), at(8));
        dev.CreateUnorderedAccessView(&out, None, Some(&uav), at(20));
    }
    // SAFETY: as above.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso) }
            .expect("list");
    // SAFETY: COM calls with live objects; P = (tex, smp, buf 7, outbuf 20).
    let got: Vec<u32> = unsafe {
        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.SetComputeRootSignature(&rs);
        list.SetComputeRoot32BitConstants(0, 4, [0u32, 0, 7, 20].as_ptr().cast(), 0);
        list.Dispatch(1, 1, 1);
        list.CopyBufferRegion(&back, 0, &out, 0, 256);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
        let p = map(&back).cast::<u32>();
        (0..64).map(|i| *p.add(i)).collect()
    };
    let want: Vec<u32> = (0..64).map(|i| (i + 1000 + i) * 2 + 1).collect();
    assert_eq!(got, want);
}

/// Tessellation through a graphics PSO (protocol 1.20, d3d12.md 12.22-12.23): VS + HS + DS + PS
/// (vmmate-dxil tests/tess, DXC) under a root signature with root constants (b0: factors and
/// mode) and an unbounded SRV table in space 1 (a compact layout: the shaders bind through slot
/// maps, the table as a heap range in the hull and domain stages). Two triangle patches drawn
/// with a 3-control-point patch list: the domain location colours them (plain pair), and the
/// heap pair reads records `mode` (patch-constant function) and `mode + 1` (domain shader).
/// A hull shader without a domain shader is E_INVALIDARG.
#[test]
fn tessellated_pipelines_draw_patches() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("tessellated_pipelines_draw_patches") {
        return;
    }
    let dev = device12();
    if !executor_runs(&dev, true, "tessellated_pipelines_draw_patches") {
        return;
    }
    macro_rules! cso {
        ($n:literal) => {
            include_bytes!(concat!("../../../../vmmate-dxil/tests/tess/", $n, ".cso"))
        };
    }
    let (vs, ps) = (&cso!("vs")[..], &cso!("ps")[..]);
    let (hs, ds) = (&cso!("hs_tri")[..], &cso!("ds_tri")[..]);
    let (hsh, dsh) = (&cso!("hs_tri_heap")[..], &cso!("ds_tri_heap")[..]);
    let range = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: u32::MAX,
        BaseShaderRegister: 0,
        RegisterSpace: 1,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 8,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
            },
        },
    };
    // SAFETY: a valid description whose pointers outlive the call.
    let blob = unsafe { root_signature_model(&desc) }
        .expect("model")
        .serialize()
        .expect("serialize");
    // SAFETY: plain creation calls with valid arguments.
    let rs: ID3D12RootSignature = unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig");
    let elements = [
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows_core::s!("POSITION"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows_core::s!("COLOR"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 8,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
    ];
    let code = |c: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: c.as_ptr().cast(),
        BytecodeLength: c.len(),
    };
    let none = D3D12_SHADER_BYTECODE::default();
    let pso_desc = |h: D3D12_SHADER_BYTECODE, d: D3D12_SHADER_BYTECODE| {
        let mut p = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            VS: code(vs),
            PS: code(ps),
            HS: h,
            DS: d,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: elements.as_ptr(),
                NumElements: elements.len() as u32,
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        p.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        p.BlendState.RenderTarget[0].RenderTargetWriteMask = 0xf;
        p
    };
    let create = |d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC| {
        // SAFETY: a valid description whose pointers outlive the call.
        unsafe { dev.CreateGraphicsPipelineState::<ID3D12PipelineState>(d) }
    };
    let lone = pso_desc(code(hs), none);
    assert_eq!(
        create(&lone).err().map(|e| e.code()),
        Some(E_INVALIDARG),
        "a hull shader without a domain shader"
    );
    let mut tri = pso_desc(code(hs), code(ds));
    tri.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    assert_eq!(
        create(&tri).err().map(|e| e.code()),
        Some(E_INVALIDARG),
        "hull and domain shaders without the patch topology type"
    );
    let descs = [pso_desc(code(hs), code(ds)), pso_desc(code(hsh), code(dsh))];
    let psos: Vec<ID3D12PipelineState> = descs
        .iter()
        .map(|d| create(d).expect("tessellation PSO"))
        .collect();
    for d in descs.into_iter().chain([lone, tri]) {
        drop(std::mem::ManuallyDrop::into_inner(d.pRootSignature));
    }
    // two triangle patches side by side (clockwise on screen), 24-byte vertices
    #[rustfmt::skip]
    let verts: [f32; 36] = [
        -1.0, -1.0,  1.0, 0.0, 0.0, 1.0,
        -0.5,  1.0,  0.0, 1.0, 0.0, 1.0,
         0.0, -1.0,  0.0, 0.0, 1.0, 1.0,
         0.0, -1.0,  1.0, 0.0, 0.0, 1.0,
         0.5,  1.0,  0.0, 1.0, 0.0, 1.0,
         1.0, -1.0,  0.0, 0.0, 1.0, 1.0,
    ];
    let vb = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    // tint records: black, red, green
    let tints = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    // SAFETY: the persistent mappings hold 256 bytes each.
    unsafe {
        std::ptr::copy_nonoverlapping(verts.as_ptr(), map(&vb).cast::<f32>(), verts.len());
        let t: [f32; 12] = [0., 0., 0., 1., 1., 0., 0., 1., 0., 1., 0., 1.];
        std::ptr::copy_nonoverlapping(t.as_ptr(), map(&tints).cast::<f32>(), t.len());
    }
    let (w, h, pitch) = (16u32, 16u32, 256u32);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut rt: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
            D3D12_RESOURCE_STATE_RENDER_TARGET,
            None,
            &mut rt,
        )
    }
    .expect("render target");
    let rt = rt.expect("render target");
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, u64::from(pitch * h));
    // SAFETY: plain creation calls with valid arguments.
    let (rtvs, srvs): (ID3D12DescriptorHeap, ID3D12DescriptorHeap) = unsafe {
        (
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .expect("RTV heap"),
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 8,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .expect("SRV heap"),
        )
    };
    let inc = DESC_INC as usize;
    // SAFETY: COM calls on live heaps and resources.
    let (rtv, scpu, sgpu) = unsafe {
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        dev.CreateRenderTargetView(&rt, None, rtv);
        let scpu = srvs.GetCPUDescriptorHandleForHeapStart();
        for i in 0..3usize {
            let v = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: i as u64,
                        NumElements: 1,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                    },
                },
            };
            let at = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: scpu.ptr + i * inc,
            };
            dev.CreateShaderResourceView(&tints, Some(&v), at);
        }
        (rtv, scpu, srvs.GetGPUDescriptorHandleForHeapStart())
    };
    let _ = scpu;
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            Width: w,
            Height: h,
            Depth: 1,
            RowPitch: pitch,
        },
    };
    let mut fence = 0u64;
    // one frame with `pso` and root constants (edges 3, inside 3, `mode`): the pixels
    let mut frame = |pso: &ID3D12PipelineState, mode: u32| -> Vec<[u8; 4]> {
        let three = 3.0f32.to_bits();
        let consts = [three, three, three, 0, three, 0, mode, 0];
        let lb = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(back.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: fp,
            },
        };
        let lt = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(rt.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        fence += 1;
        // SAFETY: COM calls with live objects; arrays outlive the calls; the readback
        // mapping is read once the fence completed.
        let px = unsafe {
            alloc.Reset().expect("reset");
            let list: ID3D12GraphicsCommandList = dev
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, pso)
                .expect("list");
            list.SetDescriptorHeaps(&[Some(srvs.clone())]);
            list.SetGraphicsRootSignature(&rs);
            list.SetGraphicsRoot32BitConstants(0, 8, consts.as_ptr().cast(), 0);
            list.SetGraphicsRootDescriptorTable(1, sgpu);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.ClearRenderTargetView(rtv, &[0.0, 0.0, 1.0, 1.0], None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.RSSetScissorRects(&[RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST);
            list.IASetVertexBuffers(
                0,
                Some(&[D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: vb.GetGPUVirtualAddress(),
                    SizeInBytes: (verts.len() * 4) as u32,
                    StrideInBytes: 24,
                }]),
            );
            list.DrawInstanced(6, 1, 0, 0);
            list.CopyTextureRegion(&lb, 0, 0, 0, &lt, None);
            list.Close().expect("close");
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            q.Signal(&f, fence).expect("signal");
            f.SetEventOnCompletion(fence, HANDLE::default())
                .expect("wait");
            let p = map(&back);
            (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let o = (y * pitch + x * 4) as usize;
                    [*p.add(o), *p.add(o + 1), *p.add(o + 2), *p.add(o + 3)]
                })
                .collect::<Vec<_>>()
        };
        for l in [lb, lt] {
            drop(std::mem::ManuallyDrop::into_inner(l.pResource));
        }
        px
    };
    let at = |p: &[[u8; 4]], x: u32, y: u32| p[(y * w + x) as usize];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    let p = frame(&psos[0], 0);
    // near control point 0 (bottom-left of the left patch): u ~ 1, red dominates
    let bl = at(&p, 1, 14);
    assert!(bl[0] > 150 && bl[1] < 100, "near p0: {bl:?}");
    let top = at(&p, 3, 3);
    assert!(top[1] > 150 && top[0] < 100, "near p1: {top:?}");
    assert_eq!(at(&p, 15, 0), BLUE, "outside the patches");
    // the heap pair: record 1 (red) in the patch constants, record 2 (green) in the DS
    let p = frame(&psos[1], 1);
    assert_eq!(at(&p, 4, 12), [255, 255, 0, 255], "left patch");
    assert_eq!(at(&p, 12, 12), [255, 255, 0, 255], "right patch");
    assert_eq!(at(&p, 15, 0), BLUE);
}

/// Null out pointers of the D3D12 retval methods (`retval_guards`): GetTimestampFrequency,
/// CreateSharedHandle / OpenSharedHandleByName, GetCachedBlob, GetRootSignatureDescAtVersion
/// and the D3D11 fence's CreateSharedHandle answer E_INVALIDARG instead of a fault inside
/// windows-rs; non-null pointers still work.
#[test]
fn retval_methods_answer_null_out_pointers() {
    let _devices = crate::com::test_devices::shared();
    use std::ptr::null_mut;
    fn vt<'a, V>(p: *mut c_void) -> &'a V {
        // SAFETY: a live interface pointer of the vtable type V (the callers name it).
        unsafe { &**(p as *const *const V) }
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: COM calls on our device with valid descriptions.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: COM call on our device.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    let d10: ID3D12Device10 = dev.cast().expect("ID3D12Device10");
    let code: Vec<u8> = crate::com::dev11x_tests::CS_STORE_42
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect();
    let blob = RootSignature::default()
        .serialize()
        .expect("empty root signature");
    // SAFETY: a valid blob (a compute pipeline needs a root signature: VMMATE_D3D12_VALIDATE).
    let rs: ID3D12RootSignature =
        unsafe { dev.CreateRootSignature(0, &blob) }.expect("root signature");
    let cdesc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: code.len(),
        },
        ..Default::default()
    };
    // SAFETY: a valid description; `code` outlives the call.
    let pso: ID3D12PipelineState =
        unsafe { dev.CreateComputePipelineState(&cdesc) }.expect("compute PSO");
    let parsed = RootSignature::parse(&blob).expect("parse");
    let ds = VrsDeserializer::com(&parsed);
    // SAFETY: the objects' own vtables; null or valid out pointers.
    unsafe {
        let p = q.as_raw();
        let v = vt::<ID3D12CommandQueue_Vtbl>(p);
        assert_eq!((v.GetTimestampFrequency)(p, null_mut()), E_INVALIDARG);
        let mut hz = 0u64;
        assert!((v.GetTimestampFrequency)(p, &mut hz).is_ok());
        assert!(hz > 0);

        let p = d10.as_raw();
        let v = vt::<ID3D12Device10_Vtbl>(p);
        let dv = &v
            .base__
            .base__
            .base__
            .base__
            .base__
            .base__
            .base__
            .base__
            .base__
            .base__;
        assert_eq!(
            (dv.CreateSharedHandle)(
                p,
                f.as_raw(),
                std::ptr::null(),
                0x1000_0000,
                PCWSTR::null(),
                null_mut()
            ),
            E_INVALIDARG
        );
        assert_eq!(
            (dv.OpenSharedHandleByName)(p, windows::core::w!("x"), 0x1000_0000, null_mut()),
            E_INVALIDARG
        );

        let p = pso.as_raw();
        let v = vt::<ID3D12PipelineState_Vtbl>(p);
        assert_eq!((v.GetCachedBlob)(p, null_mut()), E_INVALIDARG);

        let p = ds.as_raw();
        let v = vt::<ID3D12VersionedRootSignatureDeserializer_Vtbl>(p);
        assert_eq!(
            (v.GetRootSignatureDescAtVersion)(p, D3D_ROOT_SIGNATURE_VERSION_1_1, null_mut()),
            E_INVALIDARG
        );
        let mut out = std::ptr::null_mut();
        assert!(
            (v.GetRootSignatureDescAtVersion)(p, D3D_ROOT_SIGNATURE_VERSION_1_1, &mut out).is_ok()
        );
        assert!(!out.is_null());
    }
    // the D3D11 fence (ID3D11Device5::CreateFence on our D3D11 device)
    let (d11, _ctx) = crate::com::release_tests::device();
    let d5: ID3D11Device5 = d11.cast().expect("ID3D11Device5");
    let mut f11: Option<ID3D11Fence> = None;
    // SAFETY: COM call with a valid out pointer.
    unsafe { d5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f11) }.expect("D3D11 fence");
    let f11 = f11.expect("D3D11 fence");
    // SAFETY: the fence's own vtable; a null out pointer.
    unsafe {
        let p = f11.as_raw();
        let v = vt::<ID3D11Fence_Vtbl>(p);
        assert_eq!(
            (v.CreateSharedHandle)(p, std::ptr::null(), 0x1000_0000, PCWSTR::null(), null_mut()),
            E_INVALIDARG
        );
    }
}

fn uma_props() -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    }
}

fn uma_texture(dev: &ID3D12Device, d: &D3D12_RESOURCE_DESC) -> ID3D12Resource {
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &uma_props(),
            D3D12_HEAP_FLAG_NONE,
            d,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut tex,
        )
    }
    .expect("texture in a UMA heap");
    tex.expect("texture")
}

/// Write/ReadFromSubresource on a UMA heap texture (review of d3d12-tess4): a box past the
/// subresource is E_INVALIDARG (its rows are not the app's data), ReadFromSubresource gives
/// back what WriteToSubresource wrote (whole subresource, and a box at the app's pitch), a
/// mip past the first reads its own size, and an empty box does nothing.
#[test]
fn uma_heap_textures_read_back_and_bound_boxes() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("uma_heap_textures_read_back_and_bound_boxes") {
        return;
    }
    use windows::Win32::Foundation::E_INVALIDARG;
    let dev = device12();
    let (w, h) = (16u32, 8u32);
    let mut d = tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE);
    d.MipLevels = 2;
    let tex = uma_texture(&dev, &d);
    let pat = |x: u32, y: u32, c: u32| ((x * 7 + y * 13 + c * 5 + 3) & 0xff) as u8;
    let rows: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).flat_map(move |x| (0..4).map(move |c| pat(x, y, c))))
        .collect();
    let bx = |l, t, r, b| D3D12_BOX {
        left: l,
        top: t,
        front: 0,
        right: r,
        bottom: b,
        back: 1,
    };
    // SAFETY: live texture; the app buffers hold the boxes' rows at the pitches passed.
    unsafe {
        tex.WriteToSubresource(0, None, rows.as_ptr().cast(), w * 4, w * 4 * h)
            .expect("whole subresource");
        for b in [
            bx(0, 0, u32::MAX, 1),
            bx(0, 0, w + 1, 1),
            bx(0, 0, 1, h + 1),
        ] {
            let e = tex
                .WriteToSubresource(0, Some(&b), rows.as_ptr().cast(), w * 4, 0)
                .expect_err("box past the subresource");
            assert_eq!(e.code(), E_INVALIDARG);
        }
        // mip 1 is 8 x 4: a 16-wide box is outside it
        assert!(
            tex.WriteToSubresource(1, Some(&bx(0, 0, w, 1)), rows.as_ptr().cast(), w * 4, 0)
                .is_err()
        );
        let mut deep = bx(0, 0, 1, 1);
        deep.back = 2;
        assert!(
            tex.WriteToSubresource(0, Some(&deep), rows.as_ptr().cast(), 4, 4)
                .is_err(),
            "a 2D box two slices deep"
        );
        // an empty box writes nothing (and is no error)
        tex.WriteToSubresource(0, Some(&bx(3, 0, 3, 1)), rows.as_ptr().cast(), 4, 0)
            .expect("empty box");

        let mut got = vec![0u8; rows.len()];
        tex.ReadFromSubresource(got.as_mut_ptr().cast(), w * 4, w * 4 * h, 0, None)
            .expect("read whole");
        assert_eq!(got, rows, "whole subresource round trip");
        // a box (x 2..6, y 1..3) into a 64-byte pitch
        let mut part = vec![0u8; 64 * 2];
        tex.ReadFromSubresource(part.as_mut_ptr().cast(), 64, 128, 0, Some(&bx(2, 1, 6, 3)))
            .expect("read box");
        for y in 0..2u32 {
            for x in 0..4u32 {
                for c in 0..4u32 {
                    assert_eq!(
                        part[(y * 64 + x * 4 + c) as usize],
                        pat(x + 2, y + 1, c),
                        "box texel {x},{y} channel {c}"
                    );
                }
            }
        }
        let e = tex
            .ReadFromSubresource(
                part.as_mut_ptr().cast(),
                64,
                128,
                0,
                Some(&bx(0, 0, w, h + 1)),
            )
            .expect_err("read box past the subresource");
        assert_eq!(e.code(), E_INVALIDARG);
        assert!(
            tex.ReadFromSubresource(part.as_mut_ptr().cast(), 64, 128, 2, None)
                .is_err(),
            "subresource 2 of a 2-mip texture"
        );
        // mip 1: 8 x 4 of its own
        let m1: Vec<u8> = (0..32u32 * 4).map(|i| (i * 3 + 1) as u8).collect();
        tex.WriteToSubresource(1, None, m1.as_ptr().cast(), 32, 128)
            .expect("mip 1");
        let mut g1 = vec![0u8; m1.len()];
        tex.ReadFromSubresource(g1.as_mut_ptr().cast(), 32, 128, 1, None)
            .expect("read mip 1");
        assert_eq!(g1, m1);
    }
}

/// A planar video texture (NV12) in a UMA heap: D3D12 subresource 1 is the chroma plane
/// (plane slice 1), written and read on its own (8 x 4 R8G8 for a 16 x 8 texture) without
/// touching the luma plane (subresource 0); subresource 2 is past both planes.
#[test]
fn uma_heap_planar_textures_take_plane_slices() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let (w, h) = (16u32, 8u32);
    let mut d = tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE);
    d.Format = DXGI_FORMAT_NV12;
    let tex = uma_texture(&dev, &d);
    let luma: Vec<u8> = (0..w * h).map(|i| (i * 5 + 2) as u8).collect();
    let chroma: Vec<u8> = (0..(w / 2) * (h / 2) * 2)
        .map(|i| (i * 9 + 7) as u8)
        .collect();
    // SAFETY: live texture; the buffers hold each plane's rows at the pitches passed.
    unsafe {
        tex.WriteToSubresource(0, None, luma.as_ptr().cast(), w, w * h)
            .expect("luma plane");
        tex.WriteToSubresource(1, None, chroma.as_ptr().cast(), w, w * h / 2)
            .expect("chroma plane");
        assert!(
            tex.WriteToSubresource(2, None, chroma.as_ptr().cast(), w, 0)
                .is_err()
        );
        let mut gl = vec![0u8; luma.len()];
        tex.ReadFromSubresource(gl.as_mut_ptr().cast(), w, w * h, 0, None)
            .expect("read luma");
        assert_eq!(gl, luma, "luma plane untouched by the chroma write");
        let mut gc = vec![0u8; chroma.len()];
        tex.ReadFromSubresource(gc.as_mut_ptr().cast(), w, w * h / 2, 1, None)
            .expect("read chroma");
        assert_eq!(gc, chroma);
    }
}

/// Planar video textures have one mip (D3D: NV12 / P010 MipLevels must be 1), so Write/
/// ReadFromSubresource never see a planar subresource at mip > 0: a 2-mip NV12 texture is
/// refused at creation (E_INVALIDARG), and with one mip subresource 1 is the chroma plane.
#[test]
fn uma_heap_planar_textures_have_one_mip() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let mut d = tex2d(32, 16, 1, D3D12_RESOURCE_FLAG_NONE);
    d.Format = DXGI_FORMAT_NV12;
    d.MipLevels = 2;
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    let r = unsafe {
        dev.CreateCommittedResource(
            &uma_props(),
            D3D12_HEAP_FLAG_NONE,
            &d,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut tex,
        )
    };
    assert_eq!(r.map_err(|e| e.code()), Err(E_INVALIDARG), "2-mip NV12");
    assert!(tex.is_none());
}

/// Textures placed in a CPU-visible custom heap are GPU textures of their own: each one's
/// bytes count against the live heap budget (aliases at one offset included) until it is
/// released.
#[test]
fn uma_heap_placed_textures_count_against_live_heaps() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: 4 << 20,
        Properties: uma_props(),
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_NONE,
    };
    let mut h: Option<ID3D12Heap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateHeap(&desc, &mut h) }.expect("UMA heap");
    let h = h.expect("heap");
    let before = super::objects::live_heap_bytes();
    let d = tex2d(64, 64, 1, D3D12_RESOURCE_FLAG_NONE);
    let a = placed(&dev, &h, 0, &d).expect("a");
    let one = super::objects::live_heap_bytes() - before;
    assert!(
        one >= 64 * 64 * 4,
        "a placed UMA texture counts {one} bytes"
    );
    let b = placed(&dev, &h, 0, &d).expect("an alias at the same offset");
    assert_eq!(super::objects::live_heap_bytes() - before, 2 * one);
    drop((a, b));
    assert_eq!(super::objects::live_heap_bytes(), before);
}

/// Review 2026-11-03 (b3-dx12 MED3): a device's caps answers are fixed when it is created
/// (`Core::caps`), so CheckFeatureSupport answers the same while its recorder is busy on
/// another thread (engines cache the first answer).
#[test]
fn caps_answers_do_not_depend_on_a_busy_recorder() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let sm = |dev: &ID3D12Device| {
        let mut s = D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: D3D_SHADER_MODEL_6_7,
        };
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        // SAFETY: the structs and their exact sizes.
        unsafe {
            dev.CheckFeatureSupport(
                D3D12_FEATURE_SHADER_MODEL,
                (&raw mut s).cast(),
                size_of::<D3D12_FEATURE_DATA_SHADER_MODEL>() as u32,
            )
            .expect("SHADER_MODEL");
            dev.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS1,
                (&raw mut o1).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS1>() as u32,
            )
            .expect("OPTIONS1");
        }
        (s.HighestShaderModel.0, o1.WaveOps.as_bool())
    };
    let free = sm(&dev);
    let d = dev.cast_object_ref::<D12Device>().expect("our device");
    let busy = {
        let _held = d.core.gpu.lock().expect("recorder");
        let dev2 = dev.clone();
        std::thread::spawn(move || sm(&dev2))
            .join()
            .expect("query thread")
    };
    assert_eq!(free, busy);
    assert_eq!(free.0, d.core.caps.highest_shader_model as i32);
}

/// The forward-progress tests need `VMMATE_D3D12_PROGRESS=1` in the test's environment (the
/// switch is read once per process): without it each says so and passes.
fn progress_test(test: &str) -> bool {
    if !progress_on() {
        eprintln!("{test}: skipped: VMMATE_D3D12_PROGRESS=1 is not set");
    }
    progress_on()
}

fn reaches(f: &ID3D12Fence, value: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < end {
        // SAFETY: plain getter.
        if unsafe { f.GetCompletedValue() } >= value {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    false
}

fn queues_and_fences(dev: &ID3D12Device) -> [(ID3D12CommandQueue, ID3D12Fence); 2] {
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    std::array::from_fn(|_| {
        // SAFETY: plain creation calls with valid arguments.
        unsafe {
            (
                dev.CreateCommandQueue(&desc).expect("queue"),
                dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence"),
            )
        }
    })
}

/// Wait-before-signal: the queue's later Signal stays held until the CPU signals; what the
/// other queue does goes on meanwhile.
#[test]
fn queue_wait_holds_the_queue_until_a_cpu_signal() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("queue_wait_holds_the_queue_until_a_cpu_signal") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (q2, f2)] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe {
        q1.Wait(&f1, 1).expect("wait");
        q1.Signal(&f2, 1).expect("signal");
        q2.Signal(&f2, 0).expect("other queue");
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
    // SAFETY: plain getter.
    assert_eq!(unsafe { f2.GetCompletedValue() }, 0, "ran past the wait");
    // SAFETY: a CPU signal on a live fence.
    unsafe { f1.Signal(1) }.expect("cpu signal");
    assert!(reaches(&f2, 1), "held work never ran");
}

/// Wait-before-signal across queues, and through a chain: q1 waits for what q2 signals later.
#[test]
fn queue_wait_is_met_by_a_later_signal_on_another_queue() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("queue_wait_is_met_by_a_later_signal_on_another_queue") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (q2, f2)] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe {
        q1.Wait(&f1, 1).expect("wait");
        q1.Signal(&f2, 1).expect("signal");
        q2.Wait(&f2, 1).expect("second wait");
        q2.Signal(&f2, 2).expect("behind the second wait");
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    // SAFETY: plain getter.
    assert_eq!(unsafe { f2.GetCompletedValue() }, 0, "ran past the wait");
    let [(q3, _), _] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe { q3.Signal(&f1, 1) }.expect("the unblocking signal");
    assert!(reaches(&f2, 2), "the chain did not run");
}

/// A queue released with work held behind a gate runs that work.
#[test]
fn a_released_queue_runs_its_held_work() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("a_released_queue_runs_its_held_work") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (_, f2)] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe {
        q1.Wait(&f1, 1).expect("wait");
        q1.Signal(&f2, 1).expect("signal");
    }
    drop(q1);
    assert!(reaches(&f2, 1), "held work lost with its queue");
}

/// A fence released with a Wait on it still held, its signal already issued: the gate must not
/// close again on it, which would cost the whole limit (`reaches` gives up well before 10 s).
#[test]
fn a_released_fence_does_not_close_a_gate_again() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("a_released_fence_does_not_close_a_gate_again") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (q2, f2)] = queues_and_fences(&dev);
    let [(_, gone), _] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe {
        q2.Signal(&gone, 1).expect("issued");
        q1.Wait(&f1, 1).expect("closes the gate");
        q1.Wait(&gone, 1).expect("held behind it");
        q1.Signal(&f2, 1).expect("held");
    }
    drop(gone);
    // SAFETY: a CPU signal on a live fence.
    unsafe { f1.Signal(1) }.expect("cpu signal");
    assert!(reaches(&f2, 1), "the gate closed again on a released fence");
}

/// CPU access to a texture neither waits for a closed gate nor opens it: only Resize and
/// Present settle the gates.
#[test]
fn cpu_texture_access_leaves_a_closed_gate_alone() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("cpu_texture_access_leaves_a_closed_gate_alone") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (_, f2)] = queues_and_fences(&dev);
    let (w, h) = (16u32, 8u32);
    let tex = uma_texture(&dev, &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_NONE));
    let rows = vec![0x5au8; (w * h * 4) as usize];
    let mut got = vec![0u8; rows.len()];
    let start = std::time::Instant::now();
    // SAFETY: live objects; the buffers hold the whole subresource at the pitches passed.
    unsafe {
        q1.Wait(&f1, 1).expect("wait");
        q1.Signal(&f2, 1).expect("held");
        tex.WriteToSubresource(0, None, rows.as_ptr().cast(), w * 4, w * 4 * h)
            .expect("write");
        tex.ReadFromSubresource(got.as_mut_ptr().cast(), w * 4, w * 4 * h, 0, None)
            .expect("read");
    }
    assert_eq!(got, rows);
    assert!(start.elapsed().as_secs() < 2, "waited for the gate");
    // SAFETY: plain getter.
    assert_eq!(unsafe { f2.GetCompletedValue() }, 0, "the gate was opened");
    // SAFETY: a CPU signal on a live fence.
    unsafe { f1.Signal(1) }.expect("cpu signal");
    assert!(reaches(&f2, 1), "held work never ran");
}

/// A removed device: every fence answers UINT64_MAX, a CPU signal cannot lower it, and a wait
/// for a value nobody will signal ends.
#[test]
fn device_removal_completes_every_fence() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("device_removal_completes_every_fence") {
        return;
    }
    let dev = device12();
    let [(q1, f1), (_, f2)] = queues_and_fences(&dev);
    // SAFETY: live objects.
    unsafe {
        q1.Wait(&f1, 1).expect("wait");
        q1.Signal(&f2, 7).expect("held");
    }
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("ours")
        .core
        .clone();
    core.removed.store(true, Ordering::Relaxed);
    core.on_removed();
    // SAFETY: plain getters and calls on live fences; the null event returns at once now.
    unsafe {
        assert_eq!(f1.GetCompletedValue(), u64::MAX);
        assert_eq!(f2.GetCompletedValue(), u64::MAX);
        f1.Signal(3).expect("cpu signal");
        assert_eq!(f1.GetCompletedValue(), u64::MAX, "lowered");
        f2.SetEventOnCompletion(1 << 40, HANDLE::default())
            .expect("wait");
    }
}

/// Even without `VMMATE_D3D12_PROGRESS`, a removed device poisons existing and later fences
/// at `u64::MAX`, reports an error from `GetDeviceRemovedReason`, completes null-event waits at
/// once, drops later command lists without running their work, and keeps fences at `u64::MAX`
/// after later signals.
#[test]
fn a_removed_device_drops_lists_and_completes_waits() {
    let _devices = crate::com::test_devices::shared();
    const N: u64 = 256;
    let dev = device12();
    let [(q, f), _] = queues_and_fences(&dev);
    let up = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, N);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, N);
    let src = map(&up);
    let dst = map(&back);
    // SAFETY: N bytes of the persistent mappings; the list has not been executed yet.
    unsafe {
        std::ptr::write_bytes(src, 0xAB, N as usize);
    }
    // SAFETY: plain creation calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: live buffers of N bytes each, closing an open command list.
    unsafe {
        list.CopyBufferRegion(&back, 0, &up, 0, N);
        list.Close().expect("close");
    }
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("ours")
        .core
        .clone();
    core.remove("test");
    // SAFETY: plain getters and calls on live objects.
    unsafe {
        assert!(dev.GetDeviceRemovedReason().is_err(), "removed reason");
        assert_eq!(f.GetCompletedValue(), u64::MAX);
        let start = std::time::Instant::now();
        f.SetEventOnCompletion(1 << 40, HANDLE::default())
            .expect("wait");
        let waited = start.elapsed();
        assert!(
            waited < std::time::Duration::from_secs(5),
            "null-event wait blocked after removal: {waited:?}"
        );
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 7).expect("queue signal");
        f.Signal(3).expect("cpu signal");
        core.queue_drain();
        assert_eq!(
            std::slice::from_raw_parts(dst, N as usize),
            &[0u8; N as usize],
            "removed device executed the copy"
        );
        assert_eq!(f.GetCompletedValue(), u64::MAX, "lowered");
        let after: ID3D12Fence = dev
            .CreateFence(0, D3D12_FENCE_FLAG_NONE)
            .expect("later fence");
        assert_eq!(
            after.GetCompletedValue(),
            u64::MAX,
            "fence created after removal"
        );
    }
}

#[test]
fn resize_buffers_on_removed_device_fails_and_keeps_desc() {
    let _devices = crate::com::test_devices::shared();
    let _stand_in = executor_or_stand_in("resize_buffers_on_removed_device_fails_and_keeps_desc");
    let dev = device12();
    let qdesc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: valid description.
    let queue: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&qdesc) }.expect("CreateCommandQueue");
    let mut f = std::ptr::null_mut();
    // SAFETY: out pointer.
    unsafe { crate::com::CreateDXGIFactory1(&IDXGIFactory2::IID, &mut f) }
        .ok()
        .expect("CreateDXGIFactory1");
    // SAFETY: reference returned by CreateDXGIFactory1.
    let factory = unsafe { IDXGIFactory2::from_raw(f) };
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: 320,
        Height: 240,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 3,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        ..Default::default()
    };
    // SAFETY: valid queue and description.
    let sc1 = unsafe { factory.CreateSwapChainForComposition(&queue, &desc, None) }
        .expect("CreateSwapChainForComposition");
    // SAFETY: plain getter on a live swap chain.
    let before = unsafe { sc1.GetDesc1() }.expect("GetDesc1 before");
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("ours")
        .core
        .clone();
    core.remove("test");
    let start = std::time::Instant::now();
    // SAFETY: plain COM call on a live swap chain.
    let err = unsafe {
        sc1.ResizeBuffers(
            2,
            160,
            120,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_SWAP_CHAIN_FLAG(0),
        )
    }
    .expect_err("ResizeBuffers on removed device");
    let waited = start.elapsed();
    assert_eq!(err.code(), DXGI_ERROR_DEVICE_REMOVED);
    assert!(
        waited < std::time::Duration::from_secs(5),
        "ResizeBuffers blocked after removal: {waited:?}"
    );
    // SAFETY: plain getter on a live swap chain.
    let after = unsafe { sc1.GetDesc1() }.expect("GetDesc1 after");
    assert_eq!(after, before, "chain description changed on removed device");
}

#[test]
fn multiple_fence_wait_all_and_any() {
    let _devices = crate::com::test_devices::shared();
    if !progress_test("multiple_fence_wait_all_and_any") {
        return;
    }
    let dev = device12();
    let dev1: ID3D12Device1 = dev.cast().expect("Device1");
    let [(_, f1), (_, f2)] = queues_and_fences(&dev);
    let fences = [Some(f1.clone()), Some(f2.clone())];
    let values = [1u64, 1];
    // SAFETY: plain creation with valid arguments.
    let all = unsafe { CreateEventW(None, true, false, None) }.expect("event");
    // SAFETY: as above.
    let any = unsafe { CreateEventW(None, true, false, None) }.expect("event");
    // SAFETY: two live fences and values; the events outlive the waits.
    unsafe {
        dev1.SetEventOnMultipleFenceCompletion(
            fences.as_ptr(),
            values.as_ptr(),
            2,
            D3D12_MULTIPLE_FENCE_WAIT_FLAG_ALL,
            all,
        )
        .expect("all");
        dev1.SetEventOnMultipleFenceCompletion(
            fences.as_ptr(),
            values.as_ptr(),
            2,
            D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY,
            any,
        )
        .expect("any");
        f1.Signal(1).expect("first");
        assert_eq!(WaitForSingleObject(any, 2000), WAIT_OBJECT_0, "any");
        assert_ne!(
            WaitForSingleObject(all, 50),
            WAIT_OBJECT_0,
            "all, too early"
        );
        f2.Signal(1).expect("second");
        assert_eq!(WaitForSingleObject(all, 2000), WAIT_OBJECT_0, "all");
        // already met, and a null entry refused
        let late = [Some(f1.clone()), None];
        assert!(
            dev1.SetEventOnMultipleFenceCompletion(
                late.as_ptr(),
                values.as_ptr(),
                2,
                D3D12_MULTIPLE_FENCE_WAIT_FLAG_ALL,
                all,
            )
            .is_err()
        );
        let _ = CloseHandle(all);
        let _ = CloseHandle(any);
    }
}

/// VMMATE_D3D12_RASTER off (the default; docs/designs/d3d12-raster.md): the raster answers
/// stay FALSE and OMSetDepthBounds records nothing, so the list replays as before.
#[test]
fn raster_answers_stay_false_with_the_switch_off() {
    use super::list::{Cmd, D12List};
    if crate::com::hostcaps::raster() {
        eprintln!("raster_answers_stay_false_with_the_switch_off: skipped: VMMATE_D3D12_RASTER=1");
        return;
    }
    let dev = device12();
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    let mut o2 = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
    // SAFETY: plain COM calls with structs of the sizes passed.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut o).cast(),
            size_of_val(&o) as u32,
        )
        .expect("OPTIONS");
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS2,
            (&raw mut o2).cast(),
            size_of_val(&o2) as u32,
        )
        .expect("OPTIONS2");
    }
    assert!(!o.ROVsSupported.as_bool());
    assert!(!o.PSSpecifiedStencilRefSupported.as_bool());
    assert!(
        !o.VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation
            .as_bool()
    );
    assert!(!o2.DepthBoundsTestSupported.as_bool());
    // SAFETY: a plain COM call.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("allocator");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList1 =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: a recording list; an inverted range is the app's (D3D12 fails every pixel).
    unsafe {
        list.OMSetDepthBounds(0.9, 0.1);
        list.Close().expect("close");
    }
    let cmds = list
        .cast_object_ref::<D12List>()
        .ok()
        .and_then(|l| l.recorded())
        .expect("our closed list");
    assert!(
        !cmds.0.iter().any(|c| matches!(c, Cmd::DepthBounds(..))),
        "off: nothing recorded"
    );
}

/// A d3dx12-style pipeline stream subobject: the type, then the description at its own
/// alignment, the whole padded to a pointer.
fn subobject<T>(s: &mut Vec<u8>, ty: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, v: &T) {
    s.extend_from_slice(&ty.0.to_le_bytes());
    s.resize(s.len().next_multiple_of(align_of::<T>()), 0);
    // SAFETY: plain-data descriptions viewed as bytes.
    let b = unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) };
    s.extend_from_slice(b);
    s.resize(s.len().next_multiple_of(size_of::<*const c_void>()), 0);
}

/// d3d12-mesh.md with OPTIONS7 at tier 0 (the test default: `VMMATE_D3D12_MESH` off, or no
/// `VMMATE_D3D12_CAPS=next`, or no mesh consumer; Windows' behaviour then): a mesh pipeline stream is
/// E_INVALIDARG, OPTIONS7 answers NOT_SUPPORTED, a DISPATCH_MESH command signature is refused
/// and DispatchMesh on a list records harmlessly, as before. The mesh pipeline path the switch
/// gates (`PsoInner::mesh`, from a stream parsed with mesh shaders on): a pixel shader reading
/// what the mesh shader does not write (D9) and a mesh shader that is not DXIL are
/// E_INVALIDARG; the DGS MeshletRender MS + PS pipeline (its root signature from the MS's
/// RTS0) is created only for a consumer that draws mesh pipelines (`MINOR_MESH`).
#[test]
fn mesh_pipeline_and_dispatch_mesh() {
    let dev = device12();
    macro_rules! cso {
        ($n:literal) => {
            &include_bytes!(concat!(
                "../../../../vmmate-dxil/tests/corpus/mesh/Samples__Desktop__D3D12MeshShaders__src__",
                $n,
                ".cso"
            ))[..]
        };
    }
    let ms = cso!("MeshletRender__MeshletMS.hlsl.main.ms_6_5");
    let ps = cso!("MeshletRender__MeshletPS.hlsl.main.ps_6_0");
    let other_ps = cso!("DynamicLOD__MeshletPS.hlsl.main.ps_6_0");
    let bc = |c: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: c.as_ptr().cast(),
        BytecodeLength: c.len(),
    };
    // SAFETY: plain creation calls with valid arguments.
    let rs: ID3D12RootSignature =
        unsafe { dev.CreateRootSignature(0, ms) }.expect("the mesh shader's RTS0");
    let mut rt = D3D12_RT_FORMAT_ARRAY {
        NumRenderTargets: 1,
        ..Default::default()
    };
    rt.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    let stream = |m: &[u8], p: &[u8]| {
        let mut s = Vec::new();
        subobject(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &rs.as_raw(),
        );
        subobject(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, &bc(m));
        subobject(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, &bc(p));
        subobject(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
            &rt,
        );
        s
    };
    let invalid = |r: windows_core::Result<()>| r.err().map(|e| e.code()) == Some(E_INVALIDARG);
    let d = dev.cast_object_ref::<D12Device>().expect("ours");
    if d.core.caps.mesh_shader_tier == 0 {
        let s = stream(ms, ps);
        let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: s.len(),
            pPipelineStateSubobjectStream: s.as_ptr().cast_mut().cast(),
        };
        let d2: ID3D12Device2 = dev.cast().expect("ID3D12Device2");
        // SAFETY: a valid stream description whose bytes outlive the call.
        let r = unsafe { d2.CreatePipelineState::<ID3D12PipelineState>(&desc) };
        assert!(invalid(r.map(drop)), "a mesh stream at tier 0");
        let mut o7 = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        // SAFETY: a plain COM call with a struct of the size passed.
        unsafe {
            dev.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS7,
                (&raw mut o7).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS7>() as u32,
            )
        }
        .expect("OPTIONS7");
        assert_eq!(o7.MeshShaderTier, D3D12_MESH_SHADER_TIER_NOT_SUPPORTED);
        let arg = D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
            ..Default::default()
        };
        let sd = D3D12_COMMAND_SIGNATURE_DESC {
            ByteStride: 12,
            NumArgumentDescs: 1,
            pArgumentDescs: &arg,
            NodeMask: 0,
        };
        let mut sig: Option<ID3D12CommandSignature> = None;
        // SAFETY: a valid description; no root signature is needed for a draw-only signature.
        let r = unsafe { dev.CreateCommandSignature(&sd, None, &mut sig) };
        assert!(invalid(r), "DISPATCH_MESH at tier 0");
        // SAFETY: plain creation calls with valid arguments.
        let alloc: ID3D12CommandAllocator =
            unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
        // SAFETY: as above.
        let l6: ID3D12GraphicsCommandList6 =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("ID3D12GraphicsCommandList6");
        // SAFETY: a DispatchMesh with no pipeline state set (replayed as skipped).
        unsafe {
            l6.DispatchMesh(1, 1, 1);
            l6.Close().expect("close");
        }
    }
    let mesh = |m: &[u8], p: &[u8]| {
        let s = stream(m, p);
        let Ok(super::stream::StreamPso::Mesh(desc)) = super::stream::parse(&s, true) else {
            panic!("a mesh stream with mesh shaders on");
        };
        super::objects::PsoInner::mesh(&d.core, &desc)
    };
    assert!(
        invalid(mesh(ms, other_ps).map(drop)),
        "PS reads COLOR2, no MS output"
    );
    assert!(
        invalid(mesh(&ms[..64], ps).map(drop)),
        "not a DXIL mesh shader"
    );
    let executes = rec(&d.core.gpu, |r| r.executes_mesh()).unwrap_or(false);
    let p = mesh(ms, ps);
    if !executes {
        assert!(invalid(p.map(drop)), "no consumer of mesh pipelines");
        eprintln!(
            "mesh_pipeline_and_dispatch_mesh: pipeline creation skipped: no consumer at MINOR_MESH"
        );
        return;
    }
    let p = p.expect("the MeshletRender pipeline");
    assert!(p.mesh && p.vs.is_some() && p.amp.is_none() && !p.compute);
}

// ---------------------------------------------------------------- pipeline libraries

/// The pipeline library switch and key for this test's thread, restored on drop.
struct LibSwitch;

impl LibSwitch {
    fn set(on: bool, key: Option<[u8; 32]>) -> Self {
        super::pipelib::TEST_SWITCH.with(|s| s.set(Some(on)));
        super::pipelib::TEST_KEY.with(|k| k.set(Some(key)));
        Self
    }
    fn key(key: Option<[u8; 32]>) {
        super::pipelib::TEST_KEY.with(|k| k.set(Some(key)));
    }
}

impl Drop for LibSwitch {
    fn drop(&mut self) {
        super::pipelib::TEST_SWITCH.with(|s| s.set(None));
        super::pipelib::TEST_KEY.with(|k| k.set(None));
    }
}

const LIB_KEY: [u8; 32] = [0x42; 32];

fn library(dev: &ID3D12Device, blob: &[u8]) -> windows_core::Result<ID3D12PipelineLibrary1> {
    let d1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
    // SAFETY: a valid blob slice.
    unsafe { d1.CreatePipelineLibrary(blob) }
}

fn shader_cache_flags(dev: &ID3D12Device) -> D3D12_SHADER_CACHE_SUPPORT_FLAGS {
    let mut sc = D3D12_FEATURE_DATA_SHADER_CACHE::default();
    // SAFETY: the struct and its exact size.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_SHADER_CACHE,
            (&raw mut sc).cast(),
            size_of_val(&sc) as u32,
        )
    }
    .expect("SHADER_CACHE");
    sc.SupportFlags
}

fn store_42_code() -> Vec<u8> {
    crate::com::dev11x_tests::CS_STORE_42
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

fn compute_desc(code: &[u8]) -> D3D12_COMPUTE_PIPELINE_STATE_DESC {
    D3D12_COMPUTE_PIPELINE_STATE_DESC {
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: code.as_ptr().cast(),
            BytecodeLength: code.len(),
        },
        ..Default::default()
    }
}

fn compute_pso(dev: &ID3D12Device, code: &[u8]) -> ID3D12PipelineState {
    // SAFETY: a valid description; code outlives the call.
    unsafe { dev.CreateComputePipelineState(&compute_desc(code)) }.expect("compute PSO")
}

fn same(a: &ID3D12PipelineState, b: &ID3D12PipelineState) -> bool {
    a.as_raw() == b.as_raw()
}

fn code_of(e: windows_core::Result<impl Sized>) -> Option<HRESULT> {
    e.err().map(|e| e.code())
}

/// The vertex and pixel shaders of the tessellation tests (DXIL) and an empty root signature
/// with the input assembler flag.
struct Gfx {
    rs: ID3D12RootSignature,
    elements: [D3D12_INPUT_ELEMENT_DESC; 2],
    vs: &'static [u8],
    ps: &'static [u8],
}

impl Gfx {
    fn new(dev: &ID3D12Device) -> Self {
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
                    ..Default::default()
                },
            },
        };
        // SAFETY: a valid description without pointers.
        let blob = unsafe { root_signature_model(&desc) }
            .expect("model")
            .serialize()
            .expect("serialize");
        // SAFETY: a valid blob.
        let rs: ID3D12RootSignature =
            unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig");
        let el = |name: windows_core::PCSTR, format, offset| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: name,
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        };
        Self {
            rs,
            elements: [
                el(windows_core::s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
                el(windows_core::s!("COLOR"), DXGI_FORMAT_R32G32B32A32_FLOAT, 8),
            ],
            vs: include_bytes!("../../../../vmmate-dxil/tests/tess/vs.cso"),
            ps: include_bytes!("../../../../vmmate-dxil/tests/tess/ps.cso"),
        }
    }

    fn raster() -> D3D12_RASTERIZER_DESC {
        D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            DepthClipEnable: true.into(),
            ..Default::default()
        }
    }

    fn blend() -> D3D12_BLEND_DESC {
        let mut b = D3D12_BLEND_DESC::default();
        b.RenderTarget[0].RenderTargetWriteMask = 0xf;
        b
    }

    /// A description; drop it with [`Gfx::done`] (it holds a root signature reference).
    fn desc(&self) -> D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        let code = |c: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: c.as_ptr().cast(),
            BytecodeLength: c.len(),
        };
        let mut p = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(self.rs.clone())),
            VS: code(self.vs),
            PS: code(self.ps),
            BlendState: Self::blend(),
            SampleMask: u32::MAX,
            RasterizerState: Self::raster(),
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: self.elements.as_ptr(),
                NumElements: self.elements.len() as u32,
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        p.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        p
    }

    fn done(d: D3D12_GRAPHICS_PIPELINE_STATE_DESC) {
        drop(std::mem::ManuallyDrop::into_inner(d.pRootSignature));
    }

    /// The same pipeline as [`Gfx::desc`] as a d3dx12-style stream (each subobject
    /// pointer-aligned, its description at its own alignment); the subobjects left out keep
    /// the defaults the description spells out.
    fn stream(&self) -> Vec<u8> {
        fn push<T>(s: &mut Vec<u8>, ty: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, v: &T) {
            s.extend_from_slice(&ty.0.to_le_bytes());
            s.resize(s.len().next_multiple_of(align_of::<T>()), 0);
            // SAFETY: plain-data descriptions viewed as bytes.
            let b =
                unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) };
            s.extend_from_slice(b);
            s.resize(s.len().next_multiple_of(size_of::<*const c_void>()), 0);
        }
        let d = self.desc();
        let mut s = Vec::new();
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
            &self.rs.as_raw(),
        );
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, &d.VS);
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, &d.PS);
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT,
            &d.InputLayout,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
            &d.RasterizerState,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND,
            &d.BlendState,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
            &d.DepthStencilState,
        );
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
            &d.PrimitiveTopologyType.0,
        );
        let mut rt = D3D12_RT_FORMAT_ARRAY {
            NumRenderTargets: 1,
            ..Default::default()
        };
        rt.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        push(
            &mut s,
            D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
            &rt,
        );
        // the node mask is not part of the digest
        push(&mut s, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_NODE_MASK, &1u32);
        Self::done(d);
        s
    }
}

fn stream_desc(s: &[u8]) -> D3D12_PIPELINE_STATE_STREAM_DESC {
    D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: s.len(),
        pPipelineStateSubobjectStream: s.as_ptr().cast_mut().cast(),
    }
}

#[test]
fn pipeline_library_switch_off_refuses() {
    let _s = LibSwitch::set(false, Some(LIB_KEY));
    let dev = device12();
    assert_eq!(code_of(library(&dev, &[])), Some(DXGI_ERROR_UNSUPPORTED));
    assert_eq!(shader_cache_flags(&dev), D3D12_SHADER_CACHE_SUPPORT_NONE);
}

#[test]
fn pipeline_library_feature_query_on() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    assert_eq!(shader_cache_flags(&dev), D3D12_SHADER_CACHE_SUPPORT_LIBRARY);
}

#[test]
fn pipeline_library_empty() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let lib = library(&dev, &[]).expect("empty library");
    let _: ID3D12PipelineLibrary = lib.cast().expect("ID3D12PipelineLibrary");
    let mut got: Option<ID3D12Device> = None;
    // SAFETY: a valid out pointer.
    unsafe { lib.GetDevice(&mut got) }.expect("GetDevice");
    assert_eq!(got.map(|d| d.as_raw()), Some(dev.as_raw()));
    // SAFETY: plain COM calls with valid buffers.
    unsafe {
        let n = lib.GetSerializedSize();
        assert_eq!(n, vmmate_d3d12::psolib::MIN_BLOB);
        let mut short = vec![0u8; n - 1];
        assert_eq!(code_of(lib.Serialize(&mut short)), Some(E_INVALIDARG));
        let mut buf = vec![0u8; n + 7];
        lib.Serialize(&mut buf).expect("Serialize");
        assert_eq!(&buf[..8], b"VMPSOLIB");
        let code = store_42_code();
        let r: windows_core::Result<ID3D12PipelineState> =
            lib.LoadComputePipeline(windows_core::w!("none"), &compute_desc(&code));
        assert_eq!(code_of(r), Some(E_INVALIDARG), "unknown name");
        let r: windows_core::Result<ID3D12PipelineState> =
            lib.LoadComputePipeline(PCWSTR::null(), &compute_desc(&code));
        assert_eq!(code_of(r), Some(E_INVALIDARG), "null name");
    }
    // an empty blob reads like no blob
    let bytes = Blob::new().encode(Some(&Key::from_bytes(LIB_KEY)));
    assert!(library(&dev, &bytes).is_ok());
}

use vmmate_d3d12::psolib::{Blob, Key};

#[test]
fn pipeline_library_stores_and_loads_compute() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let lib = library(&dev, &[]).expect("library");
    let code = store_42_code();
    let pso = compute_pso(&dev, &code);
    let name = windows_core::w!("cull");
    // SAFETY: COM calls with valid names and descriptions that outlive them.
    unsafe {
        assert_eq!(
            code_of(lib.StorePipeline(PCWSTR::null(), &pso)),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            code_of(lib.StorePipeline(name, None::<&ID3D12PipelineState>)),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            code_of(lib.StorePipeline(windows_core::w!(""), &pso)),
            Some(E_INVALIDARG)
        );
        lib.StorePipeline(name, &pso).expect("StorePipeline");
        assert_eq!(
            code_of(lib.StorePipeline(name, &pso)),
            Some(E_INVALIDARG),
            "duplicate"
        );
        let got: ID3D12PipelineState = lib
            .LoadComputePipeline(name, &compute_desc(&code))
            .expect("Load");
        assert!(same(&got, &pso), "Load hands the stored PSO back");
        let mut other = compute_desc(&code);
        other.Flags = D3D12_PIPELINE_STATE_FLAG_TOOL_DEBUG;
        let r: windows_core::Result<ID3D12PipelineState> = lib.LoadComputePipeline(name, &other);
        assert_eq!(code_of(r), Some(E_INVALIDARG), "another description");
        let g = Gfx::new(&dev);
        let d = g.desc();
        let r: windows_core::Result<ID3D12PipelineState> = lib.LoadGraphicsPipeline(name, &d);
        assert_eq!(code_of(r), Some(E_INVALIDARG), "kind mismatch");
        Gfx::done(d);
        // the same bytecode in another buffer is the same description
        let copy = code.clone();
        let got2: ID3D12PipelineState = lib
            .LoadComputePipeline(name, &compute_desc(&copy))
            .expect("Load");
        assert!(same(&got2, &pso));
    }
    // a PSO created with the switch off has no digest
    super::pipelib::TEST_SWITCH.with(|s| s.set(Some(false)));
    let plain = compute_pso(&dev, &code);
    super::pipelib::TEST_SWITCH.with(|s| s.set(Some(true)));
    // SAFETY: as above.
    let r = unsafe { lib.StorePipeline(windows_core::w!("plain"), &plain) };
    assert_eq!(code_of(r), Some(E_INVALIDARG));
}

#[test]
fn pipeline_library_stores_and_loads_graphics_and_streams() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let d2: ID3D12Device2 = dev.cast().expect("ID3D12Device2");
    let lib = library(&dev, &[]).expect("library");
    let g = Gfx::new(&dev);
    let d = g.desc();
    let stream = g.stream();
    let sd = stream_desc(&stream);
    // SAFETY: COM calls with descriptions that outlive them.
    unsafe {
        let pso: ID3D12PipelineState = dev.CreateGraphicsPipelineState(&d).expect("graphics PSO");
        let name = windows_core::w!("gbuffer");
        lib.StorePipeline(name, &pso).expect("Store");
        let got: ID3D12PipelineState = lib.LoadGraphicsPipeline(name, &d).expect("Load");
        assert!(same(&got, &pso));
        let got: ID3D12PipelineState = lib.LoadPipeline(name, &sd).expect("LoadPipeline");
        assert!(
            same(&got, &pso),
            "the stream folds into the same description"
        );
        let mut other = g.desc();
        other.RasterizerState.CullMode = D3D12_CULL_MODE_BACK;
        let r: windows_core::Result<ID3D12PipelineState> = lib.LoadGraphicsPipeline(name, &other);
        assert_eq!(code_of(r), Some(E_INVALIDARG));
        Gfx::done(other);
        let code = store_42_code();
        let r: windows_core::Result<ID3D12PipelineState> =
            lib.LoadComputePipeline(name, &compute_desc(&code));
        assert_eq!(code_of(r), Some(E_INVALIDARG), "kind mismatch");
        // a PSO created from the stream loads through the description
        let spso: ID3D12PipelineState = d2.CreatePipelineState(&sd).expect("stream PSO");
        let sname = windows_core::w!("from stream");
        lib.StorePipeline(sname, &spso).expect("Store");
        let got: ID3D12PipelineState = lib.LoadGraphicsPipeline(sname, &d).expect("Load");
        assert!(same(&got, &spso));
    }
    Gfx::done(d);
}

#[test]
fn pipeline_library_round_trips_through_its_blob() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let lib = library(&dev, &[]).expect("library");
    let code = store_42_code();
    let g = Gfx::new(&dev);
    let d = g.desc();
    // SAFETY: COM calls with descriptions and buffers that outlive them.
    unsafe {
        let cpso = compute_pso(&dev, &code);
        let gpso: ID3D12PipelineState = dev.CreateGraphicsPipelineState(&d).expect("graphics PSO");
        lib.StorePipeline(windows_core::w!("c"), &cpso)
            .expect("Store");
        lib.StorePipeline(windows_core::w!("g"), &gpso)
            .expect("Store");
        let mut blob = vec![0u8; lib.GetSerializedSize()];
        lib.Serialize(&mut blob).expect("Serialize");
        let lib2 = library(&dev, &blob).expect("from the blob");
        assert_eq!(lib2.GetSerializedSize(), blob.len());
        // entries without a live PSO serialize too, to the same bytes
        let mut again = vec![0u8; blob.len()];
        lib2.Serialize(&mut again).expect("Serialize");
        assert_eq!(again, blob);
        let c1: ID3D12PipelineState = lib2
            .LoadComputePipeline(windows_core::w!("c"), &compute_desc(&code))
            .expect("Load");
        assert!(!same(&c1, &cpso), "created, not the first library's PSO");
        let c2: ID3D12PipelineState = lib2
            .LoadComputePipeline(windows_core::w!("c"), &compute_desc(&code))
            .expect("Load");
        assert!(same(&c1, &c2), "the first Load's PSO is kept");
        let g1: ID3D12PipelineState = lib2
            .LoadGraphicsPipeline(windows_core::w!("g"), &d)
            .expect("Load");
        let g2: ID3D12PipelineState = lib2
            .LoadGraphicsPipeline(windows_core::w!("g"), &d)
            .expect("Load");
        assert!(same(&g1, &g2));
        let r = lib2.StorePipeline(windows_core::w!("g"), &gpso);
        assert_eq!(
            code_of(r),
            Some(E_INVALIDARG),
            "a name from the blob is taken"
        );

        // refusals: a tampered byte, another key, no key, a keyless blob
        let mismatch = Some(D3D12_ERROR_DRIVER_VERSION_MISMATCH);
        for i in [0, 9, 20, blob.len() - 1] {
            let mut t = blob.clone();
            t[i] ^= 0x10;
            assert_eq!(code_of(library(&dev, &t)), mismatch, "byte {i}");
        }
        assert_eq!(code_of(library(&dev, &blob[..blob.len() - 1])), mismatch);
        LibSwitch::key(Some([0x43; 32]));
        assert_eq!(code_of(library(&dev, &blob)), mismatch, "another key");
        LibSwitch::key(None);
        assert_eq!(code_of(library(&dev, &blob)), mismatch, "no key");
        let mut keyless = vec![0u8; lib.GetSerializedSize()];
        lib.Serialize(&mut keyless).expect("keyless Serialize");
        assert!(keyless.ends_with(&[0; 32]));
        LibSwitch::key(Some(LIB_KEY));
        assert_eq!(code_of(library(&dev, &keyless)), mismatch, "a keyless blob");

        // a null out pointer validates: S_FALSE for a good blob, the error for a bad one
        let d1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
        let create = |b: &[u8]| {
            (Interface::vtable(&d1).CreatePipelineLibrary)(
                d1.as_raw(),
                b.as_ptr().cast(),
                b.len(),
                &ID3D12PipelineLibrary::IID,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(create(&blob), S_FALSE);
        assert_eq!(create(&keyless), D3D12_ERROR_DRIVER_VERSION_MISMATCH);
    }
    Gfx::done(d);
}

#[test]
fn pipeline_library_concurrent_load_misses_keep_one_pso() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let code = store_42_code();
    let lib = library(&dev, &[]).expect("library");
    // SAFETY: COM calls with buffers that outlive them.
    let blob = unsafe {
        lib.StorePipeline(windows_core::w!("c"), &compute_pso(&dev, &code))
            .expect("Store");
        let mut blob = vec![0u8; lib.GetSerializedSize()];
        lib.Serialize(&mut blob).expect("Serialize");
        blob
    };
    for round in 0..8 {
        let lib2 = library(&dev, &blob).expect("from the blob");
        let raw = lib2.as_raw() as usize;
        let gate = std::sync::Barrier::new(2);
        let got: Vec<usize> = std::thread::scope(|t| {
            let load = || {
                // SAFETY: lib2 outlives the scope; the library is free-threaded.
                let ptr = raw as *mut c_void;
                // SAFETY: as above.
                let l =
                    unsafe { ID3D12PipelineLibrary1::from_raw_borrowed(&ptr) }.expect("library");
                gate.wait();
                // SAFETY: a valid name and a description whose code outlives the call.
                let p: ID3D12PipelineState =
                    unsafe { l.LoadComputePipeline(windows_core::w!("c"), &compute_desc(&code)) }
                        .expect("Load");
                p.as_raw() as usize
            };
            let a = t.spawn(load);
            let b = t.spawn(load);
            vec![a.join().expect("thread"), b.join().expect("thread")]
        });
        assert_eq!(
            got[0], got[1],
            "round {round}: both threads get the kept PSO"
        );
        let (hits, misses) = lib2
            .cast_object_ref::<super::pipelib::D12PipelineLibrary>()
            .expect("ours")
            .load_counts();
        assert!(misses <= 2, "round {round}: {misses} misses");
        assert_eq!(hits + misses, 2, "round {round}");
    }
}

#[test]
fn pipeline_library_null_blob_with_a_length_is_invalid() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let d1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
    let mut out: *mut c_void = std::ptr::null_mut();
    // SAFETY: the raw vtable call with a null blob and a valid out pointer.
    let hr = unsafe {
        (Interface::vtable(&d1).CreatePipelineLibrary)(
            d1.as_raw(),
            std::ptr::null(),
            16,
            &ID3D12PipelineLibrary::IID,
            &mut out,
        )
    };
    assert_eq!(hr, E_INVALIDARG);
    assert!(out.is_null());
    // SAFETY: as above, null and empty: a new library.
    let hr = unsafe {
        (Interface::vtable(&d1).CreatePipelineLibrary)(
            d1.as_raw(),
            std::ptr::null(),
            0,
            &ID3D12PipelineLibrary::IID,
            &mut out,
        )
    };
    assert_eq!(hr, S_OK);
    // SAFETY: the library the call returned, released once.
    drop(unsafe { ID3D12PipelineLibrary::from_raw(out) });
}

#[test]
fn pipeline_library_digests_what_stream_folding_drops() {
    use super::stream::Folded;
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let g = Gfx::new(&dev);
    let mut d = g.desc();
    let base = super::pipelib::graphics_digest(&d, &Folded::default()).expect("digest");
    let variants = [
        Folded {
            depth_bounds: true,
            ..Folded::default()
        },
        Folded {
            back_stencil_masks: Some([0x0f, 0xff]),
            ..Folded::default()
        },
        Folded {
            depth_bias: Some(0.5),
            ..Folded::default()
        },
    ];
    let mut seen = vec![base];
    for f in variants {
        let v = super::pipelib::graphics_digest(&d, &f).expect("digest");
        assert!(!seen.contains(&v), "{f:?}");
        seen.push(v);
    }
    // slots past NumRenderTargets are not part of the description
    d.RTVFormats[5] = DXGI_FORMAT_R16_FLOAT;
    assert_eq!(
        super::pipelib::graphics_digest(&d, &Folded::default()),
        Some(base)
    );
    d.RTVFormats[0] = DXGI_FORMAT_R16_FLOAT;
    assert_ne!(
        super::pipelib::graphics_digest(&d, &Folded::default()),
        Some(base)
    );
    Gfx::done(d);
}

#[test]
fn pipeline_library_malformed_blob_with_a_valid_tag_is_invalid() {
    let _s = LibSwitch::set(true, Some(LIB_KEY));
    let dev = device12();
    let mut b = b"VMPSOLIB".to_vec();
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&2u32.to_le_bytes());
    for _ in 0..2 {
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[0x61, 0]);
        b.push(0);
        b.extend_from_slice(&[0; 32]);
    }
    let t = vmmate_d3d12::psolib::tag(&Key::from_bytes(LIB_KEY), &b);
    b.extend_from_slice(&t);
    assert_eq!(
        code_of(library(&dev, &b)),
        Some(E_INVALIDARG),
        "duplicate names"
    );
}

/// PIX without a capture: one empty thread info, so pix3's inline event code never
/// writes, and no replacement block.
#[test]
fn pix_exports_drop_every_event() {
    let ti = D3D12PIXGetThreadInfo();
    assert!(!ti.is_null());
    assert_eq!(D3D12PIXGetThreadInfo(), ti);
    // SAFETY: our static thread info.
    let t = unsafe { &*ti };
    assert!(t.block.is_null() && t.biased_limit.is_null() && t.destination.is_null());
    assert_eq!(D3D12PIXEventsReplaceBlock(ti, 1), 0);
    D3D12PIXNotifyWakeFromFenceSignal(HANDLE::default());
    D3D12PIXReportCounter(w!("vmmate"), 1.0);
}

/// The SDK layer entries fail without touching their arguments.
#[test]
fn sdk_layer_exports_fail_cleanly() {
    let mut out = std::ptr::dangling_mut::<c_void>();
    let hr = D3D12CoreCreateLayeredDevice(
        std::ptr::null(),
        0,
        std::ptr::null(),
        &ID3D12Device::IID,
        &mut out,
    );
    assert_eq!(hr, E_NOTIMPL);
    assert_eq!(out, std::ptr::dangling_mut::<c_void>());
    assert_eq!(D3D12CoreGetLayeredDeviceSize(std::ptr::null(), 0), 0);
    assert_eq!(D3D12CoreRegisterLayers(std::ptr::null(), 0), E_NOTIMPL);
}

/// The DRED data export: version 1.0, no flags, no breadcrumbs.
#[test]
fn dred_export_holds_no_breadcrumbs() {
    let d = &D3D12DeviceRemovedExtendedData.0;
    assert_eq!(d.Version, D3D12_DRED_VERSION_1_0);
    // SAFETY: the 1.0 member of a zeroed union.
    let v = unsafe { d.Anonymous.Dred_1_0 };
    assert_eq!(v.Flags, D3D12_DRED_FLAGS(0));
    assert!(v.pHeadAutoBreadcrumbNode.is_null());
}

/// DP1 M-1 (docs/designs/d3d12-parallel.md section 10): the same closed lists executed with the
/// parallel replay off and forced on (pool workers; in-place buffers not required, the drain has
/// none) put the same effects into the device's stream: uploads with their bytes, copies and
/// clears, in submission order. The lists mix what DP1b moved to workers (copies from upload
/// buffers and upload footprints) with a serial one (a timestamp query) and a short one.
#[test]
fn parallel_replay_gives_the_serial_effects() {
    use vmmate_gpucmd::cmd::{Data, LoadAction};
    use vmmate_gpucmd::{Any, Cmd as G};
    let _devices = crate::com::test_devices::exclusive();
    // the in-process drain even on the Mac: the capturing kick below must be the ring's only
    // consumer (replacing an executor's kick detaches it while its async thread still runs)
    crate::com::NO_EXECUTOR.set(true);
    let dev = device12();
    crate::com::NO_EXECUTOR.set(false);
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("our device")
        .core
        .clone();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = log.clone();
    let fnv = |b: &[u8]| {
        b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
            (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)
        })
    };
    let kick = rec(&core.gpu, |r| {
        r.drain_kick_with(move |a, heap| {
            let e = match a {
                Any::Core(G::UpdateSubresource {
                    id,
                    subresource,
                    dst_box,
                    row_pitch,
                    depth_pitch,
                    data,
                }) => {
                    let bytes = match *data {
                        Data::Inline(b) => b,
                        Data::Heap { offset, len } => heap
                            .get(offset as usize..(offset + len) as usize)
                            .unwrap_or(&[]),
                        Data::None => &[],
                    };
                    format!(
                        "update {id} {subresource} {dst_box:?} {row_pitch} {depth_pitch} {:x}",
                        fnv(bytes)
                    )
                }
                Any::Core(G::ClearRenderTargetView { rtv, color }) => {
                    format!("clear {rtv} {color:?}")
                }
                Any::Core(G::BeginPass { colors, .. }) => {
                    let c: Vec<String> = colors
                        .iter()
                        .filter(|c| c.load == LoadAction::Clear)
                        .map(|c| format!("clear {} {:?}", c.rtv, c.clear))
                        .collect();
                    if c.is_empty() {
                        return;
                    }
                    c.join("; ")
                }
                Any::Ext(
                    e @ (vmmate_gpucmd::Ext::CopyResource { .. }
                    | vmmate_gpucmd::Ext::CopySubresourceRegion { .. }
                    | vmmate_gpucmd::Ext::CopyBufferToTexture { .. }),
                ) => format!("{e:?}"),
                _ => return,
            };
            sink.lock().unwrap().push(e);
        })
    })
    .flatten()
    .expect("capturing kick");
    let _ = rec(&core.gpu, |r| r.set_kick(kick));
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    const N: u64 = 64 << 10;
    let ups: Vec<ID3D12Resource> = (0..3)
        .map(|_| committed(&dev, D3D12_HEAP_TYPE_UPLOAD, N))
        .collect();
    let gpus: Vec<ID3D12Resource> = (0..3)
        .map(|_| committed(&dev, D3D12_HEAP_TYPE_DEFAULT, N))
        .collect();
    for (k, up) in ups.iter().enumerate() {
        let p = map(up);
        // SAFETY: N bytes of the upload mapping; nothing reads it yet.
        unsafe {
            for i in 0..N as usize {
                *p.add(i) = (i as u8).wrapping_mul(31) ^ (k as u8 * 85);
            }
        }
    }
    let (w, h, pitch) = (32u32, 16u32, 256u32);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut tex: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &tex2d(u64::from(w), h, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut tex,
        )
    }
    .expect("texture");
    let tex = tex.expect("texture");
    // SAFETY: as above.
    let rtvs: ID3D12DescriptorHeap = unsafe {
        dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 1,
            ..Default::default()
        })
    }
    .expect("rtv heap");
    // SAFETY: a CPU handle of our heap; the texture is live.
    let rtv = unsafe {
        let h = rtvs.GetCPUDescriptorHandleForHeapStart();
        dev.CreateRenderTargetView(&tex, None, h);
        h
    };
    // SAFETY: as above.
    let qh: ID3D12QueryHeap = unsafe {
        let mut qh: Option<ID3D12QueryHeap> = None;
        dev.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: 2,
                NodeMask: 0,
            },
            &mut qh,
        )
        .expect("query heap");
        qh.expect("query heap")
    };
    let loc_tex = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let loc_up = |r: &ID3D12Resource, off: u64| D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(r.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: off,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    Width: w,
                    Height: h,
                    Depth: 1,
                    RowPitch: pitch,
                },
            },
        },
    };
    // list k: copies from upload buffers (small and over 4 KiB), GPU copies, an upload
    // footprint into the texture and a clear, 40 commands; list 3 also writes a timestamp
    // (serial), list 5 is short (serial)
    let record = |k: usize, n: usize| {
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        // SAFETY: live resources; every range lies inside its buffer.
        unsafe {
            for i in 0..n {
                let (d, s) = ((k + i) % 3, (k + 2 * i) % 3);
                let off = ((i * 4096 + k * 512) as u64) % (N / 2);
                match i % 5 {
                    0 => list.CopyBufferRegion(&gpus[d], off, &ups[s], off / 2, 256),
                    1 => list.CopyBufferRegion(&gpus[d], 0, &ups[s], off, 9000 + i as u64),
                    2 => list.CopyBufferRegion(&gpus[(d + 1) % 3], off, &gpus[d], 0, 1024),
                    3 => {
                        let lu = loc_up(&ups[s], off & !511);
                        list.CopyTextureRegion(&loc_tex, 0, 0, 0, &lu, None);
                    }
                    _ => list.ClearRenderTargetView(
                        rtv,
                        &[k as f32 / 8.0, i as f32 / 64.0, 0.0, 1.0],
                        None,
                    ),
                }
            }
            if k == 3 {
                list.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            }
            list.Close().expect("close");
        }
        list
    };
    let lists: Vec<Option<ID3D12CommandList>> = (0..7)
        .map(|k| Some(record(k, if k == 5 { 8 } else { 40 }).cast().expect("list")))
        .collect();
    let mut v = 0u64;
    // the switch goes back off even when an expect below panics (other tests share the process)
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            super::parallel::TEST_FORCE.store(false, Ordering::Relaxed);
        }
    }
    let _off = Off;
    let mut run = |force: bool| {
        super::parallel::TEST_FORCE.store(force, Ordering::Relaxed);
        log.lock().unwrap().clear();
        v += 1;
        // SAFETY: closed lists of live resources; waits for their fence.
        unsafe {
            q.ExecuteCommandLists(&lists);
            q.Signal(&f, v).expect("signal");
            f.SetEventOnCompletion(v, HANDLE::default()).expect("wait");
        }
        let _ = rec(&core.gpu, |r| r.flush());
        super::parallel::TEST_FORCE.store(false, Ordering::Relaxed);
        std::mem::take(&mut *log.lock().unwrap())
    };
    // a first serial run makes the upload buffers' lazy GPU buffers (ids stay the same)
    let _ = run(false);
    let want = run(false);
    assert!(want.len() > 100, "{want:?}");
    assert!(want.iter().any(|e| e.starts_with("clear")), "{want:?}");
    // upload footprints reach the texture (a GPU copy from in-place memory, or an update)
    assert!(
        want.iter()
            .any(|e| e.starts_with("update") || e.starts_with("CopyBufferToTexture")),
        "{want:?}"
    );
    // the queue thread takes a list itself when no worker has started it: repeat until the
    // workers took a fair share, every run compared
    let before = super::parallel::TEST_ON_WORKERS.load(Ordering::Relaxed);
    let mut runs = 0;
    while super::parallel::TEST_ON_WORKERS.load(Ordering::Relaxed) - before < 10 && runs < 200 {
        let got = run(true);
        runs += 1;
        assert_eq!(got.len(), want.len(), "run {runs}");
        for (i, (a, b)) in got.iter().zip(&want).enumerate() {
            assert_eq!(a, b, "run {runs}, effect {i}");
        }
    }
    let on_workers = super::parallel::TEST_ON_WORKERS.load(Ordering::Relaxed) - before;
    eprintln!(
        "parallel_replay_gives_the_serial_effects: {} effects, {on_workers} lists on workers in {runs} Executes of 7",
        want.len()
    );
    assert!(
        on_workers >= 10,
        "{on_workers} lists on workers in {runs} runs"
    );
}

/// D3D11On12 step A: the 11on12 device is the D3D12 device's own D3D11 device; a
/// default-heap buffer wraps as the D3D11 buffer it executes on (same object, same size), an
/// upload buffer without a D3D11 resource is refused, and a plain D3D11 device wraps nothing.
#[test]
fn d3d11on12_wraps_the_resources_own_d3d11_object() {
    use windows::Win32::Graphics::Direct3D11on12::{D3D11_RESOURCE_FLAGS, ID3D11On12Device};
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let unk: IUnknown = dev.cast().expect("IUnknown");
    let (d11, _ctx, level) = super::on12::create(&unk).expect("11on12 device");
    assert!(level.0 >= D3D_FEATURE_LEVEL_11_0.0);
    let on12: ID3D11On12Device = d11.cast().expect("ID3D11On12Device");
    let buf = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, 4096);
    let mut out: Option<ID3D11Buffer> = None;
    // SAFETY: a live resource and out pointer.
    unsafe {
        on12.CreateWrappedResource(
            &buf,
            &D3D11_RESOURCE_FLAGS::default(),
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COMMON,
            &mut out,
        )
    }
    .expect("CreateWrappedResource");
    let b = out.expect("wrapped buffer");
    let mut desc = D3D11_BUFFER_DESC::default();
    // SAFETY: plain COM call.
    unsafe { b.GetDesc(&mut desc) };
    assert_eq!(desc.ByteWidth, 4096);
    let held = buf
        .cast_object_ref::<super::D12Resource>()
        .expect("ours")
        .inner
        .d11
        .lock()
        .expect("lock")
        .clone()
        .expect("D3D11 resource");
    assert_eq!(
        held.cast::<ID3D11Buffer>().expect("buffer").as_raw(),
        b.as_raw()
    );
    let up = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 4096);
    let mut none: Option<ID3D11Buffer> = None;
    // SAFETY: as above.
    let refused = unsafe {
        on12.CreateWrappedResource(
            &up,
            &D3D11_RESOURCE_FLAGS::default(),
            D3D12_RESOURCE_STATE_GENERIC_READ,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            &mut none,
        )
    };
    assert!(refused.is_err() && none.is_none());
    let plain = crate::com::release_tests::device().0;
    assert_eq!(
        plain.cast::<ID3D11On12Device>().err().map(|e| e.code()),
        Some(E_NOINTERFACE)
    );
    assert!(
        plain
            .cast::<windows::Win32::Graphics::Direct3D11on12::ID3D11On12Device2>()
            .is_err()
    );
    assert!(
        on12.cast::<windows::Win32::Graphics::Direct3D11on12::ID3D11On12Device2>()
            .is_ok()
    );
}

/// OBS1: the stats line's D3D12 counts move at their sites, with no executor needed: a
/// refused pipeline state (bytecode that is neither DXBC nor DXIL) and an ExecuteIndirect
/// without a command signature, counted at each occurrence (the log lines print once).
#[test]
fn completeness_counts_refusals_and_drops() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let c = &crate::stats::COUNTS;
    let (pso0, ref0, ei0, gaps0) = (
        c.d12_pso_refused.get(),
        c.d12_refused.get(),
        c.d12_ei_dropped.get(),
        c.d12_gaps.get(),
    );
    let junk = [0x5au8; 64];
    for _ in 0..2 {
        // SAFETY: a valid description; junk outlives the call.
        let r =
            unsafe { dev.CreateComputePipelineState::<ID3D12PipelineState>(&compute_desc(&junk)) };
        assert!(r.is_err());
    }
    // SAFETY: plain creation calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: no signature and no buffers: the call is dropped at recording.
    unsafe {
        for _ in 0..3 {
            list.ExecuteIndirect(
                None::<&ID3D12CommandSignature>,
                1,
                None::<&ID3D12Resource>,
                0,
                None::<&ID3D12Resource>,
                0,
            );
        }
        list.Close().expect("close");
    }
    // other tests of this binary count at the same time: at least ours
    assert!(c.d12_pso_refused.get() >= pso0 + 2);
    assert!(c.d12_refused.get() >= ref0 + 2);
    assert!(c.d12_ei_dropped.get() >= ei0 + 3);
    assert!(c.d12_gaps.get() >= gaps0 + 3);
}

/// OBS1: a draw and a dispatch replayed with no pipeline state set are skipped and counted.
#[test]
fn completeness_counts_draws_without_a_pipeline_state() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("completeness_counts_draws_without_a_pipeline_state") {
        return;
    }
    let dev = device12();
    let c = &crate::stats::COUNTS;
    let n0 = c.d12_no_pso.get();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // SAFETY: recording into an open list, then executing it and waiting for its fence.
    unsafe {
        list.DrawInstanced(3, 1, 0, 0);
        list.Dispatch(1, 1, 1);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    assert!(c.d12_no_pso.get() >= n0 + 2);
}

/// UE5's root signatures are compact (registers past the slots, other spaces), and a
/// DXBC compute shader under one was E_INVALIDARG, so UE set a null PSO and faulted. An SM 5.0
/// shader's registers bind at their own numbers: Wine's store-42 shader (RWBuffer<int> u0) under
/// a root CBV b14, root constants in space 5 and a UAV table u0-u3 is created, and its dispatch
/// writes 42 through the table; without u0 in the root signature it stays E_INVALIDARG.
#[test]
fn dxbc_compute_under_a_compact_root_signature_binds_its_registers() {
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let code = store_42_code();
    let range = D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
        NumDescriptors: 4,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let cb14 = D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                ShaderRegister: 14,
                RegisterSpace: 0,
                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [
        cb14,
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
        D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 5,
                    Num32BitValues: 4,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        },
    ];
    let root = |params: &[D3D12_ROOT_PARAMETER1]| -> ID3D12RootSignature {
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: 0,
                    pStaticSamplers: std::ptr::null(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAGS(0),
                },
            },
        };
        // SAFETY: a valid description whose pointers outlive the call.
        let blob = unsafe { root_signature_model(&desc) }
            .expect("model")
            .serialize()
            .expect("serialize");
        // SAFETY: a plain creation call with a valid blob.
        unsafe { dev.CreateRootSignature(0, &blob) }.expect("root sig")
    };
    let pso_under = |rs: &ID3D12RootSignature| {
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            ..compute_desc(&code)
        };
        // SAFETY: a valid description; code outlives the call.
        let r = unsafe { dev.CreateComputePipelineState::<ID3D12PipelineState>(&desc) };
        drop(std::mem::ManuallyDrop::into_inner(desc.pRootSignature));
        r
    };
    let no_u0 = root(&[cb14]);
    assert_eq!(
        pso_under(&no_u0).err().map(|e| e.code()),
        Some(E_INVALIDARG),
        "u0 in no root parameter"
    );
    let rs = root(&params);
    let pso = pso_under(&rs).expect("DXBC compute PSO under a compact root signature");
    if !crate::com::executor_or_skip(
        "dxbc_compute_under_a_compact_root_signature_binds_its_registers",
    ) || !executor_runs(
        &dev,
        false,
        "dxbc_compute_under_a_compact_root_signature_binds_its_registers",
    ) {
        return;
    }
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..buffer_desc(256)
            },
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            None,
            &mut out,
        )
    }
    .expect("UAV buffer");
    let out = out.expect("resource");
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, 256);
    // SAFETY: a plain creation call.
    let heap: ID3D12DescriptorHeap = unsafe {
        dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 8,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })
    }
    .expect("heap");
    let inc = u64::from(DESC_INC);
    let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_SINT,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: 0,
                NumElements: 64,
                ..Default::default()
            },
        },
    };
    // SAFETY: a view of a live resource into a live heap (record 2: u0 of the table at 2).
    unsafe {
        let cpu = heap.GetCPUDescriptorHandleForHeapStart();
        dev.CreateUnorderedAccessView(
            &out,
            None,
            Some(&uav),
            D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: cpu.ptr + (2 * inc) as usize,
            },
        );
    }
    // SAFETY: plain creation calls.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso) }
            .expect("list");
    // SAFETY: COM calls with live objects; the UAV table at heap record 2.
    let got = unsafe {
        list.SetDescriptorHeaps(&[Some(heap.clone())]);
        list.SetComputeRootSignature(&rs);
        let gpu = heap.GetGPUDescriptorHandleForHeapStart();
        list.SetComputeRootDescriptorTable(
            1,
            D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: gpu.ptr + 2 * inc,
            },
        );
        list.SetComputeRoot32BitConstants(2, 4, [1u32, 2, 3, 4].as_ptr().cast(), 0);
        list.Dispatch(1, 1, 1);
        list.CopyBufferRegion(&back, 0, &out, 0, 256);
        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
        *map(&back).cast::<u32>()
    };
    assert_eq!(got, 42);
}

/// BET-GPU S1a: whole-view DSV discards only when no existing plane must survive (DiscardView
/// drops both), and the switch's values.
#[test]
fn pass_access_rules() {
    use super::list::{PASS_ACCESS_DEFAULT, dsv_discard, pass_access_value};
    assert!(dsv_discard(true, true, true));
    assert!(
        dsv_discard(true, false, false),
        "no stencil plane: its access names nothing"
    );
    assert!(
        !dsv_discard(true, false, true),
        "stencil PRESERVE or NO_ACCESS keeps the view"
    );
    assert!(
        !dsv_discard(false, true, true),
        "a stencil-only discard keeps depth"
    );
    assert!(!dsv_discard(false, false, false));
    assert!(!pass_access_value(Some("0")));
    assert!(pass_access_value(Some("1")));
    assert_eq!(pass_access_value(None), PASS_ACCESS_DEFAULT);
    assert_eq!(pass_access_value(Some("yes")), PASS_ACCESS_DEFAULT);
}

/// BET-GPU S1a (`VMMATE_D3D12_PASS_ACCESS`): render-pass DISCARD accesses record view discards of
/// exactly the pass's views (beginning ones before the pass draws, ending ones at EndRenderPass),
/// none for a depth-stencil view whose stencil must survive, none for a resuming pass's beginning
/// or a suspending pass's end, and nothing with the switch off. A DISCARD of one array slice
/// leaves the slice next to it as it was rendered.
#[test]
fn render_pass_discards_record_view_discards() {
    use super::list::{Cmd, D12List, pass_access_on};
    let _devices = crate::com::test_devices::shared();
    let dev = device12();
    let (w, h) = (16u32, 16u32);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let make = |format: DXGI_FORMAT, slices: u16, flags: D3D12_RESOURCE_FLAGS| {
        let mut d = tex2d(u64::from(w), h, 1, flags);
        d.Format = format;
        d.DepthOrArraySize = slices;
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid arguments and out pointer.
        unsafe {
            dev.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &d,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut r,
            )
        }
        .expect("texture");
        r.expect("texture")
    };
    let color = make(
        DXGI_FORMAT_R8G8B8A8_UNORM,
        2,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    );
    let ds = make(
        DXGI_FORMAT_D24_UNORM_S8_UINT,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
    );
    let d32 = make(
        DXGI_FORMAT_D32_FLOAT,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
    );
    let heap = |ty: D3D12_DESCRIPTOR_HEAP_TYPE| {
        // SAFETY: plain creation calls with valid arguments.
        let hh: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: ty,
                NumDescriptors: 2,
                ..Default::default()
            })
        }
        .expect("descriptor heap");
        // SAFETY: plain getters.
        let (base, inc) = unsafe {
            (
                hh.GetCPUDescriptorHandleForHeapStart(),
                dev.GetDescriptorHandleIncrementSize(ty) as usize,
            )
        };
        let at = move |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: base.ptr + i * inc,
        };
        (hh, at)
    };
    let (_rh, rtv) = heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    let (_dh, dsv) = heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
    for slice in 0..2u32 {
        let vd = D3D12_RENDER_TARGET_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2DARRAY,
            Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_RTV {
                    MipSlice: 0,
                    FirstArraySlice: slice,
                    ArraySize: 1,
                    PlaneSlice: 0,
                },
            },
        };
        // SAFETY: a live texture and a handle inside the RTV heap.
        unsafe { dev.CreateRenderTargetView(&color, Some(&vd), rtv(slice as usize)) };
    }
    // SAFETY: live textures and handles inside the DSV heap.
    unsafe {
        dev.CreateDepthStencilView(&ds, None, dsv(0));
        dev.CreateDepthStencilView(&d32, None, dsv(1));
    }
    let begin = |t: D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE| D3D12_RENDER_PASS_BEGINNING_ACCESS {
        Type: t,
        ..Default::default()
    };
    let end = |t: D3D12_RENDER_PASS_ENDING_ACCESS_TYPE| D3D12_RENDER_PASS_ENDING_ACCESS {
        Type: t,
        ..Default::default()
    };
    let rt = |h, b, e| D3D12_RENDER_PASS_RENDER_TARGET_DESC {
        cpuDescriptor: h,
        BeginningAccess: begin(b),
        EndingAccess: end(e),
    };
    let depth = |h, db, sb, de, se| D3D12_RENDER_PASS_DEPTH_STENCIL_DESC {
        cpuDescriptor: h,
        DepthBeginningAccess: begin(db),
        StencilBeginningAccess: begin(sb),
        DepthEndingAccess: end(de),
        StencilEndingAccess: end(se),
    };
    use D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_DISCARD as BD;
    use D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_NO_ACCESS as BN;
    use D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_PRESERVE as BP;
    use D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_DISCARD as ED;
    use D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_NO_ACCESS as EN;
    use D3D12_RENDER_PASS_ENDING_ACCESS_TYPE_PRESERVE as EP;
    let mut green = rt(rtv(1), D3D12_RENDER_PASS_BEGINNING_ACCESS_TYPE_CLEAR, EP);
    green.BeginningAccess.Anonymous.Clear.ClearValue = D3D12_CLEAR_VALUE {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Anonymous: D3D12_CLEAR_VALUE_0 {
            Color: [0.0, 1.0, 0.0, 1.0],
        },
    };
    // SAFETY: plain creation calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList4 =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    let discards = |list: &ID3D12GraphicsCommandList4| {
        let cmds = list
            .cast_object_ref::<D12List>()
            .ok()
            .and_then(|l| l.recorded())
            .expect("our closed list");
        cmds.0
            .iter()
            .filter(|c| matches!(c, Cmd::DiscardView(..)))
            .count()
    };
    let on = pass_access_on();
    // SAFETY: descriptions on the stack, handles of live views.
    unsafe {
        // slice 1 cleared green and kept
        list.BeginRenderPass(Some(&[green]), None, D3D12_RENDER_PASS_FLAG_NONE);
        list.EndRenderPass();
        // slice 0 discarded both ends (2); D24S8: depth DISCARD with stencil PRESERVE keeps
        // the view at the beginning, both DISCARD at the end (1)
        let d = depth(dsv(0), BD, BP, ED, ED);
        list.BeginRenderPass(
            Some(&[rt(rtv(0), BD, ED)]),
            Some(&d),
            D3D12_RENDER_PASS_FLAG_NONE,
        );
        list.EndRenderPass();
        // D32: no stencil plane, so its NO_ACCESS names nothing: discarded at the beginning (1)
        let d = depth(dsv(1), BD, BN, EP, EN);
        list.BeginRenderPass(None, Some(&d), D3D12_RENDER_PASS_FLAG_NONE);
        list.EndRenderPass();
        // a suspended and resumed pass: no beginning discard on the resuming one, no ending one
        // on the suspending one (1 + 1)
        list.BeginRenderPass(
            Some(&[rt(rtv(0), BD, ED)]),
            None,
            D3D12_RENDER_PASS_FLAG_SUSPENDING_PASS,
        );
        list.EndRenderPass();
        list.BeginRenderPass(
            Some(&[rt(rtv(0), BD, ED)]),
            None,
            D3D12_RENDER_PASS_FLAG_RESUMING_PASS,
        );
        list.EndRenderPass();
        list.Close().expect("close");
    }
    assert_eq!(discards(&list), if on { 6 } else { 0 }, "switch on: {on}");
    if !crate::com::executor_or_skip("render_pass_discards_record_view_discards") {
        return;
    }
    let pitch = 256u32;
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, u64::from(pitch * h));
    let lb = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(back.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    Width: w,
                    Height: h,
                    Depth: 1,
                    RowPitch: pitch,
                },
            },
        },
    };
    let lt = D3D12_TEXTURE_COPY_LOCATION {
        pResource: std::mem::ManuallyDrop::new(Some(color.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 1,
        },
    };
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let copy: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("copy list");
    // SAFETY: live resources, locations inside them; the fence orders the readback.
    unsafe {
        copy.CopyTextureRegion(&lb, 0, 0, 0, &lt, None);
        copy.Close().expect("close");
        q.ExecuteCommandLists(&[
            Some(list.cast().expect("list")),
            Some(copy.cast().expect("list")),
        ]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
    // SAFETY: the readback mapping's bytes, after the fence.
    let got = unsafe { std::slice::from_raw_parts(map(&back), (pitch * h) as usize) };
    for y in 0..h {
        for x in 0..w {
            let i = (y * pitch + x * 4) as usize;
            assert_eq!(&got[i..i + 4], [0, 255, 0, 255], "slice 1 texel {x},{y}");
        }
    }
    for l in [lb, lt] {
        drop(std::mem::ManuallyDrop::into_inner(l.pResource));
    }
}

/// A `runs12` device emits a no-op `Ext::Va12` at creation as its first record on the ring
/// before any `CreateBuffer`/`Va12`/`ListClosed`; committed and placed DEFAULT-heap buffers
/// (whose D3D11 buffer is created eagerly) emit `Ext::Va12` before a native list binding them
/// closes; upload buffers still emit `Va12` with `GPU_READ_ONLY` after `BufferMemory` and
/// before `ListClosed`.
#[test]
fn default_heap_buffers_send_va12_before_native_list_close() {
    use vmmate_gpucmd::cmd::va12_flags;
    use vmmate_gpucmd::{Any, Cmd, Consumer, Ext, GpuHello, MINOR_D3D12_MTL4, hello_flags};

    #[derive(Debug, PartialEq, Eq)]
    enum Ev {
        CreateBuffer,
        BufferMemory(u32),
        Va12 {
            va: u64,
            len: u64,
            buffer: u32,
            offset: u64,
            flags: u32,
        },
        ListClosed,
        Other12,
        Other,
    }

    let _devices = crate::com::test_devices::exclusive();
    let seen: Arc<Mutex<Vec<Ev>>> = Arc::default();
    let sink = seen.clone();
    crate::com::NO_EXECUTOR.set(true);
    let dev = D12Device::create_with_gpu(|gpu| {
        let (base, len) = rec(gpu, |r| r.ring_memory()).expect("ring");
        // SAFETY: the ring lives in `gpu` for the lifetime of the device.
        let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        c.advertise_minor(MINOR_D3D12_MTL4);
        c.publish_hello(&GpuHello {
            apple_family: 7,
            flags: hello_flags::D3D12_MTL4,
            ..Default::default()
        });
        let kick = rec(gpu, |r| {
            r.drain_kick_with(move |a, _| {
                let ev = match *a {
                    Any::Core(Cmd::CreateBuffer { .. }) => Ev::CreateBuffer,
                    Any::Ext(Ext::BufferMemory { buffer, .. }) => Ev::BufferMemory(buffer),
                    Any::Ext(Ext::Va12 {
                        va,
                        len,
                        buffer,
                        offset,
                        flags,
                    }) => Ev::Va12 {
                        va,
                        len,
                        buffer,
                        offset,
                        flags,
                    },
                    Any::Ext(Ext::ListClosed { .. }) => Ev::ListClosed,
                    Any::Ext(
                        Ext::Execute12 { .. }
                        | Ext::AllocReset { .. }
                        | Ext::RootSig12 { .. }
                        | Ext::Pso12 { .. },
                    ) => Ev::Other12,
                    _ => Ev::Other,
                };
                sink.lock().unwrap().push(ev);
            })
        })
        .flatten()
        .expect("capturing kick");
        let _ = rec(gpu, |r| r.set_kick(kick));
    })
    .expect("our D3D12 device");
    crate::com::NO_EXECUTOR.set(false);
    let core = dev
        .cast_object_ref::<D12Device>()
        .expect("our device")
        .core
        .clone();
    if !crate::d12native::enabled() {
        return;
    }
    assert!(core.runs12);

    let committed_buf = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, 256);
    let h = heap_flags(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        256 << 10,
        D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    )
    .expect("heap");
    let placed_buf = placed(&dev, &h, 64 << 10, &buffer_desc(512)).expect("placed");
    let upload_buf = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 128);

    let buf_id = |r: &ID3D12Resource| -> u32 {
        r.cast_object_ref::<D12Resource>()
            .expect("our resource")
            .inner
            .d11()
            .expect("d11 buffer")
            .cast_object_ref::<crate::com::Buffer>()
            .expect("our buffer")
            .id
    };
    // SAFETY: plain COM getters on live buffers.
    let (committed_va, placed_va, upload_va) = unsafe {
        (
            committed_buf.GetGPUVirtualAddress(),
            placed_buf.GetGPUVirtualAddress(),
            upload_buf.GetGPUVirtualAddress(),
        )
    };
    let committed_id = buf_id(&committed_buf);
    let placed_id = buf_id(&placed_buf);

    // SAFETY: plain creation calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    let views = [
        D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: committed_va,
            SizeInBytes: 256,
            StrideInBytes: 16,
        },
        D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: placed_va,
            SizeInBytes: 512,
            StrideInBytes: 16,
        },
        D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: upload_va,
            SizeInBytes: 128,
            StrideInBytes: 16,
        },
    ];
    // SAFETY: live command list and valid vertex buffer views.
    unsafe {
        list.IASetVertexBuffers(0, Some(&views));
        list.Close().expect("close");
    }
    let upload_id = buf_id(&upload_buf);
    let _ = rec(&core.gpu, Recorder::flush);

    let events = seen.lock().unwrap();
    let activate_ev = Ev::Va12 {
        va: 0,
        len: 0,
        buffer: u32::MAX,
        offset: 0,
        flags: 0,
    };
    assert!(!events.is_empty(), "captured records");
    assert_eq!(events[0], activate_ev);
    let first_create = events
        .iter()
        .position(|e| matches!(e, Ev::CreateBuffer))
        .expect("CreateBuffer");
    assert!(first_create > 0);
    let closed_at = events
        .iter()
        .position(|e| matches!(e, Ev::ListClosed))
        .expect("native ListClosed");
    let committed_ev = Ev::Va12 {
        va: committed_va,
        len: 256,
        buffer: committed_id,
        offset: 0,
        flags: 0,
    };
    let committed_pos = events
        .iter()
        .position(|e| *e == committed_ev)
        .expect("committed DEFAULT buffer Va12");
    assert!(committed_pos < closed_at);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Ev::Va12 { buffer, .. } if *buffer == committed_id))
            .count(),
        1
    );
    let placed_ev = Ev::Va12 {
        va: placed_va,
        len: 512,
        buffer: placed_id,
        offset: 0,
        flags: 0,
    };
    let placed_pos = events
        .iter()
        .position(|e| *e == placed_ev)
        .expect("placed DEFAULT buffer Va12");
    assert!(placed_pos < closed_at);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Ev::Va12 { buffer, .. } if *buffer == placed_id))
            .count(),
        1
    );
    let upload_ev = Ev::Va12 {
        va: upload_va,
        len: 128,
        buffer: upload_id,
        offset: 0,
        flags: va12_flags::GPU_READ_ONLY,
    };
    let upload_pos = events
        .iter()
        .position(|e| *e == upload_ev)
        .expect("upload buffer Va12");
    assert!(upload_pos < closed_at);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Ev::Va12 { buffer, .. } if *buffer == upload_id))
            .count(),
        1
    );
    if let Some(bm_pos) = events
        .iter()
        .position(|e| *e == Ev::BufferMemory(upload_id))
    {
        assert!(bm_pos < upload_pos);
    }
}

/// Partial-rectangle ClearRenderTargetView and ClearDepthStencilView touch only their clamped
/// rectangles (across RGBA8, D32_FLOAT, 2-slice array, R32_UINT, and whole-view rectangles).
#[test]
fn rect_clears_touch_only_their_rectangles() {
    let _devices = crate::com::test_devices::shared();
    if !crate::com::executor_or_skip("rect_clears_touch_only_their_rectangles") {
        return;
    }
    let dev = device12();
    let desc = D3D12_COMMAND_QUEUE_DESC::default();
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue = unsafe { dev.CreateCommandQueue(&desc) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");

    const W: u32 = 64;
    const H: u32 = 64;
    const PITCH: u32 = 256;
    let n = u64::from(PITCH * H);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mk_tex = |format: DXGI_FORMAT,
                  array: u16,
                  flags: D3D12_RESOURCE_FLAGS,
                  state: D3D12_RESOURCE_STATES| {
        let mut t: Option<ID3D12Resource> = None;
        let d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(W),
            Height: H,
            DepthOrArraySize: array,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: flags,
            ..Default::default()
        };
        // SAFETY: valid arguments and out pointer.
        unsafe { dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d, state, None, &mut t) }
            .expect("texture");
        t.expect("texture")
    };

    let rgba_tex = mk_tex(
        DXGI_FORMAT_R8G8B8A8_UNORM,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    let d32_tex = mk_tex(
        DXGI_FORMAT_D32_FLOAT,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
        D3D12_RESOURCE_STATE_DEPTH_WRITE,
    );
    let arr_tex = mk_tex(
        DXGI_FORMAT_R8G8B8A8_UNORM,
        2,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    let uint_tex = mk_tex(
        DXGI_FORMAT_R32_UINT,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    let whole_tex = mk_tex(
        DXGI_FORMAT_R8G8B8A8_UNORM,
        1,
        D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );

    let mk_heap = |ty: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32| {
        // SAFETY: plain creation call with valid arguments.
        let hh: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: ty,
                NumDescriptors: count,
                ..Default::default()
            })
        }
        .expect("descriptor heap");
        // SAFETY: plain getters.
        let (base, inc) = unsafe {
            (
                hh.GetCPUDescriptorHandleForHeapStart(),
                dev.GetDescriptorHandleIncrementSize(ty) as usize,
            )
        };
        let at = move |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: base.ptr + i * inc,
        };
        (hh, at)
    };
    let (_rh, rtv) = mk_heap(D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 4);
    let (_dh, dsv) = mk_heap(D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1);

    let arr_vd = D3D12_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2DARRAY,
        Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
            Texture2DArray: D3D12_TEX2D_ARRAY_RTV {
                MipSlice: 0,
                FirstArraySlice: 0,
                ArraySize: 2,
                PlaneSlice: 0,
            },
        },
    };
    // SAFETY: live textures and handles inside their heaps.
    unsafe {
        dev.CreateRenderTargetView(&rgba_tex, None, rtv(0));
        dev.CreateRenderTargetView(&arr_tex, Some(&arr_vd), rtv(1));
        dev.CreateRenderTargetView(&uint_tex, None, rtv(2));
        dev.CreateRenderTargetView(&whole_tex, None, rtv(3));
        dev.CreateDepthStencilView(&d32_tex, None, dsv(0));
    }

    let rb_rgba = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let rb_d32 = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let rb_arr0 = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let rb_arr1 = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let rb_uint = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);
    let rb_whole = committed(&dev, D3D12_HEAP_TYPE_READBACK, n);

    let rects_first = [
        RECT {
            left: 0,
            top: 0,
            right: 32,
            bottom: 32,
        },
        RECT {
            left: 40,
            top: 10,
            right: 40,
            bottom: 20,
        },
        RECT {
            left: 50,
            top: 20,
            right: 40,
            bottom: 30,
        },
        RECT {
            left: 64,
            top: 0,
            right: 80,
            bottom: 32,
        },
        RECT {
            left: 56,
            top: 48,
            right: 80,
            bottom: 72,
        },
    ];
    let rects_second = [
        RECT {
            left: 32,
            top: 0,
            right: 64,
            bottom: 32,
        },
        RECT {
            left: 8,
            top: 40,
            right: 24,
            bottom: 56,
        },
    ];
    let rect_arr = [RECT {
        left: 16,
        top: 16,
        right: 48,
        bottom: 48,
    }];
    let rect_uint = [RECT {
        left: 10,
        top: 12,
        right: 30,
        bottom: 44,
    }];
    let rect_whole = [RECT {
        left: -4,
        top: -4,
        right: 70,
        bottom: 70,
    }];

    // SAFETY: plain creation call with valid arguments.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    let copy_out = |tex: &ID3D12Resource, sub: u32, format: DXGI_FORMAT, dst: &ID3D12Resource| {
        let lb = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: W,
                        Height: H,
                        Depth: 1,
                        RowPitch: PITCH,
                    },
                },
            },
        };
        let lt = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub,
            },
        };
        // SAFETY: live resources, locations inside them.
        unsafe { list.CopyTextureRegion(&lb, 0, 0, 0, &lt, None) };
        drop(std::mem::ManuallyDrop::into_inner(lb.pResource));
        drop(std::mem::ManuallyDrop::into_inner(lt.pResource));
    };

    // SAFETY: live views, resources, and rectangle slices.
    unsafe {
        list.ClearRenderTargetView(rtv(0), &[0.0, 0.0, 1.0, 1.0], None);
        list.ClearRenderTargetView(rtv(0), &[1.0, 0.0, 0.0, 1.0], Some(&rects_first));
        list.ClearRenderTargetView(rtv(0), &[0.0, 1.0, 0.0, 1.0], Some(&rects_second));

        list.ClearDepthStencilView(dsv(0), D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
        list.ClearDepthStencilView(dsv(0), D3D12_CLEAR_FLAG_DEPTH, 0.25, 0, Some(&rects_first));
        list.ClearDepthStencilView(dsv(0), D3D12_CLEAR_FLAG_DEPTH, 0.75, 0, Some(&rects_second));

        list.ClearRenderTargetView(rtv(1), &[0.0, 0.0, 1.0, 1.0], None);
        list.ClearRenderTargetView(rtv(1), &[1.0, 1.0, 0.0, 1.0], Some(&rect_arr));

        list.ClearRenderTargetView(rtv(2), &[7.0, 0.0, 0.0, 0.0], None);
        list.ClearRenderTargetView(rtv(2), &[42.0, 0.0, 0.0, 0.0], Some(&rect_uint));

        list.ClearRenderTargetView(rtv(3), &[0.0, 0.0, 1.0, 1.0], None);
        list.ClearRenderTargetView(rtv(3), &[1.0, 0.0, 1.0, 1.0], Some(&rect_whole));

        copy_out(&rgba_tex, 0, DXGI_FORMAT_R8G8B8A8_UNORM, &rb_rgba);
        copy_out(&d32_tex, 0, DXGI_FORMAT_D32_FLOAT, &rb_d32);
        copy_out(&arr_tex, 0, DXGI_FORMAT_R8G8B8A8_UNORM, &rb_arr0);
        copy_out(&arr_tex, 1, DXGI_FORMAT_R8G8B8A8_UNORM, &rb_arr1);
        copy_out(&uint_tex, 0, DXGI_FORMAT_R32_UINT, &rb_uint);
        copy_out(&whole_tex, 0, DXGI_FORMAT_R8G8B8A8_UNORM, &rb_whole);

        list.Close().expect("close");
        q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
        q.Signal(&f, 1).expect("signal");
        f.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }

    let read = |rb: &ID3D12Resource| {
        let p = map(rb);
        // SAFETY: n bytes of the readback mapping, GPU is done (fence).
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    };
    let in_rect = |x: u32, y: u32, r: [u32; 4]| x >= r[0] && x < r[2] && y >= r[1] && y < r[3];

    let got_rgba = read(&rb_rgba);
    let got_d32 = read(&rb_d32);
    for y in 0..H {
        for x in 0..W {
            let off = (y * PITCH + x * 4) as usize;
            let in_second = in_rect(x, y, [32, 0, 64, 32]) || in_rect(x, y, [8, 40, 24, 56]);
            let in_first = in_rect(x, y, [0, 0, 32, 32]) || in_rect(x, y, [56, 48, 64, 64]);
            let (want_rgba, want_d) = if in_second {
                ([0u8, 255, 0, 255], 0.75f32)
            } else if in_first {
                ([255u8, 0, 0, 255], 0.25f32)
            } else {
                ([0u8, 0, 255, 255], 1.0f32)
            };
            assert_eq!(&got_rgba[off..off + 4], &want_rgba, "rgba {x},{y}");
            let d = f32::from_le_bytes(got_d32[off..off + 4].try_into().unwrap());
            assert_eq!(d, want_d, "d32 {x},{y}");
        }
    }

    for (slice, rb) in [(0u32, &rb_arr0), (1u32, &rb_arr1)] {
        let got = read(rb);
        for y in 0..H {
            for x in 0..W {
                let off = (y * PITCH + x * 4) as usize;
                let want = if in_rect(x, y, [16, 16, 48, 48]) {
                    [255u8, 255, 0, 255]
                } else {
                    [0u8, 0, 255, 255]
                };
                assert_eq!(&got[off..off + 4], &want, "array slice {slice} {x},{y}");
            }
        }
    }

    let got_uint = read(&rb_uint);
    for y in 0..H {
        for x in 0..W {
            let off = (y * PITCH + x * 4) as usize;
            let v = u32::from_le_bytes(got_uint[off..off + 4].try_into().unwrap());
            let want = if in_rect(x, y, [10, 12, 30, 44]) {
                42
            } else {
                7
            };
            assert_eq!(v, want, "uint {x},{y}");
        }
    }

    let got_whole = read(&rb_whole);
    for y in 0..H {
        for x in 0..W {
            let off = (y * PITCH + x * 4) as usize;
            assert_eq!(
                &got_whole[off..off + 4],
                &[255u8, 0, 255, 255],
                "whole {x},{y}"
            );
        }
    }
}

/// Rectangle clears between two draws of the same list, replayed one list at a time and then on
/// the parallel replay's workers: the second draw uses the state set before the clear, and every
/// texel is as the serial order leaves it.
#[test]
fn rect_clears_keep_the_draw_state_on_workers_too() {
    let _devices = crate::com::test_devices::exclusive();
    if !crate::com::executor_or_skip("rect_clears_keep_the_draw_state_on_workers_too") {
        return;
    }
    let dev = device12();
    const W: u32 = 64;
    const PITCH: u32 = 256;
    const LISTS: usize = 4;
    // SAFETY: plain creation call with a valid argument.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let f: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    let param = D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: 4,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: 1,
                pParameters: &param,
                ..Default::default()
            },
        },
    };
    // SAFETY: a valid description whose pointer outlives the call.
    let blob = unsafe { root_signature_model(&desc) }
        .expect("model")
        .serialize()
        .expect("serialize");
    // SAFETY: a valid blob.
    let rs: ID3D12RootSignature =
        unsafe { dev.CreateRootSignature(0, &blob) }.expect("root signature");
    let vs = crate::rectclear::vs(false);
    let ps = crate::rectclear::ps(crate::rectclear::ColorKind::Float);
    let code = |c: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: c.as_ptr().cast(),
        BytecodeLength: c.len(),
    };
    let mut p = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
        VS: code(&vs),
        PS: code(&ps),
        BlendState: Gfx::blend(),
        SampleMask: u32::MAX,
        RasterizerState: Gfx::raster(),
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    p.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    // SAFETY: a valid description; the shaders outlive the call.
    let pso: ID3D12PipelineState =
        unsafe { dev.CreateGraphicsPipelineState(&p) }.expect("pipeline");
    Gfx::done(p);
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let texs: Vec<ID3D12Resource> = (0..LISTS)
        .map(|_| {
            let mut t: Option<ID3D12Resource> = None;
            // SAFETY: valid arguments and out pointer.
            unsafe {
                dev.CreateCommittedResource(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &tex2d(u64::from(W), W, 1, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut t,
                )
            }
            .expect("texture");
            t.expect("texture")
        })
        .collect();
    let n = u64::from(PITCH * W);
    let backs: Vec<ID3D12Resource> = (0..LISTS)
        .map(|_| committed(&dev, D3D12_HEAP_TYPE_READBACK, n))
        .collect();
    // SAFETY: a valid description.
    let rtvs: ID3D12DescriptorHeap = unsafe {
        dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: LISTS as u32,
            ..Default::default()
        })
    }
    .expect("rtv heap");
    // SAFETY: plain getters.
    let (base, inc) = unsafe {
        (
            rtvs.GetCPUDescriptorHandleForHeapStart(),
            dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize,
        )
    };
    let rect = |l: i32, t: i32, r: i32, b: i32| RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    let mut allocs = Vec::new();
    let mut new_list = || {
        // SAFETY: plain creation calls with valid arguments.
        unsafe {
            let a: ID3D12CommandAllocator = dev
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .expect("allocator");
            let l: ID3D12GraphicsCommandList = dev
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None)
                .expect("list");
            allocs.push(a);
            l
        }
    };
    // blue; a green draw in 8..40; a red clear of 24..56; the same draw again (green over red)
    let lists: Vec<Option<ID3D12CommandList>> = texs
        .iter()
        .enumerate()
        .map(|(k, tex)| {
            let rtv = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: base.ptr + k * inc,
            };
            let l = new_list();
            let green = [0.0f32, 1.0, 0.0, 1.0];
            // SAFETY: live objects; the arrays live through each call.
            unsafe {
                dev.CreateRenderTargetView(tex, None, rtv);
                l.ClearRenderTargetView(rtv, &[0.0, 0.0, 1.0, 1.0], None);
                l.SetPipelineState(&pso);
                l.SetGraphicsRootSignature(&rs);
                l.SetGraphicsRoot32BitConstants(0, 4, green.as_ptr().cast(), 0);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                l.OMSetRenderTargets(1, Some(&rtv), false, None);
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: W as f32,
                    Height: W as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                l.RSSetScissorRects(&[rect(8, 8, 40, 40)]);
                l.DrawInstanced(3, 1, 0, 0);
                // (two commands each: past the shortest list a worker takes)
                for _ in 0..crate::parscan::MIN_CMDS / 2 {
                    l.ClearRenderTargetView(
                        rtv,
                        &[1.0, 0.0, 0.0, 1.0],
                        Some(&[rect(24, 24, 56, 56), rect(k as i32, 60, 20, 64)]),
                    );
                    l.DrawInstanced(3, 1, 0, 0);
                }
                l.Close().expect("close");
            }
            Some(l.cast().expect("list"))
        })
        .collect();
    let copy = new_list();
    for (tex, back) in texs.iter().zip(&backs) {
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(back.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: W,
                        Height: W,
                        Depth: 1,
                        RowPitch: PITCH,
                    },
                },
            },
        };
        // SAFETY: live resources, locations inside them.
        unsafe { copy.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
        drop(std::mem::ManuallyDrop::into_inner(src.pResource));
        drop(std::mem::ManuallyDrop::into_inner(dst.pResource));
    }
    // SAFETY: a recorded list.
    unsafe { copy.Close() }.expect("close");
    let copy: Option<ID3D12CommandList> = Some(copy.cast().expect("list"));
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            super::parallel::TEST_FORCE.store(false, Ordering::Relaxed);
        }
    }
    let _off = Off;
    let mut value = 0u64;
    let mut run = |parallel: bool| {
        super::parallel::TEST_FORCE.store(parallel, Ordering::Relaxed);
        for b in &backs {
            // SAFETY: n bytes of the mapping; the GPU finished the last run (fence).
            unsafe { std::ptr::write_bytes(map(b), 0xcd, n as usize) };
        }
        value += 1;
        // SAFETY: closed lists of live resources; waits for their fence.
        unsafe {
            if parallel {
                q.ExecuteCommandLists(&lists);
            } else {
                for l in &lists {
                    q.ExecuteCommandLists(std::slice::from_ref(l));
                }
            }
            q.ExecuteCommandLists(std::slice::from_ref(&copy));
            q.Signal(&f, value).expect("signal");
            f.SetEventOnCompletion(value, HANDLE::default())
                .expect("wait");
        }
        super::parallel::TEST_FORCE.store(false, Ordering::Relaxed);
        for (k, b) in backs.iter().enumerate() {
            // SAFETY: n bytes of the mapping, the GPU is done.
            let got = unsafe { std::slice::from_raw_parts(map(b), n as usize) };
            for y in 0..W {
                for x in 0..W {
                    let want = if (8..40).contains(&x) && (8..40).contains(&y) {
                        [0u8, 255, 0, 255]
                    } else if ((24..56).contains(&x) && (24..56).contains(&y))
                        || ((k as u32..20).contains(&x) && y >= 60)
                    {
                        [255, 0, 0, 255]
                    } else {
                        [0, 0, 255, 255]
                    };
                    let o = (y * PITCH + x * 4) as usize;
                    assert_eq!(got[o..o + 4], want, "parallel {parallel} list {k} {x},{y}");
                }
            }
        }
    };
    run(false);
    let before = super::parallel::TEST_ON_WORKERS.load(Ordering::Relaxed);
    let on_workers = || super::parallel::TEST_ON_WORKERS.load(Ordering::Relaxed) - before;
    let mut runs = 0;
    while on_workers() < 4 && runs < 100 {
        run(true);
        runs += 1;
    }
    eprintln!(
        "rect_clears_keep_the_draw_state_on_workers_too: {} lists on workers in {runs} runs",
        on_workers()
    );
    assert!(on_workers() >= 4, "{} lists on workers", on_workers());
}
