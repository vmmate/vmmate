//! Fixed Metal argument indices of translated shaders: one table for vmmate-dxbc,
//! vmmate-dxil and the executor, so the binding models cannot drift
//! apart and every fixed index is checked against the others it can meet in one stage.
//!
//! Two models:
//! - **Root model** (D3D12 native lists on Metal 4; vmmate-dxil `Binding::Root`,
//!   vmmate-dxbc `translate_root`): the root arguments at `buffer(ROOT_ARGS)`, the
//!   `VmmHeaps` record at `buffer(ROOT_HEAPS)`, vertex buffers from
//!   `buffer(ROOT_VERTEX_BUFFER_BASE)`, one auxiliary buffer per stage at
//!   `buffer(ROOT_AUX)` (vertex z bias, mesh z bias, compute loop-budget hit table) and
//!   static samplers MSL cannot express as `constexpr sampler` at `sampler(n)`. Textures,
//!   samplers and views otherwise reach the shader only through heap records, so no
//!   `texture(n)` index is used. There is no draw-info buffer: Metal passes the base vertex
//!   and instance to vertex functions. Geometry, hull and domain shaders have no root-model
//!   translation (their emulation kernels use `buffer(0..10)`); their lists replay.
//! - **Slot model** (D3D11 and the D3D12 replay): vertex buffers `buffer(0..15)`, constant
//!   buffers `buffer(16 + n)`, textures `texture(n)`, samplers `sampler(n)` and the
//!   auxiliary indices below. Some indices are shared on purpose by bindings a translator
//!   never emits together (see [`SLOT_USES`]); the translators refuse the shaders that
//!   would need both.
//!
//! Metal 4 argument tables hold at most [`MAX_BUFFERS`] buffers, [`MAX_TEXTURES`] textures
//! and [`MAX_SAMPLERS`] samplers (MTL4ArgumentTableDescriptor); every index here fits.

/// MTL4ArgumentTableDescriptor maxBufferBindCount.
pub const MAX_BUFFERS: u32 = 31;
/// MTL4ArgumentTableDescriptor maxTextureBindCount.
pub const MAX_TEXTURES: u32 = 128;
/// MTL4ArgumentTableDescriptor maxSamplerStateBindCount.
pub const MAX_SAMPLERS: u32 = 16;

// ---- root model ----

/// Root arguments (`VmmRoot`): parameters at their RootParam byte offsets.
pub const ROOT_ARGS: u32 = 0;
/// `VmmHeaps { u64 res; u64 smp; u32 res_count; u32 smp_count; }`.
pub const ROOT_HEAPS: u32 = 1;
/// First vertex buffer (input slot 0); input slot n binds at `ROOT_VERTEX_BUFFER_BASE + n`.
pub const ROOT_VERTEX_BUFFER_BASE: u32 = 2;
/// Vertex buffers the root model binds (input slots 0..16, as the slot model and
/// vmmate-metal's `MAX_VERTEX_BUFFERS`); a list using a higher input slot replays.
pub const ROOT_VERTEX_BUFFERS: u32 = 16;
/// The stage's auxiliary buffer: vertex functions' z bias float ([`ZBIAS`]'s role), mesh
/// functions' z bias ([`MESH_ZBIAS`]'s role), compute kernels' loop-budget hit table (the
/// slot model's [`UAV_SIZES`] table, of which only the loop-hit words are read in the root
/// model). No stage has two of these roles.
pub const ROOT_AUX: u32 = 30;
/// First sampler index of static samplers that stay sampler slots (`StaticSampler::slot`
/// counts from here; samplers MSL expresses as `constexpr sampler` take none).
pub const ROOT_STATIC_SAMPLER_BASE: u32 = 0;

// ---- slot model ----

