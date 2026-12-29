//! Protocol 1.1 through the ring: 1D/3D textures and their updates, CopyResource /
//! CopySubresourceRegion (textures, typeless reinterpretation, buffers), ResolveSubresource,
//! GenerateMips and Readback into the shared heap, each checked with exact bytes read
//! back through `Readback` itself (the path Map(READ) takes).
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, Ext};

const OFF: u64 = 512;

fn rig() -> Rig {
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 16];
    rig
}

/// Readback + Fence; returns the bytes (the range is pre-filled with 0xcd so unwritten
/// bytes show) after checking the fence was signalled.
fn readback(rig: &mut Rig, resource: u32, sub: u32, b: Option<Box3>, len: u64) -> Vec<u8> {
    readback_pitched(rig, resource, sub, b, len, (0, 0))
}

fn readback_pitched(
    rig: &mut Rig,
    resource: u32,
    subresource: u32,
    src_box: Option<Box3>,
    len: u64,
    (row_pitch, depth_pitch): (u32, u32),
) -> Vec<u8> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource,
        src_box,
        offset: OFF,
        len,
        row_pitch,
        depth_pitch,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.p.completed_fence(), fence, "fence after the readback");
    rig.heap[range].to_vec()
}

fn bx(l: u32, t: u32, f: u32, r: u32, b: u32, k: u32) -> Option<Box3> {
    Some(Box3 {
        left: l,
        top: t,
        front: f,
        right: r,
        bottom: b,
        back: k,
    })
}

/// RGBA8 texel bytes of (x, y, z) in the test volumes.
fn texel(x: u32, y: u32, z: u32) -> [u8; 4] {
    [x as u8, y as u8, z as u8, 0x80]
}

fn volume(w: u32, h: u32, d: u32, row: usize, image: usize) -> Vec<u8> {
    let mut v = vec![0xeeu8; image * d as usize];
    for z in 0..d {
        for y in 0..h {
            for x in 0..w {
                let i = z as usize * image + y as usize * row + x as usize * 4;
                v[i..i + 4].copy_from_slice(&texel(x, y, z));
            }
        }
    }
    v
}

fn texels(boxed: &[(u32, u32, u32)]) -> Vec<u8> {
    boxed.iter().flat_map(|&(x, y, z)| texel(x, y, z)).collect()
}

/// Every (x, y, z) of a box in memory order.
fn box_order(
    x: std::ops::Range<u32>,
    y: std::ops::Range<u32>,
    z: std::ops::Range<u32>,
) -> Vec<(u32, u32, u32)> {
    let mut v = Vec::new();
    for k in z {
        for j in y.clone() {
            for i in x.clone() {
                v.push((i, j, k));
            }
        }
    }
    v
}

fn tex3d(
    id: u32,
    (w, h, d): (u32, u32, u32),
    mips: u32,
    init: &[u8],
    pitches: (u32, u32),
) -> Ext<'_> {
    Ext::CreateTexture3D {
        id,
        desc: Texture3DDesc {
            width: w,
            height: h,
            depth: d,
            mip_levels: mips,
            format: DXGI_R8G8B8A8_UNORM,
            bind_flags: 8,
            ..Default::default()
        },
        row_pitch: pitches.0,
        depth_pitch: pitches.1,
        init: if init.is_empty() {
            Data::None
        } else {
            Data::Inline(init)
        },
    }
}

