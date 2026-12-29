//! Direct3D 12 capability answers from a contract (docs/designs/b3-dx12-ue5.md §3.2.1, §5, §10).
//!
//! Every answer `CheckFeatureSupport` and DXGI give an app is computed here from three inputs:
//! - [`Mode`]: `VMMATE_D3D12_CAPS` (`next`, the default since the all-on build: the contract's
//!   answers, read through [`Mode::parse_or_next`]; `0` or `current`: today's answers; `legacy`:
//!   today's answers kept as the kill switch, eng review A1).
//! - [`Host`]: what the GPU process reported in its hello (protocol 1.22, `vmmate-gpucmd`
//!   `caps`) plus the host RAM the app side reads itself. No hello (an older executor or none):
//!   today's answers, whatever the mode (an older peer runs an older translator, A3).
//! - the contract ([`CONTRACT`]): each cap `next` answers TRUE (or at a tier) names the tests
//!   that prove it, and each cap kept FALSE or low names the translator refusal that blocks it.
//!   The unit tests below fail when a named test is missing (renamed or deleted, C1), when a
//!   blocker refusal is gone from the translator (it runs now: the cap is stale), or when an
//!   answer has no row (drift both ways).
//!
//! Nothing here is keyed on a chip name; chip facts come from the hello (M1-M6, `Host`).

/// Which answers the device gives (`VMMATE_D3D12_CAPS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Today's answers (the kill switch `VMMATE_D3D12_CAPS=0`; the default before the all-on
    /// build, A1).
    Current,
    /// The contract's answers.
    Next,
    /// Today's answers, kept as the kill switch after the default flips.
    Legacy,
}

impl Mode {
    /// `VMMATE_D3D12_CAPS`'s value: `next` or `legacy`; anything else (or unset) is `current`.
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("next") => Mode::Next,
            Some("legacy") => Mode::Legacy,
            _ => Mode::Current,
        }
    }

    /// The switch's mode since the all-on build (docs/release/all-on-switches.md): unset is
    /// `next`, `0` (the kill switch) `current`, any other value as [`Mode::parse`].
    pub fn parse_or_next(v: Option<&str>) -> Mode {
        match v {
            None => Mode::Next,
            Some("0") => Mode::Current,
            v => Mode::parse(v),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Current => "current",
            Mode::Next => "next",
            Mode::Legacy => "legacy",
        }
    }
}

/// The host's memory pressure as the GPU process last saw it
/// (`kern.memorystatus_vm_pressure_level`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pressure {
    #[default]
    Normal,
    Warn,
    Critical,
}

impl Pressure {
    /// The wire value (0 normal, 1 warn, 2 critical; anything else reads as critical).
    pub fn from_wire(v: u32) -> Pressure {
        match v {
            0 => Pressure::Normal,
            1 => Pressure::Warn,
            _ => Pressure::Critical,
        }
    }
}

/// What the app side knows about the GPU and the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Host {
    /// Highest MTLGPUFamilyAppleN (7 = M1, 8 = M2, 9 = M3/M4, 10 = M5); 0 = no hello.
    pub apple_family: u32,
    /// `recommendedMaxWorkingSetSize` in bytes (0: unknown).
    pub working_set: u64,
    /// `maxBufferLength` in bytes (0: unknown).
    pub max_buffer: u64,
    /// Bytes the GPU process's device has allocated (`currentAllocatedSize`, refreshed about
    /// once a second; 0: unknown).
    pub allocated: u64,
    /// Physical memory in bytes (0: unknown).
    pub ram: u64,
    pub pressure: Pressure,
    /// The GPU process's ulong atomic min/max self-test passed (hello flag `ATOMIC64`:
    /// Apple9, or Apple8 + Mac2, and correct values).
    pub atomic64: bool,
    /// The GPU process runs the depth bounds command (hello flag `DEPTH_BOUNDS`: its raster
    /// switch is on and its render encoders have `setDepthTestMinBound:maxBound:`).
    pub depth_bounds: bool,
    /// The GPU process's translator puts ROVs in raster order groups (hello flag
    /// `RASTER_ORDER`).
    pub raster_order: bool,
    /// `VMMATE_D3D12_RASTER=1` on the app side (docs/designs/d3d12-raster.md): the raster
    /// answers below may be raised. Not a host fact, but read with the host's.
    pub raster: bool,
}

impl Host {
    /// Whether a hello arrived (the GPU process told us its family).
    pub fn has_hello(&self) -> bool {
        self.apple_family != 0
    }
}

/// D3D_SHADER_MODEL_6_0 / 6_6 (their raw values).
pub const SM_6_0: u32 = 0x60;
pub const SM_6_6: u32 = 0x66;

/// The answers whose value depends on the mode or the host (everything else
/// `CheckFeatureSupport` answers is fixed and lives in the COM layer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answers {
    pub mode: Mode,
    /// D3D_SHADER_MODEL value; the reply is the lower of this and the app's request.
    pub highest_shader_model: u32,
    /// OPTIONS1.WaveOps (WaveLaneCountMin = Max = 32 either way: SIMD-groups are 32 wide).
    pub wave_ops: bool,
    /// OPTIONS1.Int64ShaderOps.
    pub int64_shader_ops: bool,
    /// OPTIONS.ResourceBindingTier (1, 2 or 3).
    pub resource_binding_tier: u32,
    /// FORMAT_INFO answers each format's plane count (and E_INVALIDARG for an unknown format)
    /// instead of 1 for every format.
    pub format_planes: bool,
    /// DXGI adapter memory from the host (see [`video_memory`]) instead of 2 GiB / 8 GiB.
    pub host_memory: bool,
    /// OPTIONS9.AtomicInt64OnTypedResourceSupported and
    /// OPTIONS11.AtomicInt64OnDescriptorHeapResourceSupported (UInt64 min / max only: the
    /// other 64-bit atomics are refused, contract gaps).
    pub atomic64: bool,
    /// OPTIONS2.DepthBoundsTestSupported.
    pub depth_bounds: bool,
    /// OPTIONS.ROVsSupported.
    pub rovs: bool,
    /// OPTIONS.PSSpecifiedStencilRefSupported.
    pub ps_stencil_ref: bool,
    /// OPTIONS.VPAndRTArrayIndexFromAnyShaderFeedingRasterizerSupportedWithoutGSEmulation.
    pub vp_rt_index: bool,
    /// OPTIONS7.MeshShaderTier (0 = NOT_SUPPORTED, 1 = TIER_1): see [`Answers::with_mesh`].
    pub mesh_shader_tier: u32,
}

