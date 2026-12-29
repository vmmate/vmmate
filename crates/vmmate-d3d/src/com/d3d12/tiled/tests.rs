//! Reserved textures through the COM front (Windows target, run under Wine). Without a GPU
//! executor the switch and the hello are forced (`FORCE`): what runs here is the front's
//! validation, GetResourceTiling, the queue-ordered mapping table and CopyTiles' recording;
//! the executor's side is M-TR1's.

use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Mutex, MutexGuard};

use super::super::objects::D12Device;
use super::*;

/// Tests set it: the switch and the hello's `PLACEMENT_SPARSE` read as on.
pub(super) static FORCE: AtomicBool = AtomicBool::new(false);
/// Pool ids handed out while forced (no executor makes them).
pub(super) static POOLS: AtomicU32 = AtomicU32::new(0x7000_0000);

/// `FORCE` is one per process and libtest runs tests on parallel threads: every test that sets
/// or relies on it holds this for its whole run.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forces the switch on until dropped (the next test starts with it off).
struct Forced {
    _serial: MutexGuard<'static, ()>,
}

impl Forced {
    fn on() -> Forced {
        let _serial = serial();
        FORCE.store(true, Ordering::Relaxed);
        Forced { _serial }
    }
}

impl Drop for Forced {
    fn drop(&mut self) {
        FORCE.store(false, Ordering::Relaxed);
    }
}

fn device() -> ID3D12Device {
    D12Device::create(None).expect("our D3D12 device")
}

fn core(dev: &ID3D12Device) -> Arc<Core> {
    dev.cast_object_ref::<D12Device>()
        .expect("ours")
        .core
        .clone()
}

fn tex_desc(w: u64, h: u32, array: u16, mips: u16, f: DXGI_FORMAT) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: w,
        Height: h,
        DepthOrArraySize: array,
        MipLevels: mips,
        Format: f,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
        ..Default::default()
    }
}

fn reserve(dev: &ID3D12Device, d: &D3D12_RESOURCE_DESC) -> windows_core::Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateReservedResource(d, D3D12_RESOURCE_STATE_COMMON, None, &mut r) }?;
    Ok(r.expect("resource"))
}

fn tiled_tier(dev: &ID3D12Device) -> D3D12_TILED_RESOURCES_TIER {
    let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a struct of the feature's size.
    unsafe {
        dev.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&raw mut o).cast(),
            size_of_val(&o) as u32,
        )
    }
    .expect("OPTIONS");
    o.TiledResourcesTier
}

fn inner(r: &ID3D12Resource) -> Arc<ResInner> {
    r.cast_object_ref::<D12Resource>()
        .expect("ours")
        .inner
        .clone()
}

fn drain(dev: &ID3D12Device) {
    if let Some(q) = &core(dev).qthread {
        q.drain();
    }
}

fn entry(r: &ID3D12Resource, tile: u32) -> Entry {
    let i = inner(r);
    let t = i
        .reserved
        .as_ref()
        .expect("reserved")
        .table
        .lock()
        .expect("table");
    t.get(tile).expect("tile")
}

#[test]
fn reserved_resources_are_nyi_with_the_switch_off() {
    let _serial = serial();
    FORCE.store(false, Ordering::Relaxed);
    if crate::allon::on("VMMATE_D3D12_TILED") {
        return;
    }
    let dev = device();
    let e = reserve(&dev, &tex_desc(256, 256, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM)).unwrap_err();
    assert_eq!(e.code(), E_NOTIMPL);
    assert_eq!(tiled_tier(&dev), D3D12_TILED_RESOURCES_TIER_NOT_SUPPORTED);
}

#[test]
fn tier_one_and_tiled_formats_when_on() {
    let _on = Forced::on();
    let dev = device();
    assert_eq!(tiled_tier(&dev), D3D12_TILED_RESOURCES_TIER_1);
    let fmt = |f| {
        let mut d = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
            Format: f,
            ..Default::default()
        };
        // SAFETY: a struct of the feature's size.
        let _ = unsafe {
            dev.CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                (&raw mut d).cast(),
                size_of_val(&d) as u32,
            )
        };
        d.Support2.0 & D3D12_FORMAT_SUPPORT2_TILED.0 != 0
    };
    assert!(fmt(DXGI_FORMAT_R8G8B8A8_UNORM));
    assert!(fmt(DXGI_FORMAT_BC7_UNORM));
    assert!(!fmt(DXGI_FORMAT_D32_FLOAT));
    assert!(!fmt(DXGI_FORMAT_R32G32B32_FLOAT));
}

