//! Protocol 1.12 placement heaps (D3D12 placed resources in default heaps): resources placed
//! over the same bytes alias, writes through one are seen (and waited for) through the
//! others, and many transient resources take the heap's memory, not their sum.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};
use vmmate_metal::{PixelFormat, StorageMode, TextureDesc, TextureType, TextureUsage};

const OFF: u64 = 512;
const MIB: u64 = 1 << 20;

/// A rig whose executor gives buffer and texture heaps Metal memory (off by default).
fn rig() -> Rig {
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 20];
    rig.exec.set_placed_heaps(2);
    rig
}

fn readback(rig: &mut Rig, resource: u32, src_box: Option<Box3>, len: u64) -> Vec<u8> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: 0,
        src_box,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.p.completed_fence(), fence, "fence after the readback");
    rig.heap[range].to_vec()
}

fn buffer(id: u32, size: u32) -> Cmd<'static> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size,
            bind_flags: 1 | 8 | 0x80, // vertex | shader resource | unordered access
            ..Default::default()
        },
        init: Data::None,
    }
}

/// Two buffers over the same bytes of a buffer heap: a GPU copy into one is read back
/// through the other, and so is a CPU update.
#[test]
fn placed_buffers_alias() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let pattern: Vec<u8> = (0..65536u32).map(|i| (i * 7 + 3) as u8).collect();
    rig.exec_cmds(&[Ext::CreateHeap {
        id: 100,
        size: MIB,
        textures: false,
    }]);
    for (id, offset) in [(101, 0), (102, 0), (104, 64 << 10)] {
        rig.exec_cmds(&[Ext::Place {
            resource: id,
            heap: 100,
            offset,
            size: 64 << 10,
        }]);
        rig.exec_cmds(&[buffer(id, 65536)]);
    }
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: 103,
        desc: BufferDesc {
            size: 65536,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(&pattern),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(
        (s.placement_heaps, s.placed_resources, s.unplaced_resources),
        (1, 3, 0)
    );

    rig.exec_cmds(&[Ext::CopyResource { dst: 101, src: 103 }]);
    assert_eq!(
        readback(&mut rig, 102, None, 65536),
        pattern,
        "GPU copy via an alias"
    );
    let first16 = Some(Box3 {
        right: 16,
        bottom: 1,
        back: 1,
        ..Default::default()
    });
    assert_ne!(
        readback(&mut rig, 104, first16, 16),
        pattern[..16],
        "next 64 KiB untouched"
    );

    let update = [0x5au8; 256];
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 102,
        subresource: 0,
        dst_box: Some(Box3 {
            left: 1024,
            right: 1280,
            bottom: 1,
            back: 1,
            ..Default::default()
        }),
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&update),
    }]);
    let back = readback(&mut rig, 101, None, 65536);
    assert_eq!(back[1024..1280], update, "CPU update via an alias");
    assert_eq!(back[..1024], pattern[..1024]);
    assert_eq!(rig.take_errors(), vec![]);
}