/// The first MTLGPUFamilyApple with mesh shaders (Metal 3: Apple7 = M1; hardware-accelerated
/// object and mesh stages from Apple9).
pub const MESH_FAMILY: u32 = 7;

/// The answers for `mode` on `host`. The shader answers need a hello (None or no hello:
/// today's); FORMAT_INFO and the adapter memory do not (they follow the API and the host RAM,
/// not the translator, and DXGI answers before any device, so before any hello, exists).
pub fn answers(mode: Mode, host: Option<&Host>) -> Answers {
    let next = mode == Mode::Next;
    if !(next && host.is_some_and(Host::has_hello)) {
        return Answers {
            mode,
            highest_shader_model: SM_6_0,
            wave_ops: false,
            int64_shader_ops: false,
            resource_binding_tier: 1,
            format_planes: next,
            host_memory: next,
            atomic64: false,
            depth_bounds: false,
            rovs: false,
            ps_stencil_ref: false,
            vp_rt_index: false,
            mesh_shader_tier: 0,
        };
    }
    let raster = host.is_some_and(|h| h.raster);
    Answers {
        mode,
        highest_shader_model: SM_6_6,
        wave_ops: true,
        int64_shader_ops: true,
        // tier 3 is blocked by the slot model (CONTRACT row "ResourceBindingTier 3"); tier 2
        // still meets UE's SM6 path when its log shows bindless optional (A2)
        resource_binding_tier: 2,
        format_planes: true,
        host_memory: true,
        // the one chip-dependent answer: from the GPU process's self-test (M1: FALSE, so UE
        // takes its non-Nanite meshes)
        atomic64: host.is_some_and(|h| h.atomic64),
        // the raster answers (VMMATE_D3D12_RASTER=1): the one the translators always ran, and
        // the three the GPU process says it runs (RASTER_ORDER: its raster switch is on, so
        // ROVs are ordered and viewports past the first are kept)
        depth_bounds: raster && host.is_some_and(|h| h.depth_bounds),
        rovs: raster && host.is_some_and(|h| h.raster_order),
        ps_stencil_ref: raster,
        vp_rt_index: raster && host.is_some_and(|h| h.raster_order),
        mesh_shader_tier: 0,
    }
}

impl Answers {
    /// Mesh shaders (D3D12 mesh shader tier 1) behind their own switch, `VMMATE_D3D12_MESH=1`
    /// (`switch`): only in `next` mode, with a hello from an Apple7+ GPU (every Mac with
    /// Metal 3 on our macOS floor; M1 is the baseline, Apple9+ accelerates the stages).
    pub fn with_mesh(mut self, switch: bool, host: Option<&Host>) -> Answers {
        let gpu = host.is_some_and(|h| h.has_hello() && h.apple_family >= MESH_FAMILY);
        self.mesh_shader_tier = u32::from(switch && self.mode == Mode::Next && gpu);
        self
    }
}

/// A test that proves a cap: `<crate dir under crates/>/<file>::<fn>`.
pub type TestRef = &'static str;

/// One contract row.
#[derive(Debug)]
pub struct Row {
    /// The D3D12 field (and tier) this row is about.
    pub cap: &'static str,
    /// What `next` answers for it (on any hello).
    pub claimed: fn(&Answers) -> bool,
    /// Tests that must exist for a claimed cap (at least one).
    pub tests: &'static [TestRef],
    /// Translator refusal texts (vmmate-dxil string literals) that keep an unclaimed cap
    /// unclaimed: when one is gone the translator runs the feature and the row is stale.
    pub blockers: &'static [&'static str],
    /// DXIL opcode constants (vmmate-dxil `ops::NAME`) the cap needs lowered.
    pub ops: &'static [&'static str],
    /// Known holes under a claimed cap: translator refusal texts still present (each one a
    /// black draw where an app uses it). Listed so the census ranks them and the test fails
    /// once one is fixed (remove it here then).
    pub gaps: &'static [&'static str],
    pub why: &'static str,
}

/// The SM 6.0-6.6 opcodes an app may use once HighestShaderModel says 6.6, except the ones
/// behind caps answered FALSE (ray tracing, sampler feedback, mesh/amplification, view ID):
/// every one must be lowered by the translator (its `ops::` constant appears in msl/).
pub const SM66_OPS: &[&str] = &[
    // 6.0
    "WAVE_IS_FIRST_LANE",
    "WAVE_GET_LANE_INDEX",
    "WAVE_GET_LANE_COUNT",
    "WAVE_ANY_TRUE",
    "WAVE_ALL_TRUE",
    "WAVE_ACTIVE_ALL_EQUAL",
    "WAVE_ACTIVE_BALLOT",
    "WAVE_READ_LANE_AT",
    "WAVE_READ_LANE_FIRST",
    "WAVE_ACTIVE_OP",
    "WAVE_ACTIVE_BIT",
    "WAVE_PREFIX_OP",
    "QUAD_READ_LANE_AT",
    "QUAD_OP",
    "WAVE_ALL_BIT_COUNT",
    "WAVE_PREFIX_BIT_COUNT",
    "TEXTURE2_DMS_GET_SAMPLE_POSITION",
    "RENDER_TARGET_GET_SAMPLE_POSITION",
    // (6.1 GetAttributeAtVertex: behind OPTIONS3.BarycentricsSupported, answered FALSE)
    // 6.4
    "DOT2_ADD_HALF",
    "DOT4_ADD_I8_PACKED",
    "DOT4_ADD_U8_PACKED",
    // 6.5
    "WAVE_MATCH",
    "WAVE_MULTI_PREFIX_OP",
    "WAVE_MULTI_PREFIX_BIT_COUNT",
    // 6.6
    "CREATE_HANDLE_FROM_HEAP",
    "ANNOTATE_HANDLE",
    "UNPACK4X8",
    "PACK4X8",
    "IS_HELPER_LANE",
];