/// Vertex buffers `buffer(0..16)`.
pub const VERTEX_BUFFER_BASE: u32 = 0;
pub const VERTEX_BUFFERS: u32 = 16;
/// Constant buffer cb n at `buffer(CBUFFER_BASE + n)`, n < [`CBUFFERS`].
pub const CBUFFER_BASE: u32 = 16;
pub const CBUFFERS: u32 = 14;
/// The texture record (`VMMATE_GPU_RECORDS`): cb13's index, used only when cb13 is not read.
pub const TEXTURE_RECORD: u32 = CBUFFER_BASE + 13;
/// The heap arguments (`VmmHeapArgs`, slot maps' heap ranges): cb13's index too; a stage
/// reading heap ranges binds at most 13 constant buffers and no texture record.
pub const HEAP_ARGS: u32 = 29;
/// Raw / structured UAV u n at `buffer(UAV_BUFFER_BASE + n)` (pixel and compute stages).
pub const UAV_BUFFER_BASE: u32 = 0;
/// Hidden append/consume counter of u n (n < 8) at `buffer(UAV_COUNTER_BASE + n)`.
pub const UAV_COUNTER_BASE: u32 = 8;
/// UAVs u0..u16 (D3D11.0 pixel/compute limit as the slot model binds it).
pub const UAVS: u32 = 16;
/// Byte sizes of the raw / structured UAVs and SRV buffers (one uint per index).
pub const UAV_SIZES: u32 = 30;
/// Typed UAV u n at `texture(UAV_TEXTURE_BASE + n)`.
pub const UAV_TEXTURE_BASE: u32 = 112;
/// Vertex functions' z bias float (vmmate-dxbc `Options::z_bias`).
pub const ZBIAS: u32 = 30;
/// Mesh functions' z bias float (vmmate-dxil); mesh shaders take no UAVs.
pub const MESH_ZBIAS: u32 = 30;
/// Geometry / tessellation emulation: the draw record `VmmGsDraw`.
pub const GS_DRAW: u32 = 30;
/// Stream-output pass: targets `buffer(SO_TARGET_BASE + n)`, n < [`SO_TARGETS`].
pub const SO_TARGET_BASE: u32 = 0;
pub const SO_TARGETS: u32 = 4;
/// Stream-output pass: per-target counters `buffer(SO_COUNTER_BASE + n)`.
pub const SO_COUNTER_BASE: u32 = 4;
/// Stream-output pass: the draw record.
pub const SO_DRAW: u32 = 8;
/// Stream-output pass: the statistics (primitives written / needed).
pub const SO_STATS: u32 = 9;
/// Stream-output pass: the per-target origin record.
pub const SO_ORIGIN: u32 = 10;

/// What kind of Metal index a binding takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    Buffer,
    Texture,
    Sampler,
}

/// Stages as bits of [`Use::stages`].
pub mod stage {
    pub const VERTEX: u8 = 1;
    pub const PIXEL: u8 = 2;
    pub const COMPUTE: u8 = 4;
    pub const MESH: u8 = 8;
    pub const AMPLIFICATION: u8 = 16;
    pub const ALL: u8 = VERTEX | PIXEL | COMPUTE | MESH | AMPLIFICATION;
}

/// One fixed binding: indices `first..first + count` of `space` in the `stages` bits.
/// Uses with the same nonzero `group` are never emitted together (the translators pick one
/// or refuse the shader), so only they may share an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Use {
    pub name: &'static str,
    pub space: Space,
    pub first: u32,
    pub count: u32,
    pub stages: u8,
    pub group: u8,
}

const fn u(name: &'static str, space: Space, first: u32, count: u32, stages: u8, group: u8) -> Use {
    Use {
        name,
        space,
        first,
        count,
        stages,
        group,
    }
}

// the auxiliary buffer is above the vertex buffers, inside the argument table
const _: () =
    assert!(ROOT_VERTEX_BUFFER_BASE + ROOT_VERTEX_BUFFERS <= ROOT_AUX && ROOT_AUX < MAX_BUFFERS);