/// 64 render targets of 4 MiB placed in 4 slots of a 32 MiB texture heap (a render graph's
/// transient targets): they take the heap's memory, not 256 MiB; each is cleared and
/// the last one read back.
#[test]
fn transient_textures_take_the_heaps_memory() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let slot = 8 * MIB;
    let n = 64u32;
    rig.exec_cmds(&[Ext::CreateHeap {
        id: 200,
        size: 4 * slot,
        textures: true,
    }]);
    let base = rig.exec.device_allocated_size();
    let mut colors = Vec::new();
    for i in 0..n {
        let (tex, rtv) = (1000 + 2 * i, 1001 + 2 * i);
        let mut desc = tex_desc(DXGI_R8G8B8A8_UNORM, 1024, 1024);
        desc.bind_flags = 0x20 | 0x8;
        rig.exec_cmds(&[Ext::Place {
            resource: tex,
            heap: 200,
            offset: u64::from(i % 4) * slot,
            size: slot,
        }]);
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: tex,
                desc,
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: rtv,
                kind: ViewKind::RenderTarget,
                desc: rtv_desc(tex),
            },
        ]);
        let c = [(i as f32) / 64.0, 0.5, 1.0 - (i as f32) / 64.0, 1.0];
        colors.push([ColorAttachment {
            rtv,
            load: LoadAction::Clear,
            clear: c,
        }]);
    }
    let after = rig.exec.device_allocated_size();
    for c in &colors {
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(c),
                depth: DepthAttachment::default(),
            },
            Cmd::EndPass,
        ]);
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(
        (s.placement_heaps, s.placed_resources, s.unplaced_resources),
        (1, u64::from(n), 0)
    );
    let grew = after.saturating_sub(base);
    println!(
        "heap 32 MiB; {n} placed 4 MiB targets added {:.1} MiB (unaliased: {} MiB)",
        grew as f64 / MIB as f64,
        n * 4
    );
    assert!(grew < 16 * MIB, "placed targets allocated {grew} bytes");
    // the last target (slot 3) holds its clear color
    let last = 1000 + 2 * (n - 1);
    let px = readback(
        &mut rig,
        last,
        Some(Box3 {
            right: 2,
            bottom: 1,
            back: 1,
            ..Default::default()
        }),
        8,
    );
    let c = (n - 1) as f32 / 64.0;
    let want = [
        (c * 255.0).round() as u8,
        128,
        ((1.0 - c) * 255.0).round() as u8,
        255,
    ];
    assert!(
        px[..4].iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 1),
        "{px:?} vs {want:?}"
    );
}

/// Metal's heap sizes against the allocation sizes vmmate-d3d reports for D3D12 textures
/// (the footprint plus slack, rounded to 64 KiB: GetResourceAllocationInfo): a texture
/// Metal sizes larger than its reservation would not be placed (own storage).
#[test]
fn metal_heap_sizes_vs_d3d12_allocations() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = vmmate_metal::Device::system_default().expect("Metal device");
    let mut larger = 0;
    let cases = [
        (PixelFormat::Rgba8Unorm, 4, 1920, 1080, 1),
        (PixelFormat::Rgba8Unorm, 4, 2048, 2048, 12),
        (PixelFormat::Rgba16Float, 8, 1920, 1080, 1),
        (PixelFormat::Rgba16Float, 8, 1024, 1024, 11),
        (PixelFormat::Depth32Float, 4, 1920, 1080, 1),
        (PixelFormat::Rgba8Unorm, 4, 256, 256, 9),
        (PixelFormat::Rgba8Unorm, 4, 100, 60, 1),
    ];
    for (format, bpp, w, h, levels) in cases {
        let d = TextureDesc {
            ty: TextureType::D2,
            format,
            width: w,
            height: h,
            depth: 1,
            levels,
            slices: 1,
            samples: 1,
            usage: TextureUsage::SHADER_READ
                | TextureUsage::RENDER_TARGET
                | TextureUsage::PIXEL_FORMAT_VIEW,
            storage: StorageMode::Private,
            cpu_optimized: false,
        };
        let sa = dev.heap_texture_size_and_align(&d).unwrap();
        // D3D12 footprint: rows 256-byte aligned, subresources 512-byte aligned
        let mut d3d = 0u64;
        for l in 0..levels {
            let (lw, lh) = ((w >> l).max(1) as u64, (h >> l).max(1) as u64);
            d3d = d3d.next_multiple_of(512) + (lw * bpp).next_multiple_of(256) * lh;
        }
        // + 1/32 + 64 KiB of slack, as vmmate-d3d's resource_bytes reports
        let d3d = (d3d + d3d / 32 + (64 << 10)).next_multiple_of(64 << 10);
        println!(
            "{format:?} {w}x{h} x{levels}: Metal {} (align {}), D3D12 {d3d}",
            sa.size, sa.align
        );
        larger += usize::from(sa.size as u64 > d3d);
        assert!(sa.align as u64 <= 64 << 10, "alignment above 64 KiB");
    }
    assert_eq!(
        larger, 0,
        "textures Metal sizes above their D3D12 allocation"
    );
}

