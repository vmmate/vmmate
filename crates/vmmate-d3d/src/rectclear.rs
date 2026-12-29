//! DXBC shaders for partial-rectangle clears of render targets and depth-stencil views.

use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

/// Render-target component type for [`ps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorKind {
    Float,
    Uint,
    Sint,
}

/// Full-screen triangle vertex shader from `SV_VertexID` at depth `cb0[0].x`. When `layered`,
/// routes `SV_InstanceID` to `SV_RenderTargetArrayIndex` so one instanced draw clears every slice.
pub fn vs(layered: bool) -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    let vid = Opnd::sel1(reg::INPUT, &[0], "x");
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 1], "xyzw")],
    )
    .full(
        "dcl_input_sgv",
        0,
        &[],
        &[Opnd::dst(reg::INPUT, &[0], "x")],
        &[sv::VERTEX_ID],
    );
    if layered {
        a.full(
            "dcl_input_sgv",
            0,
            &[],
            &[Opnd::dst(reg::INPUT, &[1], "x")],
            &[sv::INSTANCE_ID],
        );
    }
    a.full(
        "dcl_output_siv",
        0,
        &[],
        &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")],
        &[sv::POSITION],
    );
    if layered {
        a.full(
            "dcl_output_siv",
            0,
            &[],
            &[Opnd::dst(reg::OUTPUT, &[1], "x")],
            &[sv::RENDER_TARGET_ARRAY_INDEX],
        );
    }
    a.full("dcl_temps", 0, &[], &[], &[2]);
    a.ins("ieq", &[r(0, "xy"), vid, Opnd::imm([1, 2, 0, 0])])
        .ins(
            "movc",
            &[
                r(1, "x"),
                rs(0, "x"),
                Opnd::immf([3.0; 4]),
                Opnd::immf([-1.0; 4]),
            ],
        )
        .ins(
            "movc",
            &[
                r(1, "y"),
                rs(0, "y"),
                Opnd::immf([-3.0; 4]),
                Opnd::immf([1.0; 4]),
            ],
        )
        .ins("mov", &[o(0, "xy"), rs(1, "xy")])
        .ins("mov", &[o(0, "z"), cb(0, 0, "xxxx")])
        .ins("mov", &[o(0, "w"), Opnd::immf([1.0; 4])]);
    if layered {
        a.ins("mov", &[o(1, "x"), v(1, "x")]);
    }
    a.ins("ret", &[]);
    if layered {
        shader(
            &[
                Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1),
                Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 1, 0x1),
            ],
            &[
                Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
                Sig(
                    "SV_RenderTargetArrayIndex",
                    0,
                    sv::RENDER_TARGET_ARRAY_INDEX,
                    1,
                    1,
                    0x1,
                ),
            ],
            &a,
        )
    } else {
        shader(
            &[Sig("SV_VertexID", 0, sv::VERTEX_ID, 1, 0, 0x1)],
            &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
            &a,
        )
    }
}

/// Constant-colour pixel shader: `SV_Target0 = cb0[0]` with `kind`'s output component type.
pub fn ps(kind: ColorKind) -> Vec<u8> {
    let comp = match kind {
        ColorKind::Float => 3,
        ColorKind::Uint => 1,
        ColorKind::Sint => 2,
    };
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.ins(
        "dcl_constant_buffer",
        &[Opnd::src(reg::CONSTANT_BUFFER, &[0, 1], "xyzw")],
    )
    .ins("dcl_output", &[Opnd::dst(reg::OUTPUT, &[0], "xyzw")])
    .ins("mov", &[o(0, "xyzw"), cb(0, 0, "xyzw")])
    .ins("ret", &[]);
    shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig("SV_Target", 0, sv::TARGET, comp, 0, 0xf)],
        &a,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_dxbc::msl::translate;

    #[test]
    fn all_variants_translate_to_msl() {
        let v0 = translate(&vs(false)).expect("vs(false)");
        assert!(!v0.writes_layer);
        assert!(v0.inputs.is_empty());
        assert_eq!(v0.resources.cbuffer_mask(), 1);
        assert!(v0.source.contains("[[vertex_id]]"));
        assert!(!v0.source.contains("[[instance_id]]"));
        assert!(!v0.source.contains("[[render_target_array_index]]"));

        let v1 = translate(&vs(true)).expect("vs(true)");
        assert!(v1.writes_layer);
        assert!(v1.inputs.is_empty());
        assert_eq!(v1.resources.cbuffer_mask(), 1);
        assert!(v1.source.contains("[[vertex_id]]"));
        assert!(v1.source.contains("[[instance_id]]"));
        assert!(v1.source.contains("[[render_target_array_index]]"));

        for (kind, ty) in [
            (ColorKind::Float, "float4"),
            (ColorKind::Uint, "uint4"),
            (ColorKind::Sint, "int4"),
        ] {
            let p = translate(&ps(kind)).expect("ps");
            assert_eq!(p.color_outputs, 1);
            assert_eq!(p.resources.cbuffer_mask(), 1);
            assert!(
                p.source
                    .contains(&format!("{ty} out0_sv_target0 [[color(0)]]")),
                "{kind:?}: {}",
                p.source
            );
        }
    }
}