/// Every index the root model can bind, per stage.
pub const ROOT_USES: &[Use] = &[
    u("root arguments", Space::Buffer, ROOT_ARGS, 1, stage::ALL, 0),
    u("heaps record", Space::Buffer, ROOT_HEAPS, 1, stage::ALL, 0),
    u(
        "vertex buffers",
        Space::Buffer,
        ROOT_VERTEX_BUFFER_BASE,
        ROOT_VERTEX_BUFFERS,
        stage::VERTEX,
        0,
    ),
    u(
        "vertex z bias",
        Space::Buffer,
        ROOT_AUX,
        1,
        stage::VERTEX,
        0,
    ),
    u("mesh z bias", Space::Buffer, ROOT_AUX, 1, stage::MESH, 0),
    u(
        "loop-budget hit table",
        Space::Buffer,
        ROOT_AUX,
        1,
        stage::COMPUTE,
        0,
    ),
    u(
        "static sampler slots",
        Space::Sampler,
        ROOT_STATIC_SAMPLER_BASE,
        MAX_SAMPLERS,
        stage::ALL,
        0,
    ),
];

/// Group tags of [`SLOT_USES`].
mod grp {
    /// cb13, the texture record and the heap arguments share buffer(29).
    pub const CB13: u8 = 1;
    /// u8..u15 raw UAVs and the counters of u0..u7 share buffer(8..16) (refused together).
    pub const COUNTERS: u8 = 2;
    /// t112..t127 and typed UAVs share texture(112..128) (refused together).
    pub const UAV_TEX: u8 = 3;
}

/// Every fixed index of the slot model's vertex, pixel and compute functions.
pub const SLOT_USES: &[Use] = &[
    u(
        "vertex buffers",
        Space::Buffer,
        VERTEX_BUFFER_BASE,
        VERTEX_BUFFERS,
        stage::VERTEX,
        0,
    ),
    u(
        "constant buffers cb0-cb12",
        Space::Buffer,
        CBUFFER_BASE,
        CBUFFERS - 1,
        stage::ALL,
        0,
    ),
    u(
        "cb13",
        Space::Buffer,
        CBUFFER_BASE + 13,
        1,
        stage::ALL,
        grp::CB13,
    ),
    u(
        "texture record",
        Space::Buffer,
        TEXTURE_RECORD,
        1,
        stage::VERTEX | stage::PIXEL,
        grp::CB13,
    ),
    u(
        "heap arguments",
        Space::Buffer,
        HEAP_ARGS,
        1,
        stage::ALL,
        grp::CB13,
    ),
    u(
        "raw UAVs u0-u7",
        Space::Buffer,
        UAV_BUFFER_BASE,
        8,
        stage::PIXEL | stage::COMPUTE,
        0,
    ),
    u(
        "raw UAVs u8-u15",
        Space::Buffer,
        UAV_BUFFER_BASE + 8,
        UAVS - 8,
        stage::PIXEL | stage::COMPUTE,
        grp::COUNTERS,
    ),
    u(
        "UAV counters",
        Space::Buffer,
        UAV_COUNTER_BASE,
        8,
        stage::PIXEL | stage::COMPUTE,
        grp::COUNTERS,
    ),
    u(
        "UAV / SRV buffer sizes",
        Space::Buffer,
        UAV_SIZES,
        1,
        stage::PIXEL | stage::COMPUTE,
        0,
    ),
    u("vertex z bias", Space::Buffer, ZBIAS, 1, stage::VERTEX, 0),
    u("mesh z bias", Space::Buffer, MESH_ZBIAS, 1, stage::MESH, 0),
    u(
        "textures t0-t111",
        Space::Texture,
        0,
        UAV_TEXTURE_BASE,
        stage::ALL,
        0,
    ),
    u(
        "textures t112-t127",
        Space::Texture,
        UAV_TEXTURE_BASE,
        MAX_TEXTURES - UAV_TEXTURE_BASE,
        stage::ALL,
        grp::UAV_TEX,
    ),
    u(
        "typed UAVs",
        Space::Texture,
        UAV_TEXTURE_BASE,
        UAVS,
        stage::PIXEL | stage::COMPUTE,
        grp::UAV_TEX,
    ),
    u("samplers", Space::Sampler, 0, MAX_SAMPLERS, stage::ALL, 0),
];

