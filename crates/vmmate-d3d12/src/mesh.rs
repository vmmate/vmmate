//! D3D12 mesh pipelines, the platform-independent parts (docs/designs/d3d12-mesh.md): the
//! DispatchMesh grid limits and the check that a pixel shader's inputs are written by the mesh
//! shader (D9). The containers come from the app: every offset and count is bounds-checked by
//! vmmate-dxbc's container and signature parsers, and a container they refuse is not judged
//! here (the executor's pipeline build is the backstop).

use vmmate_dxbc::{Container, DxbcError, SigElement};

/// D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION.
pub const MAX_GROUPS_PER_DIM: u32 = 65535;
/// D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID.
pub const MAX_GROUPS: u64 = 1 << 22;

/// Whether a DispatchMesh grid runs anything under D3D12's limits: no dimension 0, none past
/// [`MAX_GROUPS_PER_DIM`], the product at most [`MAX_GROUPS`] (past them the debug layer
/// rejects the call; we draw nothing rather than something undefined).
pub fn grid_runs(g: [u32; 3]) -> bool {
    g.iter().all(|&n| (1..=MAX_GROUPS_PER_DIM).contains(&n))
        && g.iter().map(|&n| u64::from(n)).product::<u64>() <= MAX_GROUPS
}

/// D3D_NAME values a pixel shader input need not find among the mesh shader's outputs: the
/// ones the rasterizer generates (SV_IsFrontFace, SV_SampleIndex, SV_Barycentrics,
/// SV_ShadingRate, SV_Coverage, SV_InnerCoverage), SV_Position (the rasterized position),
/// and the per-primitive values that read 0 when not written (SV_RenderTargetArrayIndex,
/// SV_ViewportArrayIndex, SV_PrimitiveID). Not judged, so never a false refusal; the
/// executor's pipeline build is the backstop (plan review, d3d12-mesh.md D9).
const PIXEL_GENERATED: [u32; 10] = [1, 4, 5, 7, 9, 10, 23, 24, 66, 70];
/// The same by name (SV_ViewID has no D3D_NAME in a signature).
const PIXEL_GENERATED_NAMES: [&str; 11] = [
    "SV_IsFrontFace",
    "SV_SampleIndex",
    "SV_Barycentrics",
    "SV_ShadingRate",
    "SV_Coverage",
    "SV_InnerCoverage",
    "SV_ViewID",
    "SV_Position",
    "SV_RenderTargetArrayIndex",
    "SV_ViewportArrayIndex",
    "SV_PrimitiveID",
];

/// The result of [`link_pixel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    /// Every input the pixel shader reads is a mesh shader output (per vertex or per
    /// primitive) or a pixel-generated system value.
    Linked,
    /// A signature could not be read: not judged.
    Unknown,
    /// The pixel shader reads `semantic``index`, which the mesh shader does not write.
    Missing { semantic: String, index: u32 },
}

fn generated(e: &SigElement) -> bool {
    PIXEL_GENERATED.contains(&e.system_value)
        || PIXEL_GENERATED_NAMES
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&e.semantic))
}