/// Small textures (D3D12's 4 KiB-eligible ones) in a Metal heap: `Heap::fits` takes them at
/// 64 KiB offsets, and refuses a 4 KiB offset whenever Metal's own alignment is larger. Since
/// UE2 vmmate-d3d grants such textures the 4 KiB they ask for (ue1::placement_alignment, as
/// Windows does), a refused offset is the executor's `unplaced` path: storage of its own.
#[test]
fn small_textures_place_at_d3d12_answers() {
    vmmate_gpulock::gpu_test_guard!();
    let dev = vmmate_metal::Device::system_default().expect("Metal device");
    let heap = dev
        .new_placement_heap(1 << 20, StorageMode::Private)
        .expect("placement heap");
    let cases = [
        (PixelFormat::Rgba8Unorm, 64, 64),
        (PixelFormat::Rgba8Unorm, 128, 128),
        (PixelFormat::Rgba8Unorm, 4096, 1),
        (PixelFormat::R8Unorm, 256, 256),
    ];
    for (format, w, h) in cases {
        let d = TextureDesc {
            ty: TextureType::D2,
            format,
            width: w,
            height: h,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage: TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW,
            storage: StorageMode::Private,
            cpu_optimized: false,
        };
        let sa = dev.heap_texture_size_and_align(&d).unwrap();
        println!("{format:?} {w}x{h}: Metal {} (align {})", sa.size, sa.align);
        assert!(
            (64usize << 10).is_multiple_of(sa.align.max(1)),
            "align {}",
            sa.align
        );
        for offset in [64usize << 10, 192 << 10] {
            heap.new_texture(&dev, &d, offset)
                .unwrap_or_else(|e| panic!("{format:?} {w}x{h} at {offset}: {e}"));
        }
        if sa.align > 4096 {
            assert!(heap.new_texture(&dev, &d, 4096).is_err(), "4 KiB offset");
        }
    }
}

/// By default (`VMMATE_PLACED_HEAPS` unset) heaps get no Metal memory: placed resources get
/// their own storage, as before protocol 1.12, and work the same.
#[test]
fn heaps_are_off_by_default() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 20];
    let pattern: Vec<u8> = (0..4096u32).map(|i| i as u8).collect();
    rig.exec_cmds(&[Ext::CreateHeap {
        id: 300,
        size: MIB,
        textures: false,
    }]);
    rig.exec_cmds(&[Ext::Place {
        resource: 301,
        heap: 300,
        offset: 0,
        size: 64 << 10,
    }]);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: 301,
            desc: BufferDesc {
                size: 4096,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&pattern),
        },
        Cmd::Destroy { id: 300 },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.placement_heaps, s.placed_resources), (0, 0));
    assert_eq!(readback(&mut rig, 301, None, 4096), pattern);
}

