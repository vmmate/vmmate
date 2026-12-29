//! Packed 16-bit and 3D/cube format coverage through the GPU ring:
//! - 3D B4G4R4A4_UNORM sampled through an SRV reads D3D's channel order at a non-zero slice.
//! - Sampled / BC / packed-16 formats create cleanly as 2D, 3D and cube textures (and SRVs).
//! - Copying a buffer of 16-bit texel bytes into a 3D B4G4R4A4_UNORM texture and reading back
//!   preserves every byte.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const B4G4R4A4: u32 = 115;

/// Packs 4-bit channels in D3D's `DXGI_FORMAT_B4G4R4A4_UNORM` order:
/// blue bits 0-3, green 4-7, red 8-11, alpha 12-15.
fn pack_b4g4r4a4(r: u16, g: u16, b: u16, a: u16) -> [u8; 2] {
    ((b & 0xf) | ((g & 0xf) << 4) | ((r & 0xf) << 8) | ((a & 0xf) << 12)).to_le_bytes()
}

/// ps_4_0: `o0 = t0.sample(s0, v1.xyz)` on a Texture3D.
fn sample3d_pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0300_005a, 0x0010_6000, 0,                       // dcl_sampler s0
        0x0400_2858, 0x0010_7000, 0, 0x0000_5555,          // dcl_resource_texture3d t0
        0x0900_0045, 0x0010_20f2, 0, 0x0010_1e46, 1,       // sample o0, v1.xyzw,
        0x0010_7e46, 0, 0x0010_6000, 0,                    //   t0.xyzw, s0
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

/// 3D B4G4R4A4_UNORM (4x2x3) uploaded with known per-slice texels and sampled through a 3D SRV
/// at slices 1 and 2: verifies D3D's channel order (B 0-3, G 4-7, R 8-11, A 12-15).
#[test]
fn b4g4r4a4_3d_srv_reads_d3d_channel_order_at_nonzero_slice() {
    vmmate_gpulock::gpu_test_guard!();
    const PS3D: u32 = 40;
    const POINT: u32 = 41;
    const UV_VB: u32 = 42;
    const TEX: u32 = 100;
    const SRV: u32 = 101;

    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // Vertex COLOR is (1, 1, 1, 1); vertex cb0[0] sets the (u, v, w, 1) sample coordinate.
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  1.0, 1.0, 1.0, 1.0,
         0.0,  0.5,  1.0, 1.0, 1.0, 1.0,
         0.5, -0.5,  1.0, 1.0, 1.0, 1.0,
    ]);
    let ps = sample3d_pixel_shader();
    // 4x2x3 volume: distinct nibbles on slices 1 and 2 (0x0000 on slice 0).
    let slices = [
        pack_b4g4r4a4(0, 0, 0, 0),
        pack_b4g4r4a4(12, 8, 3, 10),
        pack_b4g4r4a4(15, 5, 10, 2),
    ];
    let mut init = Vec::with_capacity(4 * 2 * 3 * 2);
    for px in slices {
        for _ in 0..(4 * 2) {
            init.extend_from_slice(&px);
        }
    }
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: PS3D,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateSampler {
            id: POINT,
            desc: sampler_desc(0, 3),
        },
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
    ]);
    rig.exec_cmds(&[Ext::CreateTexture3D {
        id: TEX,
        desc: Texture3DDesc {
            width: 4,
            height: 2,
            depth: 3,
            mip_levels: 1,
            format: B4G4R4A4,
            bind_flags: 8,
            ..Default::default()
        },
        row_pitch: 4 * 2,
        depth_pitch: 4 * 2 * 2,
        init: Data::Inline(&init),
    }]);
    rig.exec_cmds(&[Cmd::CreateView {
        id: SRV,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource: TEX,
            format: B4G4R4A4,
            dimension: 8, // D3D11_SRV_DIMENSION_TEXTURE3D
            mip: 0,
            mip_levels: 1,
            first_slice: 0,
            slices: 1,
        },
    }]);
    assert_eq!(rig.take_errors(), vec![]);

    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let samplers = [POINT];
    let srvs = [SRV];
    let mut sample_at = |w: f32| -> [u8; 4] {
        let coord = floats(&[0.5, 0.5, w, 1.0]);
        let before = rig.frames.len();
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    ps: PS3D,
                    ..state()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            },
            Cmd::SetConstantBytes {
                stage: ShaderStage::Vertex,
                slot: 0,
                bytes: &coord,
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                views: List::Slice(&srvs),
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&samplers),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.frames[before].px(8, 8)
    };

    // Presented pixels are BGRA; n / 15 * 255 == n * 17 exactly.
    assert_eq!(
        sample_at(0.5),
        [3 * 17, 8 * 17, 12 * 17, 10 * 17],
        "slice 1 (r=12, g=8, b=3, a=10)"
    );
    assert_eq!(
        sample_at(5.0 / 6.0),
        [10 * 17, 5 * 17, 15 * 17, 2 * 17],
        "slice 2 (r=15, g=5, b=10, a=2)"
    );
}