/// Pairs of uses that bind the same index in one stage and are not in one group.
pub fn collisions(uses: &[Use]) -> Vec<(&'static str, &'static str, u8)> {
    let mut out = Vec::new();
    for (i, a) in uses.iter().enumerate() {
        for b in &uses[i + 1..] {
            let both = a.stages & b.stages;
            let overlap = a.first < b.first.saturating_add(b.count)
                && b.first < a.first.saturating_add(a.count);
            if both != 0 && a.space == b.space && overlap && (a.group == 0 || a.group != b.group) {
                out.push((a.name, b.name, both));
            }
        }
    }
    out
}

/// Uses whose indices pass the Metal 4 argument table's limits.
pub fn out_of_table(uses: &[Use]) -> Vec<&'static str> {
    uses.iter()
        .filter(|u| {
            let max = match u.space {
                Space::Buffer => MAX_BUFFERS,
                Space::Texture => MAX_TEXTURES,
                Space::Sampler => MAX_SAMPLERS,
            };
            u.count == 0 || u.first.saturating_add(u.count) > max
        })
        .map(|u| u.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_model_has_no_collisions_and_fits_mtl4_tables() {
        assert_eq!(collisions(ROOT_USES), vec![]);
        assert_eq!(out_of_table(ROOT_USES), Vec::<&str>::new());
        // no buffer(2) draw info: the vertex buffers start right after the heaps record
        assert_eq!(ROOT_VERTEX_BUFFER_BASE, ROOT_HEAPS + 1);
        assert!(ROOT_USES.iter().all(|u| u.space != Space::Texture));
    }

    #[test]
    fn slot_model_shares_only_inside_groups_and_fits_mtl4_tables() {
        assert_eq!(collisions(SLOT_USES), vec![]);
        assert_eq!(out_of_table(SLOT_USES), Vec::<&str>::new());
        assert_eq!(HEAP_ARGS, TEXTURE_RECORD);
        assert_eq!(TEXTURE_RECORD, CBUFFER_BASE + 13);
        assert_eq!(UAV_COUNTER_BASE, UAV_BUFFER_BASE + 8);
        assert_eq!(UAV_TEXTURE_BASE + UAVS, MAX_TEXTURES);
    }

    #[test]
    fn the_checker_finds_a_collision() {
        let bad = [
            u("a", Space::Buffer, 0, 2, stage::VERTEX, 0),
            u("b", Space::Buffer, 1, 1, stage::VERTEX | stage::PIXEL, 0),
            u("c", Space::Buffer, 1, 1, stage::PIXEL, 0),
            u("d", Space::Texture, 0, 1, stage::VERTEX, 0),
            u("e", Space::Buffer, 30, 2, stage::PIXEL, 0),
        ];
        assert_eq!(
            collisions(&bad),
            vec![("a", "b", stage::VERTEX), ("b", "c", stage::PIXEL)]
        );
        assert_eq!(out_of_table(&bad), vec!["e"]);
    }

    #[test]
    fn stream_output_and_geometry_indices_fit_and_do_not_overlap() {
        let so = [
            u(
                "so targets",
                Space::Buffer,
                SO_TARGET_BASE,
                SO_TARGETS,
                stage::MESH,
                0,
            ),
            u(
                "so counters",
                Space::Buffer,
                SO_COUNTER_BASE,
                SO_TARGETS,
                stage::MESH,
                0,
            ),
            u("so draw", Space::Buffer, SO_DRAW, 1, stage::MESH, 0),
            u("so stats", Space::Buffer, SO_STATS, 1, stage::MESH, 0),
            u("so origin", Space::Buffer, SO_ORIGIN, 1, stage::MESH, 0),
            u("gs draw", Space::Buffer, GS_DRAW, 1, stage::MESH, 0),
        ];
        assert_eq!(collisions(&so), vec![]);
        assert_eq!(out_of_table(&so), Vec::<&str>::new());
    }
}