/// A render target A and a texture B placed over the same bytes of a texture heap: A is
/// cleared and drawn to, then (after an aliasing barrier, in the same batch, with A's
/// render encoder still open) B is uploaded. The upload must not be hoisted ahead of A's
/// pass into the batch prologue (`passes`): B keeps the uploaded bytes.
#[test]
fn uploads_into_placed_textures_are_not_hoisted() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const HEAP: u32 = 400;
    const TEX_B: u32 = 401;
    rig.exec_cmds(&[Ext::CreateHeap {
        id: HEAP,
        size: MIB,
        textures: true,
    }]);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    // the scene's target again, placed (a placement names the next resource created)
    rig.exec_cmds(&[Cmd::Destroy { id: RTV }, Cmd::Destroy { id: RT }]);
    let place = |id| Ext::Place {
        resource: id,
        heap: HEAP,
        offset: 0,
        size: 64 << 10,
    };
    rig.exec_cmds(&[place(RT)]);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT),
        },
    ]);
    let mut desc = tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE);
    desc.bind_flags = 0x8;
    rig.exec_cmds(&[place(TEX_B)]);
    rig.exec_cmds(&[Cmd::CreateTexture2D {
        id: TEX_B,
        desc,
        row_pitch: 0,
        init: Data::None,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.placed_resources, s.unplaced_resources), (2, 0));

    let bytes = vec![0x5au8; (SIZE * SIZE * 4) as usize];
    let ps_cb = floats(&[0.0; 4]);
    let before = rig.stats();
    let mut cmds = frame_cmds(&ps_cb);
    cmds.truncate(cmds.len() - 2); // draw done, A's pass still open
    cmds.extend([
        Cmd::UpdateSubresource {
            id: TEX_B,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&bytes),
        },
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(
        s.hoisted_uploads, before.hoisted_uploads,
        "placed upload hoisted"
    );
    assert_eq!(s.blit_uploads - before.blit_uploads, 1);
    let whole = Some(Box3 {
        right: SIZE,
        bottom: SIZE,
        back: 1,
        ..Default::default()
    });
    let back = readback(&mut rig, TEX_B, whole, u64::from(SIZE * SIZE * 4));
    assert!(
        back.iter().all(|&b| b == 0x5a),
        "B lost its upload: {:?}",
        &back[..8]
    );
}

/// Placement heaps are capped per stream (live heaps and bytes, `HeapBudget`): heaps past a
/// cap get no Metal memory (their resources get their own storage) and a destroyed heap
/// makes room again.
#[test]
fn heaps_past_the_stream_caps_get_no_memory() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let heaps = |rig: &mut Rig, ids: std::ops::Range<u32>| {
        for id in ids {
            rig.exec_cmds(&[Ext::CreateHeap {
                id,
                size: MIB,
                textures: false,
            }]);
        }
        assert_eq!(rig.take_errors(), vec![]);
        rig.stats().placement_heaps
    };
    // two live heaps at most
    rig.exec.set_heap_caps(2, 64 * MIB);
    assert_eq!(heaps(&mut rig, 500..503), 2);
    rig.exec_cmds(&[Cmd::Destroy { id: 500 }]);
    assert_eq!(heaps(&mut rig, 503..504), 3, "room after a destroy");
    // 2 MiB at most: the third 1 MiB heap gets none
    rig.exec.set_heap_caps(100, 2 * MIB);
    assert_eq!(heaps(&mut rig, 510..513), 5);
    // a resource placed in the refused heap gets its own storage and works
    let pattern: Vec<u8> = (0..4096u32).map(|i| (i * 3) as u8).collect();
    rig.exec_cmds(&[Ext::Place {
        resource: 520,
        heap: 512,
        offset: 0,
        size: 64 << 10,
    }]);
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: 520,
        desc: BufferDesc {
            size: 4096,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(&pattern),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().placed_resources, 0);
    assert_eq!(readback(&mut rig, 520, None, 4096), pattern);
}