/// CreateTexture3D with padded pitches, 3D UpdateSubresource boxes (front..back), and
/// readbacks of whole subresources and boxes with tight and padded pitches.
#[test]
fn three_d_textures_upload_update_and_read_back_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let init = volume(4, 2, 3, 20, 48);
    rig.exec_cmds(&[tex3d(1, (4, 2, 3), 2, &init, (20, 48))]);
    assert_eq!(rig.take_errors(), vec![]);
    let all = readback(&mut rig, 1, 0, None, 4 * 2 * 3 * 4);
    assert_eq!(all, texels(&box_order(0..4, 0..2, 0..3)));

    // Overwrite the 2x2x2 box at (1, 0, 1) with texel (x + 10, y, z + 10), right after
    // a GPU copy of the volume: the update is a staged blit after the copy, so the copy
    // keeps the old texels.
    let mut upd = Vec::new();
    for (x, y, z) in box_order(1..3, 0..2, 1..3) {
        upd.extend(texel(x + 10, y, z + 10));
    }
    rig.exec_cmds(&[tex3d(2, (4, 2, 3), 2, &[], (0, 0))]);
    rig.push(&[Ext::CopyResource { dst: 2, src: 1 }]);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 0,
        dst_box: bx(1, 0, 1, 3, 2, 3),
        row_pitch: 8,
        depth_pitch: 16,
        data: Data::Inline(&upd),
    }]);
    assert_eq!(rig.stats().blit_uploads, 1);
    assert_eq!(readback(&mut rig, 2, 0, None, 4 * 2 * 3 * 4), all);
    // read the box (1..4, 1..2, 0..3): row 1 only, padded output pitches
    let got = readback_pitched(&mut rig, 1, 0, bx(1, 1, 0, 4, 2, 3), 2 * 16 + 12, (12, 16));
    let mut want = vec![0xcdu8; 2 * 16 + 12];
    for (z, base) in [(0u32, 0usize), (1, 16), (2, 32)] {
        for x in 1..4u32 {
            let t = if (1..3).contains(&x) && (1..3).contains(&z) {
                texel(x + 10, 1, z + 10)
            } else {
                texel(x, 1, z)
            };
            let i = base + (x as usize - 1) * 4;
            want[i..i + 4].copy_from_slice(&t);
        }
    }
    assert_eq!(got, want);

    // mip 1 is 2x1x1: subresource 1
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 1,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&[1, 2, 3, 4, 5, 6, 7, 8]),
    }]);
    assert_eq!(readback(&mut rig, 1, 1, None, 8), [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(rig.take_errors(), vec![]);

    // boxes outside the volume, short data
    rig.exec_cmds(&[
        Cmd::UpdateSubresource {
            id: 1,
            subresource: 0,
            dst_box: bx(0, 0, 2, 1, 1, 4),
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&[0; 8]),
        },
        Cmd::UpdateSubresource {
            id: 1,
            subresource: 0,
            dst_box: bx(0, 0, 0, 2, 2, 2),
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&[0; 16]),
        },
    ]);
    let errors = rig.take_errors();
    assert_eq!(errors.len(), 2, "{errors:?}");
}

/// 1D textures (2D of height 1): arrays with mips, subresource = mip + slice * mips.
#[test]
fn one_d_texture_arrays_address_subresources_like_d3d() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let row: Vec<u8> = (0..32).collect();
    rig.exec_cmds(&[Ext::CreateTexture1D {
        id: 1,
        desc: Texture1DDesc {
            width: 8,
            mip_levels: 2,
            array_size: 2,
            format: DXGI_R8G8B8A8_UNORM,
            bind_flags: 8,
            ..Default::default()
        },
        init: Data::Inline(&row),
    }]);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 3, // mip 1 of slice 1
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&[9; 16]),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(readback(&mut rig, 1, 0, None, 32), row);
    assert_eq!(readback(&mut rig, 1, 3, None, 16), [9; 16]);
    assert_eq!(readback(&mut rig, 1, 1, bx(1, 0, 0, 2, 1, 1), 4), [0; 4]);
    readback(&mut rig, 1, 4, None, 4);
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::BadValue {
            op: op::READBACK,
            what: "texture subresource"
        }]
    );
}