/// The contract: every cap `next` raises, and the ones it deliberately keeps low.
pub const CONTRACT: &[Row] = &[
    Row {
        cap: "SHADER_MODEL.HighestShaderModel 6.6",
        claimed: |a| a.highest_shader_model >= SM_6_6,
        tests: &[
            "vmmate-gpu/tests/bindless.rs::sm66_resource_descriptor_heap_indexes_records",
            "vmmate-dxil/tests/bindless.rs::sm66_dynamic_resources_read_the_stage_heaps",
            "vmmate-metal/tests/dxil_compute.rs::sm66_pack_unpack_and_wave_match",
        ],
        blockers: &[],
        ops: SM66_OPS,
        gaps: &[
            // SM 6.6 compute-shader derivatives (Sample / ddx in CS on 2x2 or linear quads)
            "implicit-derivative sampling outside pixel shaders",
            // SM 6.6 64-bit atomics beyond UInt64 min / max (Metal has only those)
            "64-bit atomic add",
            "64-bit atomic and/or/xor",
            "64-bit atomic exchange",
            "64-bit atomic compare-exchange",
            "64-bit signed atomic min/max",
            "64-bit atomic with a used result",
            // [WaveSize(N)] with N != 32 (Apple SIMD groups are 32 lanes): refused, not run
            "WaveSize other than 32",
        ],
        why: "UE5 picks its SM6 platform from it; SM 6.6 dynamic resources run on heap records",
    },
    Row {
        cap: "OPTIONS1.WaveOps",
        claimed: |a| a.wave_ops,
        tests: &[
            "vmmate-metal/tests/dxil_compute.rs::simd_group_wave_operations",
            "vmmate-gpu/tests/dxil_wave64.rs::wave_sum_min_max_prefix_of_64_bit_values",
            "vmmate-metal/tests/dxil_compute.rs::sm66_pack_unpack_and_wave_match",
        ],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "SIMD-groups are 32 wide on every Apple GPU; helper lanes contribute identities",
    },
    Row {
        cap: "OPTIONS1.Int64ShaderOps",
        claimed: |a| a.int64_shader_ops,
        tests: &[
            "vmmate-metal/tests/dxil_compute.rs::sixty_four_bit_integers",
            "vmmate-gpu/tests/dxil_wave64.rs::wave_sum_min_max_prefix_of_64_bit_values",
        ],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "i64 is Metal long/ulong (64-bit atomics are a separate cap, OPTIONS9/11)",
    },
    Row {
        cap: "OPTIONS.ResourceBindingTier 2",
        claimed: |a| a.resource_binding_tier >= 2,
        tests: &[
            "vmmate-gpu/tests/bindless.rs::sm66_resource_descriptor_heap_indexes_records",
            "vmmate-dxil/tests/bindless.rs::sm66_heap_writes_are_classified_per_handle",
        ],
        blockers: &[],
        ops: &[],
        // tiers 1 (FL 11_1+) and 2 promise 64 UAVs; the slot model binds 16 (u0-u15). DXIL
        // shaders past it bind through the register map (layout::uav_remap, dxil.md section 10:
        // slots 0-31, table overflow as heap ranges); DXBC and more than 16 raw root UAVs do not
        gaps: &["UAV register >= 16 in the slot model"],
        why: "SRV and sampler tables index the heap records (bounded by the heap, not by slots)",
    },
    Row {
        cap: "OPTIONS.ResourceBindingTier 3",
        claimed: |a| a.resource_binding_tier >= 3,
        tests: &[],
        blockers: &[
            "UAVs outside pixel and compute shaders",
            "UAV register >= 16 in the slot model",
            "constant buffer register >= 14",
        ],
        ops: &[],
        gaps: &[],
        why: "tier 3 also means UAVs in every stage and CBV/UAV tables past the slot limits (A2)",
    },
    Row {
        cap: "FORMAT_INFO.PlaneCount",
        claimed: |a| a.format_planes,
        tests: &["vmmate-d3d12/src/caps.rs::plane_counts_match_windows"],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "our subresource math (list.rs plane_count) already counts depth-stencil and NV12 as 2",
    },
    Row {
        cap: "DXGI_ADAPTER_DESC.DedicatedVideoMemory from the host",
        claimed: |a| a.host_memory,
        tests: &[
            "vmmate-d3d12/src/caps.rs::video_memory_follows_the_host",
            "vmmate-d3d12/src/caps.rs::budget_shrinks_under_pressure",
        ],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "UE sizes its texture pool from it; 2 GiB fails titles' VRAM minimums (gap 3)",
    },
    Row {
        cap: "OPTIONS9.AtomicInt64OnTypedResourceSupported / OPTIONS11 heap",
        claimed: |a| a.atomic64,
        tests: &[
            "vmmate-metal/tests/dxil_compute.rs::atomic64_min_max",
            "vmmate-dxil/tests/slots.rs::atomic64_refusals_name_their_class",
            "vmmate-gpu/src/selftest.rs::family_gate_follows_the_metal_feature_table",
        ],
        blockers: &[],
        ops: &[],
        gaps: &[
            "64-bit atomic add",
            "64-bit atomic and/or/xor",
            "64-bit atomic exchange",
            "64-bit atomic compare-exchange",
            "64-bit signed atomic min/max",
            "64-bit atomic with a used result",
            "64-bit atomics on a slot-model typed buffer",
        ],
        why: "UE5 Nanite / VSM use InterlockedMax on uint64 (results unused); the GPU process's \
              self-test gates it (Apple9, or Apple8 + Mac2; M1 answers FALSE)",
    },
    Row {
        cap: "OPTIONS7.MeshShaderTier 1",
        claimed: |a| a.mesh_shader_tier >= 1,
        tests: &[
            "vmmate-dxil/tests/mesh.rs::payload_sizes_are_reported_and_linked",
            "vmmate-d3d12/src/mesh.rs::dgs_meshlet_shaders_link",
            "vmmate-gpucmd/tests/mesh.rs::dispatch_mesh_round_trips",
            "vmmate-d3d/src/com/d3d12/tests.rs::mesh_pipeline_and_dispatch_mesh",
            "vmmate-gpu/tests/mesh12.rs::dgs_meshlet_render_draws",
        ],
        blockers: &[],
        ops: &[
            "SET_MESH_OUTPUT_COUNTS",
            "EMIT_INDICES",
            "GET_MESH_PAYLOAD",
            "STORE_VERTEX_OUTPUT",
            "STORE_PRIMITIVE_OUTPUT",
            "DISPATCH_MESH",
        ],
        gaps: &["dynamically indexed mesh outputs"],
        why: "DGS mesh samples, Alan Wake 2 (requires it), UE5 Nanite's hardware-raster option; \
              Metal 3 object/mesh pipelines on Apple7+ (VMMATE_D3D12_MESH=1, docs/designs/d3d12-mesh.md); \
              executor limits: mesh outputs past 32 KiB of threadgroup memory fail the build, \
              Metal draws nothing past 1024 object-set groups, direct grids past 2^21 are dropped",
    },
    Row {
        cap: "OPTIONS9.AtomicInt64OnGroupSharedSupported",
        claimed: |_| false,
        tests: &[],
        blockers: &["64-bit groupshared atomics"],
        ops: &[],
        gaps: &[],
        why: "Metal has no threadgroup ulong atomics (probed 2026-11-03)",
    },
    Row {
        cap: "OPTIONS3.ViewInstancingTier",
        claimed: |_| false,
        tests: &[],
        blockers: &["SV_ViewID"],
        ops: &[],
        gaps: &[],
        why: "no view instancing",
    },
    Row {
        cap: "doubles (OPTIONS.DoublePrecisionFloatShaderOps)",
        claimed: |_| false,
        tests: &[],
        blockers: &["double precision (Metal has no doubles)"],
        ops: &[],
        gaps: &[],
        why: "Metal has no fp64; emulation only if a corpus needs it",
    },
    Row {
        cap: "OPTIONS2.DepthBoundsTestSupported",
        claimed: |a| a.depth_bounds,
        tests: &[
            "vmmate-d3d12/src/raster.rs::inverted_bounds_fail_every_pixel",
            "vmmate-d3d12/src/raster.rs::every_wire_value_is_valid_for_metal",
            "vmmate-gpucmd/tests/depth_bounds.rs::depth_bounds_decoder_refuses_what_metal_would_reject",
            "vmmate-gpu/tests/depth_bounds.rs::depth_bounds_discard_by_stored_depth",
        ],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "Metal setDepthTestMinBound:maxBound: (macOS 26+, every Apple GPU; hello flag \
              DEPTH_BOUNDS); an inverted range drops the draws (Metal has no failing range)",
    },
    Row {
        cap: "OPTIONS.ROVsSupported",
        claimed: |a| a.rovs,
        tests: &["vmmate-dxil/tests/raster.rs::rovs_join_raster_order_group_zero"],
        blockers: &[],
        ops: &[],
        // ordered as function arguments only: heap-record and array ROVs run unordered with
        // a log line (argument-buffer members and arrays not proven on Metal)
        gaps: &[
            "rasterizer-ordered views through descriptor heap records",
            "rasterizer-ordered view arrays",
        ],
        why: "raster order groups on every Apple GPU (A11+); one group per shader, as D3D12 \
              orders all ROVs of a pixel together (hello flag RASTER_ORDER)",
    },
    Row {
        cap: "OPTIONS.PSSpecifiedStencilRefSupported",
        claimed: |a| a.ps_stencil_ref,
        tests: &["vmmate-dxil/tests/raster.rs::pixel_shader_writes_the_stencil_reference"],
        blockers: &[],
        ops: &[],
        gaps: &[],
        why: "SV_StencilRef is a Metal [[stencil]] fragment output (every Apple GPU)",
    },
    Row {
        cap: "OPTIONS.VPAndRTArrayIndexFromAnyShaderFeedingRasterizer",
        claimed: |a| a.vp_rt_index,
        tests: &[
            "vmmate-dxil/tests/raster.rs::vertex_shader_writes_layer_and_viewport",
            "vmmate-gpu/tests/layers.rs::layered_rendering_follows_sv_render_target_array_index",
            "vmmate-gpu/tests/layers.rs::viewport_array_index_picks_from_the_viewport_array",
        ],
        blockers: &[],
        ops: &[],
        // (Metal takes no empty scissor rect: an empty one past the first keeps one pixel,
        // docs/designs/d3d12-raster.md)
        gaps: &[],
        why: "vertex functions write [[render_target_array_index]] and [[viewport_array_index]] \
              on every Apple GPU: UE's single-pass VSM and cube shadows (domain shaders writing \
              them are untested)",
    },
];

