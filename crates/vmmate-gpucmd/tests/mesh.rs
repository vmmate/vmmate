//! D3D12 mesh pipelines on the wire (`MINOR_MESH`): `Ext::DispatchMesh` and the mesh shader
//! stages, which only `CreateShader` takes.

use vmmate_gpucmd::cmd::{Data, ShaderStage, limits, op};
use vmmate_gpucmd::{Any, Cmd, Ext, decode_any_record, decode_record, encode_record};

fn mesh(amplification: u32, [x, y, z]: [u32; 3], buffer: u32, offset: u32) -> Ext<'static> {
    Ext::DispatchMesh {
        amplification,
        x,
        y,
        z,
        buffer,
        offset,
    }
}

#[test]
fn dispatch_mesh_round_trips() {
    for c in [
        mesh(0, [1, 1, 1], 0, 0),
        mesh(7, [65535, 64, 1], 0, 0),
        mesh(7, [0, 5, 5], 0, 0),
        mesh(0, [0, 0, 0], 9, 12),
        mesh(3, [0, 0, 0], 9, u32::MAX - 3),
    ] {
        let rec = encode_record(&c);
        assert_eq!(rec.len(), 32, "header 8 + six words");
        assert_eq!(&rec[4..6], &op::DISPATCH_MESH.to_le_bytes());
        assert!(Ext::is_ext(c.opcode()));
        assert_eq!(decode_any_record(&rec), Ok(Any::Ext(c)));
        // a decoder without the command skips it as unknown
        assert!(decode_record(&rec).is_err());
    }
}

#[test]
fn dispatch_mesh_rejections() {
    let bad = |c: Ext<'_>| assert!(decode_any_record(&encode_record(&c)).is_err(), "{c:?}");
    // past D3D12's per-dimension and per-grid limits
    bad(mesh(0, [limits::MESH_GROUPS + 1, 1, 1], 0, 0));
    bad(mesh(0, [65535, 65535, 1], 0, 0));
    bad(mesh(0, [4096, 1025, 1], 0, 0));
    // a direct grid with an offset; an indirect one with a grid or unaligned
    bad(mesh(0, [1, 1, 1], 0, 4));
    bad(mesh(0, [1, 0, 0], 5, 0));
    bad(mesh(0, [0, 0, 0], 5, 2));
    // exactly at the grid limit is fine
    let ok = mesh(0, [4096, 1024, 1], 0, 0);
    assert!(decode_any_record(&encode_record(&ok)).is_ok());
    // truncated
    let rec = encode_record(&mesh(0, [1, 1, 1], 0, 0));
    assert!(decode_any_record(&rec[..rec.len() - 4]).is_err());
}

/// Mesh and amplification shaders are created like the other stages, but bind through the
/// vertex and geometry tables: every binding command refuses the two stages.
#[test]
fn mesh_stages_only_in_create_shader() {
    for stage in [ShaderStage::Mesh, ShaderStage::Amplification] {
        let c = Cmd::CreateShader {
            id: 4,
            stage,
            dxbc: Data::Inline(b"DXBC"),
        };
        assert_eq!(decode_any_record(&encode_record(&c)), Ok(Any::Core(c)));
        let refused = [
            encode_record(&Cmd::SetConstantBuffer {
                stage,
                slot: 0,
                buffer: 1,
                offset: 0,
                size: 0,
            }),
            encode_record(&Cmd::SetConstantBytes {
                stage,
                slot: 0,
                bytes: &[0; 16],
            }),
            encode_record(&Cmd::SetShaderResources {
                stage,
                start_slot: 0,
                views: vmmate_gpucmd::List::Slice(&[1]),
            }),
            encode_record(&Cmd::SetSamplers {
                stage,
                start_slot: 0,
                samplers: vmmate_gpucmd::List::Slice(&[1]),
            }),
            encode_record(&Ext::HeapTables {
                stage,
                res: 1,
                smp: 0,
                bases: vmmate_gpucmd::List::Slice(&[0]),
            }),
        ];
        for rec in refused {
            assert!(decode_any_record(&rec).is_err(), "{stage:?}");
        }
    }
    // a stage value past the enum
    let mut rec = encode_record(&Cmd::CreateShader {
        id: 4,
        stage: ShaderStage::Mesh,
        dxbc: Data::Inline(b"DXBC"),
    });
    rec[12..16].copy_from_slice(&8u32.to_le_bytes());
    assert!(decode_any_record(&rec).is_err());
}

/// The mesh protocol minor: a consumer of this build
/// advertises it, and no other feature minor shares it (the crate's const check covers every
/// MINOR_* constant).
#[test]
fn mesh_minor_is_numbered_and_unique() {
    use vmmate_gpucmd::{MINOR_DRAW_INDIRECT, MINOR_MESH, MINOR_OCCLUSION, MINOR_TIMESTAMPS};
    const { assert!(MINOR_MESH <= vmmate_gpucmd::VERSION_MINOR) };
    for m in [
        MINOR_DRAW_INDIRECT,
        MINOR_TIMESTAMPS,
        MINOR_OCCLUSION,
        vmmate_gpucmd::cmd::MINOR_SO12,
        vmmate_gpucmd::cmd::MINOR_GAMMA,
        vmmate_gpucmd::vsync::MINOR_VSYNC,
        vmmate_gpucmd::tiles::MINOR,
    ] {
        assert_ne!(m, MINOR_MESH);
    }
}