fn tex2d(id: u32, format: u32, (w, h): (u32, u32), mips: u32, init: &[u8]) -> Cmd<'_> {
    Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            mip_levels: mips,
            ..tex_desc(format, w, h)
        },
        row_pitch: 0,
        init: if init.is_empty() {
            Data::None
        } else {
            Data::Inline(init)
        },
    }
}

fn buffer(id: u32, init: &[u8]) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: init.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(init),
    }
}

/// CopyResource of a mip chain and of buffers; CopySubresourceRegion of a box between
/// different formats of one family (staging reinterpretation), of 3D boxes and of buffer
/// byte ranges.
#[test]
fn copies_move_exact_bytes_between_textures_and_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let px: Vec<u8> = (0..64).collect();
    let src: Vec<u8> = (100..132).collect();
    rig.exec_cmds(&[
        tex2d(1, DXGI_R8G8B8A8_UNORM, (4, 4), 2, &px),
        tex2d(2, DXGI_R8G8B8A8_UNORM, (4, 4), 2, &[]),
        tex2d(3, DXGI_B8G8R8A8_UNORM, (4, 4), 1, &[]),
        buffer(10, &src),
        buffer(11, &[0; 32]),
        buffer(12, &[0; 16]),
    ]);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 1,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&[7; 16]),
    }]);
    rig.exec_cmds(&[
        Ext::CopyResource { dst: 2, src: 1 },
        Ext::CopyResource { dst: 11, src: 10 },
        // the 2x2 box at (1, 1) of the RGBA texture to (2, 0) of the BGRA one: bytes
        // are copied as is (D3D only allows this within a family; Metal formats differ)
        Ext::CopySubresourceRegion {
            dst: 3,
            dst_subresource: 0,
            dst_x: 2,
            dst_y: 0,
            dst_z: 0,
            src: 1,
            src_subresource: 0,
            src_box: bx(1, 1, 0, 3, 3, 1),
        },
        Ext::CopySubresourceRegion {
            dst: 12,
            dst_subresource: 0,
            dst_x: 4,
            dst_y: 0,
            dst_z: 0,
            src: 10,
            src_subresource: 0,
            src_box: bx(8, 0, 0, 16, 1, 1),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(readback(&mut rig, 2, 0, None, 64), px);
    assert_eq!(readback(&mut rig, 2, 1, None, 16), [7; 16]);
    assert_eq!(readback(&mut rig, 11, 0, None, 32), src);
    let mut want12 = vec![0u8; 16];
    want12[4..12].copy_from_slice(&src[8..16]);
    assert_eq!(readback(&mut rig, 12, 0, None, 16), want12);
    let got = readback(&mut rig, 3, 0, bx(2, 0, 0, 4, 2, 1), 16);
    let at = |x: usize, y: usize| px[(y * 4 + x) * 4..(y * 4 + x) * 4 + 4].to_vec();
    assert_eq!(got, [at(1, 1), at(2, 1), at(1, 2), at(2, 2)].concat());

    // 3D: a box between volumes
    let init = volume(4, 2, 3, 16, 32);
    rig.exec_cmds(&[
        tex3d(20, (4, 2, 3), 1, &init, (0, 0)),
        tex3d(21, (4, 2, 3), 1, &[], (0, 0)),
    ]);
    rig.exec_cmds(&[Ext::CopySubresourceRegion {
        dst: 21,
        dst_subresource: 0,
        dst_x: 0,
        dst_y: 0,
        dst_z: 0,
        src: 20,
        src_subresource: 0,
        src_box: bx(2, 0, 1, 4, 2, 3),
    }]);
    let got = readback(&mut rig, 21, 0, bx(0, 0, 0, 2, 2, 2), 32);
    assert_eq!(got, texels(&box_order(2..4, 0..2, 1..3)));

    // mismatches are refused
    rig.exec_cmds(&[
        Ext::CopyResource { dst: 3, src: 1 },   // different mip counts
        Ext::CopyResource { dst: 12, src: 10 }, // different sizes
        Ext::CopyResource { dst: 1, src: 10 },  // buffer -> texture
        Ext::CopySubresourceRegion {
            dst: 12,
            dst_subresource: 0,
            dst_x: 12,
            dst_y: 0,
            dst_z: 0,
            src: 10,
            src_subresource: 0,
            src_box: bx(0, 0, 0, 8, 1, 1),
        },
    ]);
    let errors = rig.take_errors();
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert!(
        errors
            .iter()
            .all(|e| matches!(e, ExecError::BadValue { .. })),
        "{errors:?}"
    );
}

/// The Map(READ) pattern: draw into a render target, CopyResource into a staging
/// texture, read the staging texture back. The readback waits for the draw.
#[test]
fn rendered_pixels_reach_the_heap_through_copy_and_readback() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds.pop(); // no Present: nothing has waited for the GPU
    rig.exec_cmds(&cmds);
    rig.exec_cmds(&[Cmd::CreateTexture2D {
        id: 50,
        desc: Texture2DDesc {
            bind_flags: 0,
            usage: 3, // STAGING
            cpu_access: 0x20000,
            ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
        },
        row_pitch: 0,
        init: Data::None,
    }]);
    rig.exec_cmds(&[Ext::CopyResource { dst: 50, src: RT }]);
    let all = readback(&mut rig, 50, 0, None, u64::from(SIZE * SIZE * 4));
    assert_eq!(rig.take_errors(), vec![]);
    let px = |x: u32, y: u32| all[((y * SIZE + x) * 4) as usize..][..4].to_vec();
    assert_eq!(px(8, 8), [153, 51, 51, 255], "triangle (RGBA)");
    assert_eq!(px(0, 0), [0, 0, 255, 255], "clear");
    assert_eq!(rig.stats().readbacks, 1);
}

/// Page-aligned memory standing in for the producer's (protocol 1.5 readbacks).
struct PageMem(*mut u8, std::alloc::Layout);

impl PageMem {
    fn new(len: usize) -> PageMem {
        let l = std::alloc::Layout::from_size_align(len, 1 << 14).unwrap();
        // SAFETY: nonzero size.
        let p = unsafe { std::alloc::alloc(l) };
        assert!(!p.is_null());
        // SAFETY: fresh allocation of `len` bytes.
        unsafe { std::ptr::write_bytes(p, 0xcd, len) };
        PageMem(p, l)
    }
    fn bytes(&self) -> &[u8] {
        // SAFETY: owned allocation; the GPU wrote it before the fence the caller waited for.
        unsafe { std::slice::from_raw_parts(self.0, self.1.size()) }
    }
}

impl Drop for PageMem {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { std::alloc::dealloc(self.0, self.1) }
    }
}