#[test]
fn creation_refuses_what_tier_one_does_not_have() {
    let _on = Forced::on();
    let dev = device();
    let ok = tex_desc(256, 256, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM);
    let bad = [
        D3D12_RESOURCE_DESC {
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            ..ok
        },
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            ..ok
        },
        D3D12_RESOURCE_DESC {
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 4,
                Quality: 0,
            },
            ..ok
        },
        tex_desc(256, 256, 1, 1, DXGI_FORMAT_D32_FLOAT),
        tex_desc(256, 256, 1, 1, DXGI_FORMAT_R32G32B32_FLOAT),
        // an array with packed mips
        tex_desc(256, 256, 2, 0, DXGI_FORMAT_R8G8B8A8_UNORM),
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Height: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            ..ok
        },
    ];
    for d in bad {
        assert!(reserve(&dev, &d).is_err(), "{d:?}");
    }
    // reserved buffers are the recorded gap, not a bad argument
    let buffer = bad[bad.len() - 1];
    assert_eq!(reserve(&dev, &buffer).unwrap_err().code(), E_NOTIMPL);
    assert!(reserve(&dev, &ok).is_ok());
}

#[test]
fn get_resource_tiling_reports_tier_one_packing() {
    let _on = Forced::on();
    let dev = device();
    let r = reserve(
        &dev,
        &tex_desc(1024, 1024, 1, 0, DXGI_FORMAT_R8G8B8A8_UNORM),
    )
    .expect("reserved");
    let (mut total, mut packed, mut shape) = (
        0u32,
        D3D12_PACKED_MIP_INFO::default(),
        D3D12_TILE_SHAPE::default(),
    );
    let mut n = 20u32;
    let mut subs = [D3D12_SUBRESOURCE_TILING::default(); 20];
    // SAFETY: out pointers with room for `n` tilings.
    unsafe {
        dev.GetResourceTiling(
            &r,
            Some(&mut total),
            Some(&mut packed),
            Some(&mut shape),
            Some(&mut n),
            2,
            subs.as_mut_ptr(),
        )
    };
    assert_eq!(total, 86);
    assert_eq!((packed.NumStandardMips, packed.NumPackedMips), (4, 7));
    assert_eq!(
        (
            packed.NumTilesForPackedMips,
            packed.StartTileIndexInOverallResource
        ),
        (1, 85)
    );
    assert_eq!(
        (
            shape.WidthInTexels,
            shape.HeightInTexels,
            shape.DepthInTexels
        ),
        (128, 128, 1)
    );
    assert_eq!(n, 9);
    assert_eq!(
        (
            subs[0].WidthInTiles,
            subs[0].HeightInTiles,
            subs[0].StartTileIndexInOverallResource
        ),
        (2, 2, 80)
    );
    assert_eq!(subs[1].StartTileIndexInOverallResource, 84);
    assert_eq!(subs[2].StartTileIndexInOverallResource, D3D12_PACKED_TILE);
    // a first subresource past the last: none
    let mut n = 4u32;
    // SAFETY: as above.
    unsafe { dev.GetResourceTiling(&r, None, None, None, Some(&mut n), 11, subs.as_mut_ptr()) };
    assert_eq!(n, 0);
}

fn tile_heap(dev: &ID3D12Device, tiles: u64) -> ID3D12Heap {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: tiles * 65536,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_DENY_BUFFERS | D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES,
    };
    let mut h: Option<ID3D12Heap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateHeap(&desc, &mut h) }.expect("heap");
    h.expect("heap")
}

fn queue(dev: &ID3D12Device) -> ID3D12CommandQueue {
    let d = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    // SAFETY: a valid description.
    unsafe { dev.CreateCommandQueue(&d) }.expect("queue")
}