impl Answers {
    /// Every answer that differs from today's, by contract row name: each must have a row.
    pub fn raised(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.highest_shader_model > SM_6_0 {
            v.push("SHADER_MODEL.HighestShaderModel 6.6");
        }
        if self.wave_ops {
            v.push("OPTIONS1.WaveOps");
        }
        if self.int64_shader_ops {
            v.push("OPTIONS1.Int64ShaderOps");
        }
        if self.resource_binding_tier >= 2 {
            v.push("OPTIONS.ResourceBindingTier 2");
        }
        if self.resource_binding_tier >= 3 {
            v.push("OPTIONS.ResourceBindingTier 3");
        }
        if self.format_planes {
            v.push("FORMAT_INFO.PlaneCount");
        }
        if self.host_memory {
            v.push("DXGI_ADAPTER_DESC.DedicatedVideoMemory from the host");
        }
        if self.atomic64 {
            v.push("OPTIONS9.AtomicInt64OnTypedResourceSupported / OPTIONS11 heap");
        }
        if self.depth_bounds {
            v.push("OPTIONS2.DepthBoundsTestSupported");
        }
        if self.rovs {
            v.push("OPTIONS.ROVsSupported");
        }
        if self.ps_stencil_ref {
            v.push("OPTIONS.PSSpecifiedStencilRefSupported");
        }
        if self.vp_rt_index {
            v.push("OPTIONS.VPAndRTArrayIndexFromAnyShaderFeedingRasterizer");
        }
        if self.mesh_shader_tier >= 1 {
            v.push("OPTIONS7.MeshShaderTier 1");
        }
        v
    }
}