/// 1.5 `ReadbackMemory`: the copy-then-Map pattern without a wait in the executor: the
/// GPU copies the staging texture (and a GPU-written buffer) into producer memory, and
/// the bytes are there once the following fence completes.
#[test]
fn readback_memory_lands_by_the_next_fence_without_a_wait() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    cmds.pop();
    rig.exec_cmds(&cmds);
    rig.exec_cmds(&[Cmd::CreateTexture2D {
        id: 50,
        desc: Texture2DDesc {
            bind_flags: 0,
            usage: 3, // STAGING
            cpu_access: 0x20000,
            ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
        },
        row_pitch: 0,
        init: Data::None,
    }]);
    let len = (SIZE * SIZE * 4) as usize;
    let mem = PageMem::new(len.next_multiple_of(1 << 14));
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::CopyResource { dst: 50, src: RT }]);
    rig.exec_cmds(&[Ext::ReadbackMemory {
        resource: 50,
        subresource: 0,
        src_box: None,
        addr: mem.0 as u64,
        len: mem.1.size() as u64,
        row_pitch: SIZE * 4,
        depth_pitch: SIZE * SIZE * 4,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.p.completed_fence(), fence);
    assert_eq!(rig.take_errors(), vec![]);
    let all = &mem.bytes()[..len];
    let px = |x: u32, y: u32| all[((y * SIZE + x) * 4) as usize..][..4].to_vec();
    assert_eq!(px(8, 8), [153, 51, 51, 255], "triangle (RGBA)");
    assert_eq!(px(0, 0), [0, 0, 255, 255], "clear");
    assert_eq!(mem.bytes()[len], 0xcd, "nothing past the image");
    let s = rig.stats();
    assert_eq!((s.readbacks, s.async_readbacks), (1, 1));
    // Bad regions are errors, nothing written.
    rig.exec_cmds(&[Ext::ReadbackMemory {
        resource: 50,
        subresource: 0,
        src_box: None,
        addr: mem.0 as u64,
        len: 1 << 14,
        row_pitch: SIZE * 4 * 64,
        depth_pitch: 0,
    }]);
    assert_eq!(rig.take_errors().len(), 1, "range shorter than the box");
}

/// A 4x multisampled target cleared, resolved into one slice/mip of an array, read back
/// (draws into multisampled targets: tests/msaa.rs).
#[test]
fn multisampled_targets_resolve_into_array_subresources() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 60,
            desc: Texture2DDesc {
                sample_count: 4,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: 61,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: 60,
                dimension: 6, // TEXTURE2DMS
                ..Default::default()
            },
        },
        Cmd::CreateTexture2D {
            id: 62,
            desc: Texture2DDesc {
                array_size: 2,
                mip_levels: 2,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 8, 8)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::ClearRenderTargetView {
            rtv: 61,
            color: [0.0, 1.0, 0.0, 1.0],
        },
    ]);
    rig.exec_cmds(&[Ext::ResolveSubresource {
        dst: 62,
        dst_subresource: 3, // mip 1 (4x4) of slice 1
        src: 60,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        readback(&mut rig, 62, 3, None, 64),
        [0u8, 255, 0, 255].repeat(16)
    );
    // a 2D view of a multisampled texture, a resolve into the wrong size
    rig.exec_cmds(&[Cmd::CreateView {
        id: 63,
        kind: ViewKind::RenderTarget,
        desc: rtv_desc(60),
    }]);
    rig.exec_cmds(&[Ext::ResolveSubresource {
        dst: 62,
        dst_subresource: 0,
        src: 60,
        src_subresource: 0,
        format: DXGI_R8G8B8A8_UNORM,
    }]);
    let errors = rig.take_errors();
    assert_eq!(
        errors,
        vec![
            ExecError::BadValue {
                op: op::CREATE_VIEW,
                what: "view dimension does not match the texture"
            },
            ExecError::Metal {
                op: op::RESOLVE_SUBRESOURCE,
                msg: "resolve between different sizes".into()
            },
        ]
    );
}

/// GenerateMips through a full SRV and through one starting at mip 1 (the levels above
/// the view's first are untouched).
#[test]
fn generate_mips_fills_the_levels_below_the_view() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        tex2d(1, DXGI_R8G8B8A8_UNORM, (4, 4), 3, &[200; 64]),
        Cmd::CreateView {
            id: 2,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: 1,
                dimension: 4,
                mip: 0,
                mip_levels: u32::MAX,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: 3,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: 1,
                dimension: 4,
                mip: 1,
                mip_levels: 2,
                ..Default::default()
            },
        },
    ]);
    rig.exec_cmds(&[Ext::GenerateMips { view: 2 }]);
    assert_eq!(readback(&mut rig, 1, 1, None, 16), [200; 16]);
    assert_eq!(readback(&mut rig, 1, 2, None, 4), [200; 4]);
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 1,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&[60; 16]),
    }]);
    rig.exec_cmds(&[Ext::GenerateMips { view: 3 }]);
    assert_eq!(readback(&mut rig, 1, 2, None, 4), [60; 4]);
    assert_eq!(readback(&mut rig, 1, 0, None, 64), [200; 64]);
    rig.exec_cmds(&[Ext::GenerateMips { view: 1 }]);
    assert!(matches!(
        rig.take_errors()[..],
        [ExecError::WrongKind {
            op: op::GENERATE_MIPS,
            id: 1,
            ..
        }]
    ));
}