/// Sampled-only, BC and packed-16 formats create as 2D, 3D and cube textures (and SRVs) with
/// no executor error.
#[test]
fn sampled_bc_and_packed16_formats_create_as_2d_3d_and_cube() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let formats = [65, 67, 71, 74, 77, 80, 83, 95, 98, 85, 86, 115];
    let mut next_id = 10u32;
    let mut id = || {
        let i = next_id;
        next_id += 1;
        i
    };
    for fmt in formats {
        let t2d = id();
        let t3d = id();
        let tcube = id();
        let v2d = id();
        let v3d = id();
        let vcube = id();
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: t2d,
                desc: Texture2DDesc {
                    width: 4,
                    height: 4,
                    mip_levels: 1,
                    array_size: 1,
                    format: fmt,
                    sample_count: 1,
                    bind_flags: 8,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateTexture2D {
                id: tcube,
                desc: Texture2DDesc {
                    width: 4,
                    height: 4,
                    mip_levels: 1,
                    array_size: 6,
                    format: fmt,
                    sample_count: 1,
                    bind_flags: 8,
                    misc_flags: 4, // D3D11_RESOURCE_MISC_TEXTURECUBE
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            },
        ]);
        rig.exec_cmds(&[Ext::CreateTexture3D {
            id: t3d,
            desc: Texture3DDesc {
                width: 4,
                height: 4,
                depth: 4,
                mip_levels: 1,
                format: fmt,
                bind_flags: 8,
                ..Default::default()
            },
            row_pitch: 0,
            depth_pitch: 0,
            init: Data::None,
        }]);
        rig.exec_cmds(&[
            Cmd::CreateView {
                id: v2d,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: t2d,
                    format: fmt,
                    dimension: 4, // TEXTURE2D
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            },
            Cmd::CreateView {
                id: v3d,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: t3d,
                    format: fmt,
                    dimension: 8, // TEXTURE3D
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            },
            Cmd::CreateView {
                id: vcube,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: tcube,
                    format: fmt,
                    dimension: 9, // TEXTURECUBE
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 6,
                },
            },
        ]);
        assert_eq!(rig.take_errors(), vec![], "format {fmt}");
    }
}

/// Copying a buffer of 16-bit (`R16_UINT`) bytes into a 3D `B4G4R4A4_UNORM` texture via
/// `CopyBufferToTexture` and reading back returns the exact same bytes.
#[test]
fn copy_buffer_bytes_into_3d_b4g4r4a4_and_read_back() {
    vmmate_gpulock::gpu_test_guard!();
    const OFF: u64 = 512;
    const TEX: u32 = 1;
    const BUF: u32 = 2;
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 16];

    let row_pitch = 256usize;
    let depth_pitch = row_pitch * 2;
    let mut src = vec![0xeeu8; depth_pitch * 3];
    let mut want = Vec::with_capacity(4 * 2 * 3 * 2);
    for z in 0..3u16 {
        for y in 0..2u16 {
            for x in 0..4u16 {
                let word: u16 = ((z + 1) << 12) | ((y + 3) << 8) | ((x + 5) << 4) | (x ^ y ^ z);
                let bytes = word.to_le_bytes();
                let at = z as usize * depth_pitch + y as usize * row_pitch + x as usize * 2;
                src[at..at + 2].copy_from_slice(&bytes);
                want.extend_from_slice(&bytes);
            }
        }
    }

    rig.exec_cmds(&[Ext::CreateTexture3D {
        id: TEX,
        desc: Texture3DDesc {
            width: 4,
            height: 2,
            depth: 3,
            mip_levels: 1,
            format: B4G4R4A4,
            bind_flags: 8,
            ..Default::default()
        },
        row_pitch: 0,
        depth_pitch: 0,
        init: Data::None,
    }]);
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: BUF,
        desc: BufferDesc {
            size: src.len() as u32,
            bind_flags: 0,
            ..Default::default()
        },
        init: Data::Inline(&src),
    }]);
    rig.exec_cmds(&[Ext::CopyBufferToTexture {
        dst: TEX,
        dst_subresource: 0,
        dst_box: Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 4,
            bottom: 2,
            back: 3,
        },
        src: BUF,
        offset: 0,
        row_pitch: row_pitch as u32,
        depth_pitch: depth_pitch as u32,
    }]);
    assert_eq!(rig.take_errors(), vec![]);

    let len = want.len() as u64;
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: TEX,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.p.completed_fence(), fence);
    assert_eq!(&rig.heap[range], want.as_slice());
}