/// DXGI_ADAPTER_DESC.DeviceId. Today's answer is 0x0001; `next` answers the id the rest of the
/// prefix sees for this GPU (win32u's display devices and D3DKMT, from the controller's
/// `VMMATE_GPU` line `vendor:device:uuid:memory:name`, MoltenVK's scheme, VMMate
/// `gpuid.rs`), so an engine matching the DXGI adapter to the display device or the registry
/// finds one GPU. No line, or a line that is not Apple's: 0x0001.
pub fn device_id(mode: Mode, gpu_line: Option<&str>) -> u32 {
    const TODAY: u32 = 0x0001;
    if mode != Mode::Next {
        return TODAY;
    }
    let Some(line) = gpu_line else { return TODAY };
    let mut it = line.split(':');
    let vendor = it.next().and_then(|v| u32::from_str_radix(v, 16).ok());
    let device = it.next().and_then(|v| u32::from_str_radix(v, 16).ok());
    match (vendor, device) {
        (Some(0x106b), Some(d)) if d != 0 => d,
        _ => TODAY,
    }
}

/// D3D12_FEATURE_FORMAT_INFO's PlaneCount for a raw DXGI_FORMAT, as the Windows runtime's
/// format table answers it; None for DXGI_FORMAT_UNKNOWN and values that name no format
/// (Windows: E_INVALIDARG, eng review C3).
pub fn plane_count(format: u32) -> Option<u32> {
    match format {
        // R32G8X24_TYPELESS, D32_FLOAT_S8X24_UINT, R32_FLOAT_X8X24_TYPELESS,
        // X32_TYPELESS_G8X24_UINT, R24G8_TYPELESS, D24_UNORM_S8_UINT, R24_UNORM_X8_TYPELESS,
        // X24_TYPELESS_G8_UINT: depth and stencil planes
        19..=22 | 44..=47 => Some(2),
        // NV12, P010, P016, 420_OPAQUE, NV11, P208
        103..=106 | 110 | 130 => Some(2),
        // V208, V408
        131 | 132 => Some(3),
        1..=115 | 189..=191 => Some(1),
        _ => None,
    }
}

const GIB: u64 = 1 << 30;

/// Today's adapter memory: (dedicated, shared).
pub const LEGACY_VIDEO_MEMORY: (u64, u64) = (2 * GIB, 8 * GIB);

/// DXGI's (DedicatedVideoMemory, SharedSystemMemory) for `answers` on `host`.
///
/// Unified memory has no dedicated pool; engines read either field (UE: dedicated for its
/// pool, many launchers: a dedicated minimum). Dedicated is what Metal recommends keeping
/// resident × 0.75, capped at RAM − 4 GiB so the Mac keeps room for the OS and the app's CPU
/// side (8 GB Macs, eng review P2); shared is the rest of RAM. Without a working set from the
/// hello it is estimated as RAM × 0.75 × 0.75 (macOS recommends about 3/4 of RAM on every
/// Apple Silicon Mac we know of).
pub fn video_memory(answers: &Answers, host: &Host) -> (u64, u64) {
    if !answers.host_memory || host.ram == 0 {
        return LEGACY_VIDEO_MEMORY;
    }
    let ws = if host.working_set != 0 {
        host.working_set.min(host.ram)
    } else {
        host.ram / 4 * 3
    };
    let dedicated = (ws / 4 * 3)
        .min(host.ram.saturating_sub(4 * GIB))
        .max(GIB / 2);
    // round down to MiB: engines print and compare it
    let dedicated = dedicated & !((1 << 20) - 1);
    (dedicated, host.ram.saturating_sub(dedicated))
}

/// QueryVideoMemoryInfo's budget for a segment of `size` bytes: shrunk to a half under warn
/// and a quarter under critical memory pressure (P2), so a streaming engine gives memory back
/// instead of the Mac swapping.
pub fn budget(size: u64, pressure: Pressure) -> u64 {
    match pressure {
        Pressure::Normal => size,
        Pressure::Warn => size / 2,
        Pressure::Critical => size / 4,
    }
}

/// Registrations [BudgetEvents] keeps at most (an app that registers without unregistering
/// cannot grow it without bound).
pub const MAX_BUDGET_EVENTS: usize = 1024;

/// IDXGIAdapter3::RegisterVideoMemoryBudgetChangeNotificationEvent's bookkeeping (G24), shared by
/// the COM path and the WoW64 native front: the registered events by cookie and the pressure the
/// [budget] was last computed from. An event is whatever the caller signals (a duplicated HANDLE,
/// a guest handle).
#[derive(Debug, Default)]
pub struct BudgetEvents {
    events: Vec<(u32, u64)>,
    last_cookie: u32,
    last: Option<Pressure>,
}

impl BudgetEvents {
    pub const fn new() -> BudgetEvents {
        BudgetEvents {
            events: Vec::new(),
            last_cookie: 0,
            last: None,
        }
    }