/// Readback ranges are checked against the heap and the box; a read-only heap (the
/// 1.0 `drain`) reports instead of writing.
#[test]
fn readback_ranges_are_bounds_checked() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[tex2d(1, DXGI_R8G8B8A8_UNORM, (4, 4), 1, &[5; 64])]);
    let heap_len = rig.heap.len() as u64;
    let cmds = [
        Ext::Readback {
            resource: 1,
            subresource: 0,
            src_box: None,
            offset: heap_len - 32,
            len: 64,
            row_pitch: 0,
            depth_pitch: 0,
        },
        Ext::Readback {
            resource: 1,
            subresource: 0,
            src_box: None,
            offset: 0,
            len: 63,
            row_pitch: 0,
            depth_pitch: 0,
        },
        Ext::Readback {
            resource: 1,
            subresource: 0,
            src_box: bx(2, 2, 0, 5, 3, 1),
            offset: 0,
            len: 64,
            row_pitch: 0,
            depth_pitch: 0,
        },
        Ext::Readback {
            resource: 1,
            subresource: 0,
            src_box: None,
            offset: 0,
            len: 64,
            row_pitch: 14, // not whole pixels
            depth_pitch: 0,
        },
    ];
    rig.exec_cmds(&cmds);
    let errors = rig.take_errors();
    assert_eq!(errors.len(), 4, "{errors:?}");
    assert!(rig.heap.iter().all(|&b| b == 0), "nothing written");

    // the read-only drain
    rig.push(&[Ext::Readback {
        resource: 1,
        subresource: 0,
        src_box: None,
        offset: 0,
        len: 64,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.p.commit();
    let heap = rig.heap.clone();
    rig.exec.drain(&mut rig.c, &heap, &mut |_| {}).unwrap();
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::Unsupported {
            op: op::READBACK,
            what: "readback into a read-only upload heap"
        }]
    );
}