/// A clear of placed texture A held while a pass renders placed texture B over the same
/// heap bytes: the clear runs before that pass (as the app ordered them), so B's pixels
/// survive; it never sinks past work on an alias (review gfx-tbdr MEDIUM).
#[test]
fn held_clears_of_placed_textures_do_not_sink_past_aliases() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(true);
    const HEAP: u32 = 400;
    const TEX_A: u32 = 401;
    const RTV_A: u32 = 402;
    const TEX_B: u32 = 403;
    const RTV_B: u32 = 404;
    rig.exec_cmds(&[Ext::CreateHeap {
        id: HEAP,
        size: MIB,
        textures: true,
    }]);
    for (tex, rtv) in [(TEX_A, RTV_A), (TEX_B, RTV_B)] {
        rig.exec_cmds(&[Ext::Place {
            resource: tex,
            heap: HEAP,
            offset: 0,
            size: 64 << 10,
        }]);
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: tex,
                desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: rtv,
                kind: ViewKind::RenderTarget,
                desc: rtv_desc(tex),
            },
        ]);
    }
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().placed_resources, 2);
    let red = [ColorAttachment {
        rtv: RTV_B,
        load: LoadAction::Clear,
        clear: [1.0, 0.0, 0.0, 1.0],
    }];
    rig.exec_cmds(&[
        Cmd::ClearRenderTargetView {
            rtv: RTV_A,
            color: [0.0, 1.0, 0.0, 1.0],
        },
        Cmd::BeginPass {
            colors: List::Slice(&red),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let whole = Some(Box3 {
        right: SIZE,
        bottom: SIZE,
        back: 1,
        ..Default::default()
    });
    let back = readback(&mut rig, TEX_B, whole, u64::from(SIZE * SIZE * 4));
    assert_eq!(&back[..4], &[255, 0, 0, 255], "B overwritten by A's clear");
    assert!(back.chunks(4).all(|p| p == [255, 0, 0, 255]));
}

/// ER2 (`VMMATE_GPU_HAZARD_RANGES=1`, docs/designs/gpu-hazard-ranges.md): with A's pass open,
/// an upload into B (placed over A's bytes) still goes into the batch, and an upload into C
/// (placed past them) hoists into the prologue; both keep their bytes.
#[test]
fn er2_placed_uploads_hoist_only_past_the_batchs_bytes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec.set_hazard_ranges("1");
    const HEAP: u32 = 400;
    const TEX_B: u32 = 401;
    const TEX_C: u32 = 402;
    rig.exec_cmds(&[Ext::CreateHeap {
        id: HEAP,
        size: MIB,
        textures: true,
    }]);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    rig.exec_cmds(&[Cmd::Destroy { id: RTV }, Cmd::Destroy { id: RT }]);
    let place = |id, offset| Ext::Place {
        resource: id,
        heap: HEAP,
        offset,
        size: 64 << 10,
    };
    rig.exec_cmds(&[place(RT, 0)]);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT),
        },
    ]);
    let mut desc = tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE);
    desc.bind_flags = 0x8;
    for (id, offset) in [(TEX_B, 0), (TEX_C, MIB / 2)] {
        rig.exec_cmds(&[place(id, offset)]);
        rig.exec_cmds(&[Cmd::CreateTexture2D {
            id,
            desc,
            row_pitch: 0,
            init: Data::None,
        }]);
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.placed_resources, s.unplaced_resources), (3, 0));

    let (b_bytes, c_bytes) = (
        vec![0x5au8; (SIZE * SIZE * 4) as usize],
        vec![0xa5u8; (SIZE * SIZE * 4) as usize],
    );
    let ps_cb = floats(&[0.0; 4]);
    let before = rig.stats();
    let mut cmds = frame_cmds(&ps_cb);
    cmds.truncate(cmds.len() - 2); // draw done, A's pass still open
    let upload = |id, bytes| Cmd::UpdateSubresource {
        id,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(bytes),
    };
    // C first: B's upload, refused, ends A's encoder, and an upload with no open encoder is
    // never hoisted
    cmds.extend([
        upload(TEX_C, &c_bytes),
        upload(TEX_B, &b_bytes),
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(
        s.hoisted_uploads - before.hoisted_uploads,
        1,
        "only C hoisted"
    );
    assert_eq!(s.er2.hoist_placed - before.er2.hoist_placed, 1);
    assert_eq!(
        s.er2.range_refusals - before.er2.range_refusals,
        1,
        "B overlaps A"
    );
    let whole = Some(Box3 {
        right: SIZE,
        bottom: SIZE,
        back: 1,
        ..Default::default()
    });
    for (id, want) in [(TEX_B, 0x5a), (TEX_C, 0xa5)] {
        let back = readback(&mut rig, id, whole, u64::from(SIZE * SIZE * 4));
        assert!(
            back.iter().all(|&b| b == want),
            "texture {id} lost its upload: {:?}",
            &back[..8]
        );
    }
}