/// Links a mesh shader's outputs (OSG1 per vertex, PSG1 per primitive: none without one) to
/// a pixel shader's inputs (ISG1), by semantic name (ASCII case-insensitive) and index, as
/// Windows and vkd3d-proton do at pipeline creation. Inputs the pixel shader declares but never
/// reads (an empty read mask) are not required.
pub fn link_pixel(ms: &[u8], ps: &[u8]) -> Link {
    let (Ok(m), Ok(p)) = (Container::parse(ms), Container::parse(ps)) else {
        return Link::Unknown;
    };
    let Ok(vertex) = m.output_signature() else {
        return Link::Unknown;
    };
    // (PSG1 is the mesh shader's primitive output signature)
    let primitive = match m.patch_constant_signature() {
        Ok(p) => p,
        Err(DxbcError::MissingChunk(_)) => Vec::new(),
        Err(_) => return Link::Unknown,
    };
    let Ok(inputs) = p.input_signature() else {
        return Link::Unknown;
    };
    for i in inputs.iter().filter(|i| i.rw_mask != 0 && !generated(i)) {
        let written = vertex.iter().chain(&primitive).any(|o| {
            o.semantic_index == i.semantic_index && o.semantic.eq_ignore_ascii_case(&i.semantic)
        });
        if !written {
            return Link::Missing {
                semantic: i.semantic.clone(),
                index: i.semantic_index,
            };
        }
    }
    Link::Linked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dgs(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../vmmate-dxil/tests/corpus/mesh/Samples__Desktop__D3D12MeshShaders__src__{name}.cso"
        ));
        std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    /// Every pipeline the DGS mesh samples build links; a pixel shader from another sample that
    /// reads what the mesh shader does not write is refused, naming the input.
    #[test]
    fn dgs_meshlet_shaders_link() {
        for (ms, ps) in [
            (
                "MeshletRender__MeshletMS.hlsl.main.ms_6_5",
                "MeshletRender__MeshletPS.hlsl.main.ps_6_0",
            ),
            (
                "MeshletInstancing__MeshletMS.hlsl.main.ms_6_5",
                "MeshletInstancing__MeshletPS.hlsl.main.ps_6_0",
            ),
            (
                "MeshletCull__MeshletMS.hlsl.main.ms_6_5",
                "MeshletCull__MeshletPS.hlsl.main.ps_6_0",
            ),
            (
                "MeshletCull__BoundingSphereMS.hlsl.main.ms_6_5",
                "MeshletCull__DebugDrawPS.hlsl.main.ps_6_0",
            ),
            (
                "MeshletCull__FrustumMS.hlsl.main.ms_6_5",
                "MeshletCull__DebugDrawPS.hlsl.main.ps_6_0",
            ),
            (
                "MeshletCull__NormalConeMS.hlsl.main.ms_6_5",
                "MeshletCull__DebugDrawPS.hlsl.main.ps_6_0",
            ),
            (
                "DynamicLOD__MeshletMS.hlsl.main.ms_6_5",
                "DynamicLOD__MeshletPS.hlsl.main.ps_6_0",
            ),
        ] {
            assert_eq!(link_pixel(&dgs(ms), &dgs(ps)), Link::Linked, "{ms} + {ps}");
        }
        assert_eq!(
            link_pixel(
                &dgs("MeshletRender__MeshletMS.hlsl.main.ms_6_5"),
                &dgs("DynamicLOD__MeshletPS.hlsl.main.ps_6_0")
            ),
            Link::Missing {
                semantic: "COLOR".into(),
                index: 2
            }
        );
        assert!(matches!(
            link_pixel(
                &dgs("MeshletCull__BoundingSphereMS.hlsl.main.ms_6_5"),
                &dgs("MeshletRender__MeshletPS.hlsl.main.ps_6_0")
            ),
            Link::Missing { .. }
        ));
    }

    /// Unreadable containers are not judged (never a false refusal); truncations and bit
    /// flips of a real one never panic.
    #[test]
    fn unreadable_signatures_are_not_judged() {
        let ms = dgs("MeshletRender__MeshletMS.hlsl.main.ms_6_5");
        let ps = dgs("MeshletRender__MeshletPS.hlsl.main.ps_6_0");
        assert_eq!(link_pixel(&[], &ps), Link::Unknown);
        assert_eq!(link_pixel(&ms, b"DXBC"), Link::Unknown);
        for n in (0..ms.len()).step_by(7) {
            let _ = link_pixel(&ms[..n], &ps);
            let mut flipped = ps.clone();
            flipped[n % ps.len()] ^= 0x5a;
            let _ = link_pixel(&ms, &flipped);
        }
    }

    #[test]
    fn grid_limits_follow_d3d12() {
        assert!(grid_runs([1, 1, 1]));
        assert!(grid_runs([65535, 64, 1]));
        assert!(grid_runs([4096, 1024, 1]));
        assert!(!grid_runs([4096, 1025, 1]));
        assert!(!grid_runs([65536, 1, 1]));
        assert!(!grid_runs([0, 1, 1]));
        assert!(!grid_runs([u32::MAX, u32::MAX, u32::MAX]));
    }
}