/// A depth texture (`bind`: DEPTH_STENCIL + SHADER_RESOURCE, or 0 for a staging copy)
/// and, for depth-bound ones, its DSV.
fn depth_tex(id: u32, format: u32, dsv_format: u32, bind: u32) -> Vec<Cmd<'static>> {
    let mut cmds = vec![Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            bind_flags: bind,
            ..tex_desc(format, 4, 2)
        },
        row_pitch: 0,
        init: Data::None,
    }];
    if bind != 0 {
        cmds.push(Cmd::CreateView {
            id: id + 1,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: id,
                format: dsv_format,
                dimension: 3,
                ..Default::default()
            },
        });
    }
    cmds
}

const DS_BIND: u32 = 0x40 | 0x8;

/// D32_FLOAT depth reads back as its floats, directly and through a CopyResource into
/// an R32_TYPELESS staging texture (a colour texture: depth -> R32 copy); depth textures
/// take UpdateSubresource (a staging blit: Metal has no CPU access to them).
#[test]
fn depth_textures_read_back_their_depth_values() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&depth_tex(1, 39, 40, DS_BIND)); // R32_TYPELESS / D32_FLOAT
    rig.exec_cmds(&depth_tex(3, 39, 0, 0)); // staging R32_TYPELESS
    rig.exec_cmds(&[Cmd::ClearDepthStencilView {
        dsv: 2,
        flags: 1,
        depth: 0.25,
        stencil: 0,
    }]);
    rig.exec_cmds(&[Ext::CopyResource { dst: 3, src: 1 }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        readback(&mut rig, 1, 0, None, 32),
        0.25f32.to_le_bytes().repeat(8)
    );
    assert_eq!(
        readback(&mut rig, 3, 0, None, 32),
        0.25f32.to_le_bytes().repeat(8)
    );
    let ramp: Vec<u8> = (0..8)
        .flat_map(|i| (i as f32 / 7.0).to_le_bytes())
        .collect();
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 1,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&ramp),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(readback(&mut rig, 1, 0, None, 32), ramp);
}