    /// Registers event: its cookie (never 0, never one still registered), or None past
    /// [MAX_BUDGET_EVENTS].
    pub fn register(&mut self, event: u64) -> Option<u32> {
        if self.events.len() >= MAX_BUDGET_EVENTS {
            return None;
        }
        loop {
            self.last_cookie = self.last_cookie.wrapping_add(1).max(1);
            if !self.events.iter().any(|&(c, _)| c == self.last_cookie) {
                break;
            }
        }
        self.events.push((self.last_cookie, event));
        Some(self.last_cookie)
    }

    /// Removes cookie's registration: its event, None for an unknown cookie.
    pub fn unregister(&mut self, cookie: u32) -> Option<u64> {
        let i = self.events.iter().position(|&(c, _)| c == cookie)?;
        Some(self.events.remove(i).1)
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Whether event is registered (under any cookie).
    pub fn contains(&self, event: u64) -> bool {
        self.events.iter().any(|&(_, e)| e == event)
    }

    /// Takes a pressure reading: the events to signal, every registered one when the budget
    /// moved since the last reading (a pressure change), none otherwise. The first reading only
    /// sets the baseline: a caller's QueryVideoMemoryInfo already answered from it.
    pub fn observe(&mut self, pressure: Pressure) -> Vec<u64> {
        let moved = self.last.is_some_and(|l| l != pressure);
        self.last = Some(pressure);
        if !moved {
            return Vec::new();
        }
        self.events.iter().map(|&(_, e)| e).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m2() -> Host {
        Host {
            apple_family: 8,
            working_set: 11_453_251_584, // a 16 GB M2 (measured: 10.67 GiB)
            max_buffer: 9 << 30,
            allocated: 0,
            ram: 16 * GIB,
            pressure: Pressure::Normal,
            atomic64: true,
            depth_bounds: false,
            raster_order: false,
            raster: false,
        }
    }

    fn crates_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    fn read(rel: &str) -> String {
        std::fs::read_to_string(crates_dir().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    /// Every DXIL source of the translator, concatenated (blocker and opcode scans).
    fn translator_sources() -> String {
        let mut s = String::new();
        for d in ["vmmate-dxil/src", "vmmate-dxil/src/msl"] {
            let mut files: Vec<_> = std::fs::read_dir(crates_dir().join(d))
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "rs"))
                .collect();
            files.sort();
            for f in files {
                s.push_str(&std::fs::read_to_string(f).unwrap());
            }
        }
        s
    }

    fn msl_sources() -> String {
        let mut s = String::new();
        for e in std::fs::read_dir(crates_dir().join("vmmate-dxil/src/msl"))
            .unwrap()
            .flatten()
        {
            s.push_str(&std::fs::read_to_string(e.path()).unwrap());
        }
        s
    }

    #[test]
    fn device_id_follows_the_prefix_gpu_line_under_next() {
        let line = "106b:1b000208:0000106b1b0002080000000000000005:25769803776:Apple M2";
        assert_eq!(device_id(Mode::Current, Some(line)), 1);
        assert_eq!(device_id(Mode::Legacy, Some(line)), 1);
        assert_eq!(device_id(Mode::Next, Some(line)), 0x1b00_0208);
        assert_eq!(device_id(Mode::Next, None), 1);
        assert_eq!(
            device_id(Mode::Next, Some("10de:2204:x:1:n")),
            1,
            "not Apple"
        );
        assert_eq!(device_id(Mode::Next, Some("106b:0:x")), 1);
        assert_eq!(device_id(Mode::Next, Some("garbage")), 1);
    }

    /// The raster answers need `next`, a hello and the app-side switch; depth bounds and ROVs
    /// also need the GPU process to say it runs them. The same on M1 to M6.
    #[test]
    fn raster_answers_need_the_switch_and_the_hello_flags() {
        let on = Host {
            raster: true,
            depth_bounds: true,
            raster_order: true,
            ..m2()
        };
        for mode in [Mode::Current, Mode::Legacy] {
            assert!(answers(mode, Some(&on)).raised().is_empty(), "{mode:?}");
        }
        let none = |a: &Answers| !a.depth_bounds && !a.rovs && !a.ps_stencil_ref && !a.vp_rt_index;
        assert!(
            none(&answers(Mode::Next, Some(&m2()))),
            "switch off: today's"
        );
        assert!(
            none(&answers(
                Mode::Next,
                Some(&Host {
                    apple_family: 0,
                    ..on
                })
            )),
            "no hello"
        );
        let a = answers(Mode::Next, Some(&on));
        assert!(
            a.depth_bounds && a.rovs && a.ps_stencil_ref && a.vp_rt_index,
            "{a:?}"
        );
        // an older GPU process (no flags): only what the translators always ran
        let old = answers(
            Mode::Next,
            Some(&Host {
                depth_bounds: false,
                raster_order: false,
                ..on
            }),
        );
        assert!(!old.depth_bounds && !old.rovs && old.ps_stencil_ref && !old.vp_rt_index);
        for f in 7..=12 {
            let h = Host {
                apple_family: f,
                ..on
            };
            assert_eq!(answers(Mode::Next, Some(&h)), a, "Apple{f}");
        }
    }

    #[test]
    fn mode_parses_with_current_the_default() {
        assert_eq!(Mode::parse(None), Mode::Current);
        assert_eq!(Mode::parse(Some("")), Mode::Current);
        assert_eq!(Mode::parse(Some("next")), Mode::Next);
        assert_eq!(Mode::parse(Some(" next ")), Mode::Next);
        assert_eq!(Mode::parse(Some("legacy")), Mode::Legacy);
        assert_eq!(Mode::parse(Some("NEXT")), Mode::Current);
    }

    #[test]
    fn all_on_build_defaults_to_next_with_zero_the_kill_switch() {
        assert_eq!(Mode::parse_or_next(None), Mode::Next);
        assert_eq!(Mode::parse_or_next(Some("0")), Mode::Current);
        assert_eq!(Mode::parse_or_next(Some("next")), Mode::Next);
        assert_eq!(Mode::parse_or_next(Some("legacy")), Mode::Legacy);
        assert_eq!(Mode::parse_or_next(Some("")), Mode::Current);
    }

    /// The default and the kill switch keep today's answers; `next` without a hello keeps
    /// today's shader answers (an older GPU process runs an older translator, A3).
    #[test]
    fn only_next_with_a_hello_raises_anything() {
        let today = answers(Mode::Current, Some(&m2()));
        assert!(today.raised().is_empty(), "{today:?}");
        assert!(answers(Mode::Legacy, Some(&m2())).raised().is_empty());
        // without a hello only the API / host answers are raised
        let api = [
            "FORMAT_INFO.PlaneCount",
            "DXGI_ADAPTER_DESC.DedicatedVideoMemory from the host",
        ];
        assert_eq!(answers(Mode::Next, None).raised(), api);
        assert_eq!(answers(Mode::Next, Some(&Host::default())).raised(), api);
        let next = answers(Mode::Next, Some(&m2()));
        assert_eq!(next.highest_shader_model, SM_6_6);
        assert!(next.wave_ops && next.int64_shader_ops);
        assert_eq!(next.resource_binding_tier, 2);
    }

    /// Answers are the same on every chip family (M1 is the baseline) except 64-bit atomics,
    /// which follow the GPU process's self-test (its flag), never the family number.
    #[test]
    fn next_is_the_same_from_m1_to_m6() {
        let base = answers(
            Mode::Next,
            Some(&Host {
                apple_family: 7,
                ..m2()
            }),
        );
        let m1 = answers(
            Mode::Next,
            Some(&Host {
                apple_family: 7,
                atomic64: false,
                ..m2()
            }),
        );
        assert!(!m1.atomic64 && base.atomic64);
        assert_eq!(
            Answers {
                atomic64: true,
                ..m1
            },
            base
        );
        assert!(
            !answers(Mode::Current, Some(&m2())).atomic64,
            "current stays FALSE"
        );
        for f in 8..=12 {
            let a = answers(
                Mode::Next,
                Some(&Host {
                    apple_family: f,
                    ..m2()
                }),
            );
            assert_eq!(a, base, "Apple{f}");
        }
    }

    /// C1 + drift: each raised answer has a row, each claimed row names tests that exist, each
    /// unclaimed row's blockers are still refusals in the translator, and each opcode a
    /// claimed row needs is lowered.
    #[test]
    fn contract_rows_match_the_code() {
        // every switch and hello flag on: each answer `next` can raise is checked
        let all = Host {
            raster: true,
            depth_bounds: true,
            raster_order: true,
            ..m2()
        };
        let next = answers(Mode::Next, Some(&all)).with_mesh(true, Some(&all));
        for r in next.raised() {
            let row = CONTRACT.iter().find(|x| x.cap == r);
            let row = row.unwrap_or_else(|| panic!("raised answer {r} has no contract row"));
            assert!(
                (row.claimed)(&next),
                "{r}: raised but the row does not claim it"
            );
        }
        let dxil = translator_sources();
        let msl = msl_sources();
        let ops = read("vmmate-dxil/src/ops.rs");
        let mut problems = Vec::new();
        for row in CONTRACT {
            if (row.claimed)(&next) {
                if !next.raised().contains(&row.cap) {
                    problems.push(format!("{}: claimed but not raised by answers()", row.cap));
                }
                if row.tests.is_empty() {
                    problems.push(format!("{}: claimed without a test", row.cap));
                }
                for t in row.tests {
                    let (file, name) = t.split_once("::").expect("file::fn");
                    let body = read(file);
                    if !body.contains(&format!("fn {name}(")) {
                        problems.push(format!("{}: test {t} is missing", row.cap));
                    }
                }
                for g in row.gaps {
                    if !dxil.contains(&format!("\"{g}\"")) {
                        problems.push(format!(
                            "{}: gap \"{g}\" is fixed: drop it from gaps",
                            row.cap
                        ));
                    }
                }
                for op in row.ops {
                    if !ops.contains(&format!("pub const {op}: u32")) {
                        problems.push(format!("{}: {op} is not a DXIL opcode constant", row.cap));
                    } else if !msl.contains(&format!("ops::{op}")) {
                        problems.push(format!("{}: opcode {op} is not lowered", row.cap));
                    }
                }
            } else {
                for b in row.blockers {
                    if !dxil.contains(&format!("\"{b}\"")) {
                        problems.push(format!(
                            "{}: blocker \"{b}\" is gone from the translator: raise the cap \
                             (with a test) or name what still blocks it",
                            row.cap
                        ));
                    }
                }
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    /// Windows' format table (C3): fails with today's answer (1 for every format).
    #[test]
    fn plane_counts_match_windows() {
        assert_eq!(plane_count(45), Some(2)); // D24_UNORM_S8_UINT
        assert_eq!(plane_count(20), Some(2)); // D32_FLOAT_S8X24_UINT
        assert_eq!(plane_count(44), Some(2)); // R24G8_TYPELESS
        assert_eq!(plane_count(103), Some(2)); // NV12
        assert_eq!(plane_count(104), Some(2)); // P010
        assert_eq!(plane_count(131), Some(3)); // V208
        assert_eq!(plane_count(61), Some(1)); // R8_UNORM
        assert_eq!(plane_count(40), Some(1)); // D32_FLOAT
        assert_eq!(plane_count(28), Some(1)); // R8G8B8A8_UNORM
        assert_eq!(plane_count(191), Some(1)); // A4B4G4R4_UNORM
        assert_eq!(plane_count(0), None); // UNKNOWN
        assert_eq!(plane_count(120), None);
        assert_eq!(plane_count(0xffff_ffff), None);
    }

    /// Gap 3 (T2): more than 2 GiB on a host with more, never more than RAM - 4 GiB, and
    /// today's numbers in every other mode.
    #[test]
    fn video_memory_follows_the_host() {
        let next = answers(Mode::Next, Some(&m2()));
        let (d, s) = video_memory(&next, &m2());
        assert!(d > 2 * GIB, "{d}");
        assert!(d <= 12 * GIB && d + s == 16 * GIB, "{d} {s}");
        assert_eq!(d % (1 << 20), 0);
        // 8 GB Mac: RAM - 4 GiB wins over the working set
        let small = Host {
            working_set: 5_726_623_744,
            ram: 8 * GIB,
            ..m2()
        };
        let (d8, _) = video_memory(&next, &small);
        assert!(d8 <= 4 * GIB && d8 > 2 * GIB, "{d8}");
        // no working set in the hello: estimated from RAM
        let est = Host {
            working_set: 0,
            ..m2()
        };
        let (de, _) = video_memory(&next, &est);
        assert_eq!(de, 9 * GIB);
        // 96 GB M2 Max class: scales
        let big = Host {
            working_set: 77 * GIB,
            ram: 96 * GIB,
            ..m2()
        };
        assert!(video_memory(&next, &big).0 > 50 * GIB);
        // unknown RAM or not next: today's
        let cur = answers(Mode::Current, Some(&m2()));
        assert_eq!(video_memory(&cur, &m2()), LEGACY_VIDEO_MEMORY);
        assert_eq!(
            video_memory(&next, &Host { ram: 0, ..m2() }),
            LEGACY_VIDEO_MEMORY
        );
    }

    #[test]
    fn budget_shrinks_under_pressure() {
        assert_eq!(budget(8 * GIB, Pressure::Normal), 8 * GIB);
        assert_eq!(budget(8 * GIB, Pressure::Warn), 4 * GIB);
        assert_eq!(budget(8 * GIB, Pressure::Critical), 2 * GIB);
        assert_eq!(Pressure::from_wire(0), Pressure::Normal);
        assert_eq!(Pressure::from_wire(1), Pressure::Warn);
        assert_eq!(Pressure::from_wire(2), Pressure::Critical);
        assert_eq!(Pressure::from_wire(77), Pressure::Critical);
    }

    /// The budget QueryVideoMemoryInfo answers for each fake pressure reading, and the events a
    /// reading signals: none for the baseline or an unchanged pressure, every registered one
    /// when the budget moves (both ways).
    #[test]
    fn budget_events_signal_when_the_budget_moves() {
        let mut ev = BudgetEvents::new();
        let a = ev.register(0x40).unwrap();
        let b = ev.register(0x44).unwrap();
        assert!(a != 0 && b != 0 && a != b);
        let size = 8 * GIB;
        let mut seen = Vec::new();
        for (wire, signals) in [
            (0, false),
            (0, false),
            (1, true),
            (1, false),
            (2, true),
            (0, true),
        ] {
            let p = Pressure::from_wire(wire);
            seen.push(budget(size, p));
            let got = ev.observe(p);
            assert_eq!(
                got,
                if signals { vec![0x40, 0x44] } else { vec![] },
                "{wire}"
            );
        }
        assert_eq!(seen, [8 * GIB, 8 * GIB, 4 * GIB, 4 * GIB, 2 * GIB, 8 * GIB]);
        // two wire values that read as one pressure: the budget did not move
        ev.observe(Pressure::from_wire(2));
        assert!(ev.observe(Pressure::from_wire(9)).is_empty());
    }

    #[test]
    fn budget_events_register_and_unregister() {
        let mut ev = BudgetEvents::new();
        assert!(ev.is_empty());
        let a = ev.register(1).unwrap();
        let b = ev.register(2).unwrap();
        assert!(ev.contains(1) && ev.contains(2) && !ev.contains(3));
        assert_eq!(ev.unregister(a), Some(1));
        assert!(!ev.contains(1));
        assert_eq!(ev.unregister(a), None);
        assert_eq!(ev.unregister(0), None);
        ev.observe(Pressure::Normal);
        assert_eq!(ev.observe(Pressure::Warn), vec![2]);
        assert_eq!(ev.unregister(b), Some(2));
        assert!(ev.is_empty());
        assert!(ev.observe(Pressure::Critical).is_empty());
        // cookies never repeat a live one, also across the u32 wrap, and never 0
        let mut ev = BudgetEvents {
            last_cookie: u32::MAX - 1,
            ..BudgetEvents::new()
        };
        let x = ev.register(7).unwrap();
        assert_eq!(x, u32::MAX);
        let y = ev.register(8).unwrap();
        assert_eq!(y, 1);
        ev.last_cookie = u32::MAX - 1;
        assert_eq!(ev.register(9), Some(2));
        // bounded
        let mut ev = BudgetEvents::new();
        for i in 0..MAX_BUDGET_EVENTS {
            assert!(ev.register(i as u64).is_some());
        }
        assert_eq!(ev.register(0), None);
    }

    /// Mesh shader tier 1 needs all three: `next`, the switch, and a hello from an Apple7+
    /// GPU (M1 is the baseline; no chip name). Anything else answers NOT_SUPPORTED, as today.
    #[test]
    fn mesh_tier_needs_next_the_switch_and_apple7() {
        let host = |apple_family| Host {
            apple_family,
            ..m2()
        };
        let tier =
            |mode, switch, h: Option<&Host>| answers(mode, h).with_mesh(switch, h).mesh_shader_tier;
        for f in 7..=12 {
            assert_eq!(tier(Mode::Next, true, Some(&host(f))), 1, "Apple{f}");
        }
        assert_eq!(tier(Mode::Next, true, Some(&host(6))), 0);
        assert_eq!(tier(Mode::Next, true, Some(&Host::default())), 0);
        assert_eq!(tier(Mode::Next, true, None), 0);
        assert_eq!(tier(Mode::Next, false, Some(&m2())), 0);
        assert_eq!(tier(Mode::Current, true, Some(&m2())), 0);
        assert_eq!(tier(Mode::Legacy, true, Some(&m2())), 0);
        let on = answers(Mode::Next, Some(&m2())).with_mesh(true, Some(&m2()));
        assert!(on.raised().contains(&"OPTIONS7.MeshShaderTier 1"));
        // the switch changes nothing else
        assert_eq!(
            Answers {
                mesh_shader_tier: 0,
                ..on
            },
            answers(Mode::Next, Some(&m2()))
        );
    }
}