#[test]
fn mappings_follow_queue_order_and_copy() {
    let _on = Forced::on();
    let dev = device();
    let q = queue(&dev);
    let h = tile_heap(&dev, 16);
    let r = reserve(&dev, &tex_desc(512, 256, 1, 1, DXGI_FORMAT_R8G8B8A8_UNORM)).expect("reserved");
    // all eight tiles from heap tile 4 on, then tile 1 unmapped, then tiles 4-5 take 0-1's
    let start = 4u32;
    // SAFETY: arrays of the counts passed.
    unsafe {
        q.UpdateTileMappings(
            &r,
            1,
            None,
            None,
            &h,
            1,
            None,
            Some(&start),
            None,
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
        let at = D3D12_TILED_RESOURCE_COORDINATE {
            X: 1,
            ..Default::default()
        };
        let flag = D3D12_TILE_RANGE_FLAG_NULL;
        q.UpdateTileMappings(
            &r,
            1,
            Some(&at),
            None,
            None,
            1,
            Some(&flag),
            None,
            None,
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
        let two = D3D12_TILE_REGION_SIZE {
            NumTiles: 2,
            ..Default::default()
        };
        let dst = D3D12_TILED_RESOURCE_COORDINATE {
            X: 0,
            Y: 1,
            Z: 0,
            Subresource: 0,
        };
        q.CopyTileMappings(
            &r,
            &dst,
            &r,
            &D3D12_TILED_RESOURCE_COORDINATE::default(),
            &two,
            D3D12_TILE_MAPPING_FLAG_NONE,
        );
    }
    drain(&dev);
    let pool = entry(&r, 0).pool;
    assert_ne!(pool, 0);
    assert_eq!(entry(&r, 0), Entry { pool, tile: 4 });
    assert!(!entry(&r, 1).mapped());
    assert_eq!(entry(&r, 7), Entry { pool, tile: 11 });
    assert_eq!(entry(&r, 4), Entry { pool, tile: 4 });
    assert!(!entry(&r, 5).mapped());
    // a heap too small for the call: nothing changes
    let small = tile_heap(&dev, 2);
    // SAFETY: as above.
    unsafe {
        q.UpdateTileMappings(
            &r,
            1,
            None,
            None,
            &small,
            1,
            None,
            None,
            None,
            D3D12_TILE_MAPPING_FLAG_NONE,
        )
    };
    drain(&dev);
    assert_eq!(entry(&r, 7), Entry { pool, tile: 11 });
}

#[test]
fn copy_tiles_records_one_copy_per_standard_tile() {
    let _on = Forced::on();
    let dev = device();
    let r = reserve(&dev, &tex_desc(512, 256, 1, 0, DXGI_FORMAT_R8G8B8A8_UNORM)).expect("reserved");
    let buf = {
        let d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 16 << 16,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let mut b: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer.
        unsafe {
            dev.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &d,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut b,
            )
        }
        .expect("buffer");
        b.expect("buffer")
    };
    // SAFETY: plain COM calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("allocator");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    // 4x2 + 2x1 standard tiles, then the packed tail: the whole resource
    let all = D3D12_TILE_REGION_SIZE {
        NumTiles: 11,
        ..Default::default()
    };
    // SAFETY: valid coordinate and size.
    unsafe {
        list.CopyTiles(
            &r,
            &D3D12_TILED_RESOURCE_COORDINATE::default(),
            &all,
            &buf,
            0,
            D3D12_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE,
        );
        list.Close().expect("close");
    }
    let l = list.cast_object_ref::<D12List>().expect("ours");
    let cmds = l.recorded().expect("closed");
    let copies: Vec<_> = cmds
        .0
        .iter()
        .filter_map(|c| match c {
            Cmd::CopyTexture {
                dst: Loc::Sub(_, sub),
                at,
                src: Loc::Placed(_, fp),
                sbox: None,
            } => Some((*sub, *at, fp.Offset, fp.Footprint.RowPitch)),
            _ => None,
        })
        .collect();
    assert_eq!(copies.len(), 10);
    assert_eq!(copies[0], (0, [0, 0, 0], 0, 512));
    assert_eq!(copies[5], (0, [128, 128, 0], 5 << 16, 512));
    assert_eq!(copies[9], (1, [128, 0, 0], 9 << 16, 512));
}