/// D24_UNORM_S8_UINT and D32_FLOAT_S8X24_UINT in D3D's byte layout: Metal's
/// Depth32Float_Stencil8 aspects are packed on readback (depth -> 24-bit UNORM, ties to
/// even; stencil in the top byte / the second word) and unpacked on UpdateSubresource;
/// staging textures of the families copy them whole.
#[test]
fn depth_stencil_textures_use_d3d_layouts() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&depth_tex(1, 44, 45, DS_BIND)); // R24G8_TYPELESS / D24_UNORM_S8_UINT
    rig.exec_cmds(&depth_tex(3, 44, 0, 0)); // staging R24G8_TYPELESS
    rig.exec_cmds(&depth_tex(5, 19, 20, DS_BIND)); // R32G8X24_TYPELESS / D32_FLOAT_S8X24
    let clear = |dsv, depth, stencil| Cmd::ClearDepthStencilView {
        dsv,
        flags: 3,
        depth,
        stencil,
    };
    rig.exec_cmds(&[clear(2, 0.25, 7), clear(6, 0.3, 0xab)]);
    rig.exec_cmds(&[Ext::CopyResource { dst: 3, src: 1 }]);
    assert_eq!(rig.take_errors(), vec![]);
    // 0.25 * (2^24 - 1) = 4194303.75 -> 0x400000; stencil 7 in bits 24-31
    let d24 = [0x00, 0x00, 0x40, 0x07].repeat(8);
    assert_eq!(readback(&mut rig, 1, 0, None, 32), d24);
    assert_eq!(readback(&mut rig, 3, 0, None, 32), d24, "staging copy");
    let mut d32s8 = 0.3f32.to_le_bytes().to_vec();
    d32s8.extend([0xab, 0, 0, 0]);
    assert_eq!(readback(&mut rig, 5, 0, None, 64), d32s8.repeat(8));

    // Every pixel different (depth k * 0x1fffff + 1, stencil 0x10 + k), written into
    // the staging texture, copied into the depth texture, read back unchanged: unorm24
    // -> f32 -> unorm24 is exact.
    let px = |k: u32| ((k * 0x1f_ffff + 1) | (0x10 + k) << 24).to_le_bytes();
    let values: Vec<u8> = (0..8).flat_map(px).collect();
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 3,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&values),
    }]);
    rig.exec_cmds(&[Ext::CopyResource { dst: 1, src: 3 }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(readback(&mut rig, 1, 0, None, 32), values);
    // a 2x2 box at (1, 0), rows 12 bytes apart (4 bytes of padding untouched)
    let got = readback_pitched(&mut rig, 1, 0, bx(1, 0, 0, 3, 2, 1), 24, (12, 0));
    let want: Vec<u8> = [px(1), px(2), [0xcd; 4], px(5), px(6), [0xcd; 4]].concat();
    assert_eq!(got, want);
    // D32S8X24 update of one pixel through a box
    let one = [0.5f32.to_le_bytes(), [0x3c, 0xff, 0xff, 0xff]].concat();
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: 5,
        subresource: 0,
        dst_box: bx(3, 1, 0, 4, 2, 1),
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&one),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let all = readback(&mut rig, 5, 0, None, 64);
    assert_eq!(all[..56], d32s8.repeat(7));
    assert_eq!(all[56..], [0.5f32.to_le_bytes(), [0x3c, 0, 0, 0]].concat());
}

/// 1.16 `CopyBufferToTexture`: a box of footprint rows (256-byte pitch, as D3D12 lays
/// them out) from a buffer over producer memory lands in an RGBA texture's box and in a
/// BC1 texture's block, by GPU blits; ranges past the buffer and non-buffer sources are
/// errors.
#[test]
fn buffer_rows_copy_into_texture_boxes_on_the_gpu() {
    vmmate_gpulock::gpu_test_guard!();
    const BC1: u32 = 71; // DXGI_FORMAT_BC1_UNORM
    let mut rig = rig();
    let mem = PageMem::new(1 << 14);
    let at = |off: usize| {
        // SAFETY: inside the 16 KiB allocation (callers stay below it).
        unsafe { mem.0.add(off) }
    };
    // RGBA rows for a 4x4 box at (2, 3), from byte 512, 256 bytes apart
    for y in 0..4u32 {
        for x in 0..4u32 {
            let t = texel(x + 2, y + 3, 0);
            // SAFETY: 512 + 3 * 256 + 16 < 16 KiB.
            unsafe {
                std::ptr::copy_nonoverlapping(t.as_ptr(), at(512 + (y * 256 + x * 4) as usize), 4)
            };
        }
    }
    // one BC1 block (8 bytes) at byte 4096
    let block: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
    // SAFETY: inside the allocation.
    unsafe { std::ptr::copy_nonoverlapping(block.as_ptr(), at(4096), 8) };
    rig.exec_cmds(&[
        tex2d(20, DXGI_R8G8B8A8_UNORM, (8, 8), 1, &[0; 256]),
        tex2d(22, BC1, (8, 8), 1, &[0; 32]),
        Cmd::CreateBuffer {
            id: 21,
            desc: BufferDesc {
                size: 1 << 14,
                bind_flags: 0,
                ..Default::default()
            },
            init: Data::None,
        },
    ]);
    rig.exec_cmds(&[Ext::BufferMemory {
        buffer: 21,
        addr: mem.0 as u64,
        len: 1 << 14,
    }]);
    let copy = |dst, b: Box3, offset, row_pitch| Ext::CopyBufferToTexture {
        dst,
        dst_subresource: 0,
        dst_box: b,
        src: 21,
        offset,
        row_pitch,
        depth_pitch: row_pitch * 4,
    };
    rig.exec_cmds(&[
        copy(20, bx(2, 3, 0, 6, 7, 1).unwrap(), 512, 256),
        copy(22, bx(4, 0, 0, 8, 4, 1).unwrap(), 4096, 256),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().buffer_texture_copies, 2);
    let got = readback(&mut rig, 20, 0, None, 256);
    for y in 0..8u32 {
        for x in 0..8u32 {
            let inside = (2..6).contains(&x) && (3..7).contains(&y);
            let want = if inside { texel(x, y, 0) } else { [0; 4] };
            let i = ((y * 8 + x) * 4) as usize;
            assert_eq!(got[i..i + 4], want, "texel ({x}, {y})");
        }
    }
    let bc = readback(&mut rig, 22, 0, None, 32);
    assert_eq!(&bc[8..16], &block, "block (1, 0)");
    assert_eq!(&bc[..8], &[0; 8], "block (0, 0) untouched");
    assert_eq!(&bc[16..], &[0; 16], "row 1 untouched");
    // errors: rows past the buffer, a texture as the source
    rig.exec_cmds(&[copy(
        20,
        bx(0, 0, 0, 4, 4, 1).unwrap(),
        (1 << 14) - 512,
        256,
    )]);
    rig.exec_cmds(&[Ext::CopyBufferToTexture {
        dst: 20,
        dst_subresource: 0,
        dst_box: bx(0, 0, 0, 1, 1, 1).unwrap(),
        src: 22,
        offset: 0,
        row_pitch: 256,
        depth_pitch: 256,
    }]);
    assert_eq!(rig.take_errors().len(), 2, "short range, texture source");
}
