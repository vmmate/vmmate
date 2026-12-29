//! The pipeline check (docs/designs/gl43-plan.md §5.1a point 3): every `vkCreateGraphicsPipelines` on a
//! device where a fake was enabled is checked against what the driver really lacks. Pure over the create
//! info and the shader summaries, so the tests drive it without a driver.

use core::ffi::CStr;
use std::sync::Arc;

use crate::chain;
use crate::profile::{Fakes, PvPolicy};
use crate::spirv::{self, Info, MODEL_FRAGMENT, MODEL_VERTEX, Module};
use crate::vk::*;

const PIPELINE_CREATE_LIBRARY_BIT_KHR: u32 = 0x800;
const RATE_INSTANCE: i32 = 1;
/// Bounds on the app's arrays: more than this is treated as hostile.
const MAX_ARRAY: u32 = 1024;

/// What a pipeline's shader stage resolves to: the module's code hash and its summary (or why none).
#[derive(Clone)]
pub struct Shader {
    pub hash: u64,
    pub summary: Arc<Result<Module, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing faked is used.
    Clean,
    /// Provoking vertex last was asked for and first draws the same picture.
    Proved(&'static str),
    /// Provoking vertex last could not be proved; `VMMATE_VK_PV=first` creates it with the first vertex.
    First(String),
    /// Refused: the feature and the reason.
    Refused(Fakes, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub verdict: Verdict,
    pub vert: Option<u64>,
    pub frag: Option<u64>,
    pub topology: Option<i32>,
    /// The rasterization chain carries a `VkPipelineRasterizationProvokingVertexStateCreateInfoEXT` that the
    /// driver (which lacks the extension) must not see.
    pub strip_pv: bool,
}

/// The app's dynamic states (bounded).
///
/// # Safety
/// `d` is null or the app's valid `VkPipelineDynamicStateCreateInfo`.
pub unsafe fn dynamic_states(d: *const DynamicState) -> Result<Vec<i32>, String> {
    if d.is_null() {
        return Ok(vec![]);
    }
    // SAFETY: caller's contract.
    let d = unsafe { &*d };
    if d.count > MAX_ARRAY {
        return Err(format!("{} dynamic states", d.count));
    }
    if d.count == 0 || d.states.is_null() {
        return Ok(vec![]);
    }
    // SAFETY: the app's array of count states.
    Ok(unsafe { core::slice::from_raw_parts(d.states, d.count as usize) }.to_vec())
}

/// The stages of a pipeline (bounded).
///
/// # Safety
/// `info` is the app's valid create info.
pub unsafe fn stages(info: &GraphicsPipelineCreateInfo) -> Result<&[ShaderStage], String> {
    if info.stage_count > MAX_ARRAY {
        return Err(format!("{} stages", info.stage_count));
    }
    if info.stage_count == 0 || info.stages.is_null() {
        return Ok(&[]);
    }
    // SAFETY: the app's array of stage_count stages.
    Ok(unsafe { core::slice::from_raw_parts(info.stages, info.stage_count as usize) })
}

/// Per-instance vertex input locations (bit n = location n), from the static vertex input state.
///
/// # Safety
/// `v` is null or the app's valid vertex input state.
unsafe fn instance_locations(v: *const VertexInputState) -> u64 {
    if v.is_null() {
        return 0;
    }
    // SAFETY: caller's contract.
    let v = unsafe { &*v };
    if v.binding_count > MAX_ARRAY || v.attribute_count > MAX_ARRAY {
        return 0;
    }
    let bindings = if v.binding_count == 0 || v.bindings.is_null() {
        &[][..]
    } else {
        // SAFETY: the app's array.
        unsafe { core::slice::from_raw_parts(v.bindings, v.binding_count as usize) }
    };
    let attrs = if v.attribute_count == 0 || v.attributes.is_null() {
        &[][..]
    } else {
        // SAFETY: the app's array.
        unsafe { core::slice::from_raw_parts(v.attributes, v.attribute_count as usize) }
    };
    let mut m = 0u64;
    for a in attrs {
        let inst = bindings
            .iter()
            .any(|b| b.binding == a.binding && b.input_rate == RATE_INSTANCE);
        if inst && a.location < 64 {
            m |= 1 << a.location;
        }
    }
    m
}

pub fn topology_name(t: Option<i32>) -> &'static str {
    match t {
        Some(0) => "point list",
        Some(1) => "line list",
        Some(2) => "line strip",
        Some(3) => "triangle list",
        Some(4) => "triangle strip",
        Some(5) => "triangle fan",
        Some(6) => "line list with adjacency",
        Some(7) => "line strip with adjacency",
        Some(8) => "triangle list with adjacency",
        Some(9) => "triangle strip with adjacency",
        Some(10) => "patch list",
        Some(_) => "topology ?",
        None => "no input assembly",
    }
}

/// The topology without adjacency (for a refused pipeline that is still created, discarded).
pub fn without_adjacency(t: i32) -> i32 {
    match t {
        6 => 1,
        7 => 2,
        8 => 3,
        9 => 4,
        o => o,
    }
}

/// Check one pipeline. `shader` resolves a stage (module handle or inline code) to its summary.
///
/// # Safety
/// `info` is the app's valid `VkGraphicsPipelineCreateInfo` (every pointer in it valid).
pub unsafe fn check(
    info: &GraphicsPipelineCreateInfo,
    enabled: Fakes,
    pv: PvPolicy,
    shader: &dyn Fn(&ShaderStage) -> Option<Shader>,
) -> Check {
    let topology = if info.input_assembly.is_null() {
        None
    } else {
        // SAFETY: caller's contract.
        Some(unsafe { &*info.input_assembly }.topology)
    };
    let raster = info.rasterization;
    let pv_struct = if raster.is_null() || !enabled.has(Fakes::PROVOKING) {
        None
    } else {
        // SAFETY: caller's contract: the rasterization state's chain.
        unsafe {
            chain::find(
                (*raster).p_next,
                PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT,
            )
        }
    };
    let mut c = Check {
        verdict: Verdict::Clean,
        vert: None,
        frag: None,
        topology,
        strip_pv: pv_struct.is_some(),
    };
    let refuse = |f: Fakes, why: String| Verdict::Refused(f, why);
    // SAFETY: caller's contract.
    let dynamic = match unsafe { dynamic_states(info.dynamic) } {
        Ok(d) => d,
        Err(e) => {
            c.verdict = refuse(enabled, e);
            return c;
        }
    };
    let dyn_has = |s: i32| dynamic.contains(&s);
    // SAFETY: caller's contract.
    let stages = match unsafe { stages(info) } {
        Ok(s) => s,
        Err(e) => {
            c.verdict = refuse(enabled, e);
            return c;
        }
    };
    let stage = |bit: u32| stages.iter().find(|s| s.stage == bit);
    let vs = stage(STAGE_VERTEX).and_then(shader);
    let fs = stage(STAGE_FRAGMENT).and_then(shader);
    c.vert = vs.as_ref().map(|s| s.hash);
    c.frag = fs.as_ref().map(|s| s.hash);

    if enabled.has(Fakes::GEOMETRY) {
        if stage(STAGE_GEOMETRY).is_some() {
            c.verdict = refuse(
                Fakes::GEOMETRY,
                "it has a geometry shader stage, which the driver cannot run".into(),
            );
            return c;
        }
        if let Some(
            t @ TOPOLOGY_LINE_LIST_WITH_ADJACENCY..=TOPOLOGY_TRIANGLE_STRIP_WITH_ADJACENCY,
        ) = topology
        {
            c.verdict = refuse(
                Fakes::GEOMETRY,
                format!("{} needs geometryShader", topology_name(Some(t))),
            );
            return c;
        }
    }
    if enabled.has(Fakes::LOGIC_OP) {
        if dyn_has(DYNAMIC_STATE_LOGIC_OP_ENABLE_EXT) {
            c.verdict = refuse(
                Fakes::LOGIC_OP,
                "logic op enable is dynamic; Metal has no logic op".into(),
            );
            return c;
        }
        // Vulkan ignores pColorBlendState under a static rasterizer discard (it may dangle then).
        let static_discard = !info.rasterization.is_null()
            // SAFETY: the app's valid rasterization state.
            && unsafe { &*info.rasterization }.discard != 0
            && !dyn_has(DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE);
        if !static_discard
            && !info.color_blend.is_null()
            // SAFETY: caller's contract: valid while rasterization is not statically discarded.
            && unsafe { &*info.color_blend }.logic_op_enable != 0
        {
            // SAFETY: as above.
            let op = unsafe { &*info.color_blend }.logic_op;
            c.verdict = refuse(
                Fakes::LOGIC_OP,
                format!("logicOpEnable with op {op}; Metal has no logic op"),
            );
            return c;
        }
    }
    if !enabled.has(Fakes::PROVOKING) {
        return c;
    }
    // SAFETY: sType says this is a VkPipelineRasterizationProvokingVertexStateCreateInfoEXT.
    let last = pv_struct
        .is_some_and(|p| unsafe { &*p.cast::<ProvokingVertexState>() }.mode == PROVOKING_LAST)
        || dyn_has(DYNAMIC_STATE_PROVOKING_VERTEX_MODE_EXT);
    if !last {
        return c;
    }
    c.verdict = match prove(info, &dynamic, stages, vs.as_ref(), fs.as_ref()) {
        Ok(how) => Verdict::Proved(how),
        Err(why) if pv == PvPolicy::First => Verdict::First(why),
        Err(why) => refuse(Fakes::PROVOKING, why),
    };
    c
}

fn prove(
    info: &GraphicsPipelineCreateInfo,
    dynamic: &[i32],
    stages: &[ShaderStage],
    vs: Option<&Shader>,
    fs: Option<&Shader>,
) -> Result<&'static str, String> {
    let dyn_has = |s: i32| dynamic.contains(&s);
    if !info.input_assembly.is_null()
        // SAFETY: the app's valid input assembly state.
        && unsafe { &*info.input_assembly }.topology == TOPOLOGY_POINT_LIST
        && !dyn_has(DYNAMIC_STATE_PRIMITIVE_TOPOLOGY)
    {
        return Ok("point list");
    }
    if !info.rasterization.is_null()
        // SAFETY: the app's valid rasterization state.
        && unsafe { &*info.rasterization }.discard != 0
        && !dyn_has(DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE)
    {
        return Ok("rasterization discarded");
    }
    if info.flags & PIPELINE_CREATE_LIBRARY_BIT_KHR != 0
        // SAFETY: the app's chain.
        || unsafe { chain::find(info.p_next, PIPELINE_LIBRARY_CREATE_INFO_KHR) }.is_some()
        // SAFETY: as above.
        || unsafe { chain::find(info.p_next, GRAPHICS_PIPELINE_LIBRARY_CREATE_INFO_EXT) }.is_some()
    {
        return Err("a pipeline library is not analysed".into());
    }
    for s in stages {
        match s.stage {
            STAGE_TESS_CONTROL | STAGE_TESS_EVAL => {
                return Err("a tessellation stage is not analysed".into());
            }
            STAGE_GEOMETRY => return Err("a geometry stage is not analysed".into()),
            _ => {}
        }
    }
    let name = |bit: u32| -> Vec<u8> {
        stages
            .iter()
            .find(|s| s.stage == bit)
            .filter(|s| !s.name.is_null())
            // SAFETY: the app's NUL-terminated entry point name.
            .map(|s| unsafe { CStr::from_ptr(s.name) }.to_bytes().to_vec())
            .unwrap_or_default()
    };
    let vs = vs.ok_or("no vertex shader summary")?;
    let vm = vs
        .summary
        .as_ref()
        .as_ref()
        .map_err(|e| format!("vertex shader not analysable: {e}"))?;
    let Some(Info::Vertex(vout)) = vm.entry(MODEL_VERTEX, &name(STAGE_VERTEX)).map(|e| &e.info)
    else {
        return Err("vertex entry point not found".into());
    };
    if let Some(u) = &vout.unplaced {
        return Err(format!("vertex shader: {u}"));
    }
    let instance = if dyn_has(DYNAMIC_STATE_VERTEX_INPUT_EXT) {
        0
    } else {
        // SAFETY: the app's vertex input state.
        unsafe { instance_locations(info.vertex_input) }
    };
    if !vout.builtins.per_primitive(instance) {
        return Err(
            "a Layer, ViewportIndex or other selected built-in output may differ per vertex".into(),
        );
    }
    let Some(fs) = fs else {
        return Ok("no fragment stage, per-primitive built-ins");
    };
    let fm = fs
        .summary
        .as_ref()
        .as_ref()
        .map_err(|e| format!("fragment shader not analysable: {e}"))?;
    let Some(Info::Fragment(fin)) = fm
        .entry(MODEL_FRAGMENT, &name(STAGE_FRAGMENT))
        .map(|e| &e.info)
    else {
        return Err("fragment entry point not found".into());
    };
    if let Some(u) = &fin.unprovable {
        return Err(format!("fragment shader: {u}"));
    }
    for loc in 0..64u32 {
        if fin.flat & 1 << loc == 0 {
            continue;
        }
        let t = vout.at(loc);
        if !t.per_primitive(instance) {
            let why = if t.per_vertex {
                "a per-vertex value".to_string()
            } else {
                format!("per-vertex inputs {:#x}", t.attrs & !instance)
            };
            return Err(format!(
                "flat input location {loc} may differ per vertex ({why})"
            ));
        }
    }
    Ok(if fin.flat == 0 {
        "no flat inputs"
    } else {
        "flat inputs per-primitive"
    })
}

/// A stage's inline `VkShaderModuleCreateInfo` (maintenance5), summarized on the spot.
///
/// # Safety
/// `s` is the app's valid stage.
pub unsafe fn inline_shader(s: &ShaderStage) -> Option<Shader> {
    // SAFETY: caller's contract.
    let m = unsafe { chain::find(s.p_next, SHADER_MODULE_CREATE_INFO) }?;
    // SAFETY: sType says this is a VkShaderModuleCreateInfo.
    let m = unsafe { &*m.cast::<ShaderModuleCreateInfo>() };
    // SAFETY: the app's code of code_size bytes.
    let words = unsafe { spirv::words(m.code, m.code_size) };
    let hash = words.as_ref().map_or(0, |w| {
        // SAFETY: plain u32 words viewed as bytes.
        spirv::fnv1a(unsafe { core::slice::from_raw_parts(w.as_ptr().cast::<u8>(), w.len() * 4) })
    });
    Some(Shader {
        hash,
        summary: Arc::new(words.and_then(|w| spirv::summarize(&w))),
    })
}

/// What one pipeline sends the driver, owned for the duration of the call.
pub struct Rewritten {
    pub info: GraphicsPipelineCreateInfo,
    _raster: Option<Box<RasterizationState>>,
    _chain: Option<chain::Rebuilt>,
    _blend: Option<Box<ColorBlendState>>,
    _ia: Option<Box<InputAssemblyState>>,
    _stages: Option<Vec<ShaderStage>>,
}

/// The create info the driver gets: the provoking-vertex struct unlinked when `strip_pv`, and, when
/// `discard`, rasterization discarded with the refused feature taken out (geometry stage, adjacency,
/// logic op). `None` when the pipeline cannot be discarded (no static rasterization state).
///
/// # Safety
/// `info` is the app's valid create info; the result borrows it.
pub unsafe fn rewrite(
    info: &GraphicsPipelineCreateInfo,
    strip_pv: bool,
    discard: bool,
) -> Result<Option<Rewritten>, String> {
    let mut out = Rewritten {
        info: *info,
        _raster: None,
        _chain: None,
        _blend: None,
        _ia: None,
        _stages: None,
    };
    if !strip_pv && !discard {
        return Ok(Some(out));
    }
    // SAFETY: caller's contract.
    let dynamic = unsafe { dynamic_states(info.dynamic) }?;
    if info.rasterization.is_null() {
        return Ok(if discard { None } else { Some(out) });
    }
    if discard && dynamic.contains(&DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE) {
        return Ok(None);
    }
    // SAFETY: caller's contract.
    let mut r = Box::new(unsafe { *info.rasterization });
    if strip_pv {
        // SAFETY: the app's rasterization chain.
        let rebuilt = unsafe {
            chain::rebuild(r.p_next, |s| {
                if s == PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT {
                    chain::Edit::Drop
                } else {
                    chain::Edit::Keep
                }
            })
        }?;
        r.p_next = rebuilt.head;
        out._chain = Some(rebuilt);
    }
    if discard {
        // the app's own static discard: Vulkan ignores pColorBlendState, which may dangle
        let app_discards = r.discard != 0;
        r.discard = 1;
        if !info.color_blend.is_null() && !app_discards {
            // SAFETY: caller's contract.
            let mut b = Box::new(unsafe { *info.color_blend });
            b.logic_op_enable = 0;
            out.info.color_blend = &raw const *b;
            out._blend = Some(b);
        }
        if !info.input_assembly.is_null() {
            // SAFETY: caller's contract.
            let ia = unsafe { &*info.input_assembly };
            let t = without_adjacency(ia.topology);
            if t != ia.topology {
                let b = Box::new(InputAssemblyState {
                    s_type: ia.s_type,
                    p_next: ia.p_next,
                    flags: ia.flags,
                    topology: t,
                    primitive_restart: ia.primitive_restart,
                });
                out.info.input_assembly = &raw const *b;
                out._ia = Some(b);
            }
        }
        // SAFETY: caller's contract.
        let st = unsafe { stages(info) }?;
        if st.iter().any(|s| s.stage == STAGE_GEOMETRY) {
            let v: Vec<ShaderStage> = st
                .iter()
                .filter(|s| s.stage != STAGE_GEOMETRY)
                .copied()
                .collect();
            out.info.stage_count = v.len() as u32;
            out.info.stages = v.as_ptr();
            out._stages = Some(v);
        }
    }
    out.info.rasterization = &raw const *r;
    out._raster = Some(r);
    Ok(Some(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::spirv::tests::fixture;
    use std::ffi::CString;

    fn sh(name: &str) -> Shader {
        let w = fixture(name);
        Shader {
            hash: w.len() as u64,
            summary: Arc::new(spirv::summarize(&w)),
        }
    }

    pub struct Fixture {
        pub _main: CString,
        pub stages: Vec<ShaderStage>,
        pub ia: InputAssemblyState,
        pub raster: RasterizationState,
        pub pv: ProvokingVertexState,
        pub blend: ColorBlendState,
        pub bindings: Vec<VertexBinding>,
        pub attrs: Vec<VertexAttribute>,
        pub vi: VertexInputState,
        pub dynamic: Vec<i32>,
        pub dyn_info: DynamicState,
    }

    impl Fixture {
        pub fn new(vs: u64, fs: Option<u64>) -> Box<Fixture> {
            let main = CString::new("main").unwrap();
            let stage = |bit, module| ShaderStage {
                s_type: PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: core::ptr::null(),
                flags: 0,
                stage: bit,
                module,
                name: main.as_ptr(),
                specialization: core::ptr::null(),
            };
            let mut stages = vec![stage(STAGE_VERTEX, vs)];
            if let Some(fs) = fs {
                stages.push(stage(STAGE_FRAGMENT, fs));
            }
            let mut f = Box::new(Fixture {
                _main: main,
                stages,
                ia: InputAssemblyState {
                    s_type: 20,
                    p_next: core::ptr::null(),
                    flags: 0,
                    topology: 3,
                    primitive_restart: 0,
                },
                raster: RasterizationState {
                    s_type: PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
                    p_next: core::ptr::null(),
                    flags: 0,
                    depth_clamp: 0,
                    discard: 0,
                    polygon_mode: 0,
                    cull_mode: 0,
                    front_face: 0,
                    depth_bias: 0,
                    depth_bias_constant: 0.0,
                    depth_bias_clamp: 0.0,
                    depth_bias_slope: 0.0,
                    line_width: 1.0,
                },
                pv: ProvokingVertexState {
                    s_type: PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT,
                    p_next: core::ptr::null(),
                    mode: PROVOKING_LAST,
                },
                blend: ColorBlendState {
                    s_type: PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
                    p_next: core::ptr::null(),
                    flags: 0,
                    logic_op_enable: 0,
                    logic_op: 0,
                    attachment_count: 0,
                    attachments: core::ptr::null(),
                    blend_constants: [0.0; 4],
                },
                bindings: vec![
                    VertexBinding {
                        binding: 0,
                        stride: 16,
                        input_rate: RATE_VERTEX,
                    },
                    VertexBinding {
                        binding: 1,
                        stride: 16,
                        input_rate: RATE_INSTANCE,
                    },
                ],
                attrs: vec![
                    VertexAttribute {
                        location: 0,
                        binding: 0,
                        format: 109,
                        offset: 0,
                    },
                    VertexAttribute {
                        location: 3,
                        binding: 1,
                        format: 109,
                        offset: 0,
                    },
                ],
                vi: VertexInputState {
                    s_type: 19,
                    p_next: core::ptr::null(),
                    flags: 0,
                    binding_count: 0,
                    bindings: core::ptr::null(),
                    attribute_count: 0,
                    attributes: core::ptr::null(),
                },
                dynamic: vec![],
                dyn_info: DynamicState {
                    s_type: PIPELINE_DYNAMIC_STATE_CREATE_INFO,
                    p_next: core::ptr::null(),
                    flags: 0,
                    count: 0,
                    states: core::ptr::null(),
                },
            });
            f.raster.p_next = (&raw const f.pv).cast();
            f.vi.binding_count = 2;
            f.vi.bindings = f.bindings.as_ptr();
            f.vi.attribute_count = 2;
            f.vi.attributes = f.attrs.as_ptr();
            f
        }
        pub fn info(&mut self) -> GraphicsPipelineCreateInfo {
            self.dyn_info.count = self.dynamic.len() as u32;
            self.dyn_info.states = self.dynamic.as_ptr();
            GraphicsPipelineCreateInfo {
                s_type: GRAPHICS_PIPELINE_CREATE_INFO,
                p_next: core::ptr::null(),
                flags: 0,
                stage_count: self.stages.len() as u32,
                stages: self.stages.as_ptr(),
                vertex_input: &raw const self.vi,
                input_assembly: &raw const self.ia,
                tessellation: core::ptr::null(),
                viewport: core::ptr::null(),
                rasterization: &raw const self.raster,
                multisample: core::ptr::null(),
                depth_stencil: core::ptr::null(),
                color_blend: &raw const self.blend,
                dynamic: &raw const self.dyn_info,
                layout: 0,
                render_pass: 0,
                subpass: 0,
                base_pipeline: 0,
                base_index: -1,
            }
        }
    }

    fn run(f: &mut Fixture, vs: &str, fs: Option<&str>, enabled: Fakes, pv: PvPolicy) -> Check {
        let (v, frag) = (sh(vs), fs.map(sh));
        let info = f.info();
        let lookup = |s: &ShaderStage| {
            if s.stage == STAGE_VERTEX {
                Some(v.clone())
            } else {
                frag.clone()
            }
        };
        // SAFETY: info points into f, which outlives the call.
        unsafe { check(&info, enabled, pv, &lookup) }
    }

    #[test]
    fn last_vertex_is_proved_for_per_primitive_flat_inputs() {
        let mut f = Fixture::new(1, Some(2));
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert_eq!(
            c.verdict,
            Verdict::Proved("flat inputs per-primitive"),
            "{c:?}"
        );
        assert!(c.strip_pv);
        // location 2 comes from input location 3: per-instance in the fixture, per-vertex once the binding is
        f.bindings[1].input_rate = RATE_VERTEX;
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert!(
            matches!(&c.verdict, Verdict::Refused(Fakes::PROVOKING, w) if w.contains("location 2")),
            "{c:?}"
        );
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::First,
        );
        assert!(matches!(&c.verdict, Verdict::First(w) if w.contains("location 2")));
    }

    #[test]
    fn per_vertex_flat_values_and_barycentrics_are_refused() {
        let mut f = Fixture::new(1, Some(2));
        let c = run(
            &mut f,
            "vs_flat_branch",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert!(
            matches!(&c.verdict, Verdict::Refused(Fakes::PROVOKING, w) if w.contains("location 1")),
            "{c:?}"
        );
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_bary"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert!(
            matches!(&c.verdict, Verdict::Refused(_, w) if w.contains("BaryCoordKHR")),
            "{c:?}"
        );
        let c = run(&mut f, "vs_layer", None, Fakes::ALL, PvPolicy::Prove);
        assert!(
            matches!(&c.verdict, Verdict::Refused(_, w) if w.contains("Layer")),
            "{c:?}"
        );
    }

    #[test]
    fn static_exits_hold_only_while_the_state_is_static() {
        let mut f = Fixture::new(1, Some(2));
        f.ia.topology = TOPOLOGY_POINT_LIST;
        assert_eq!(
            run(
                &mut f,
                "vs_flat_branch",
                Some("fs_flat"),
                Fakes::ALL,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Proved("point list")
        );
        f.dynamic.push(DYNAMIC_STATE_PRIMITIVE_TOPOLOGY);
        assert!(matches!(
            run(
                &mut f,
                "vs_flat_branch",
                Some("fs_flat"),
                Fakes::ALL,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Refused(..)
        ));
        f.dynamic.clear();
        f.ia.topology = 3;
        f.raster.discard = 1;
        assert_eq!(
            run(
                &mut f,
                "vs_flat_branch",
                Some("fs_flat"),
                Fakes::ALL,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Proved("rasterization discarded")
        );
        f.dynamic.push(DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE);
        assert!(matches!(
            run(
                &mut f,
                "vs_flat_branch",
                Some("fs_flat"),
                Fakes::ALL,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Refused(..)
        ));
        // dynamic vertex input: the per-instance location no longer counts
        f.dynamic = vec![DYNAMIC_STATE_VERTEX_INPUT_EXT];
        f.raster.discard = 0;
        assert!(matches!(
            run(
                &mut f,
                "vs_flat_uniform",
                Some("fs_flat"),
                Fakes::ALL,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Refused(..)
        ));
    }

    #[test]
    fn first_vertex_or_no_struct_is_clean_and_profile_5_3_checks_nothing_but_geometry() {
        let mut f = Fixture::new(1, Some(2));
        f.pv.mode = 0;
        let c = run(
            &mut f,
            "vs_flat_branch",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert_eq!((c.verdict, c.strip_pv), (Verdict::Clean, true));
        f.pv.mode = PROVOKING_LAST;
        let c = run(
            &mut f,
            "vs_flat_branch",
            Some("fs_flat"),
            Fakes::GEOMETRY,
            PvPolicy::Prove,
        );
        assert_eq!((c.verdict, c.strip_pv), (Verdict::Clean, false));
    }

    #[test]
    fn color_blend_state_is_not_read_under_a_static_rasterizer_discard() {
        let mut f = Fixture::new(1, Some(2));
        f.blend.logic_op_enable = 1;
        f.raster.discard = 1;
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::LOGIC_OP,
            PvPolicy::Prove,
        );
        assert_eq!(
            c.verdict,
            Verdict::Clean,
            "Vulkan ignores pColorBlendState here"
        );
        f.dynamic.push(DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE);
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::LOGIC_OP,
            PvPolicy::Prove,
        );
        assert!(
            matches!(c.verdict, Verdict::Refused(Fakes::LOGIC_OP, _)),
            "{c:?}"
        );
    }

    #[test]
    fn logic_op_geometry_stage_and_adjacency_are_refused() {
        let mut f = Fixture::new(1, Some(2));
        f.blend.logic_op_enable = 1;
        f.blend.logic_op = 6;
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::ALL,
            PvPolicy::Prove,
        );
        assert!(
            matches!(&c.verdict, Verdict::Refused(Fakes::LOGIC_OP, w) if w.contains("op 6")),
            "{c:?}"
        );
        assert!(
            c.strip_pv,
            "an early refusal still strips the provoking-vertex struct"
        );
        assert_eq!(
            run(
                &mut f,
                "vs_flat_uniform",
                Some("fs_flat"),
                Fakes::GEOMETRY,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Clean
        );
        f.blend.logic_op_enable = 0;
        f.dynamic.push(DYNAMIC_STATE_LOGIC_OP_ENABLE_EXT);
        assert!(matches!(
            run(
                &mut f,
                "vs_flat_uniform",
                Some("fs_flat"),
                Fakes::LOGIC_OP,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Refused(Fakes::LOGIC_OP, _)
        ));
        f.dynamic.clear();
        f.ia.topology = 8;
        let c = run(
            &mut f,
            "vs_flat_uniform",
            Some("fs_flat"),
            Fakes::GEOMETRY,
            PvPolicy::Prove,
        );
        assert!(
            matches!(&c.verdict, Verdict::Refused(Fakes::GEOMETRY, w) if w.contains("adjacency"))
        );
        f.ia.topology = 3;
        let gs = f.stages[0];
        f.stages.push(ShaderStage {
            stage: STAGE_GEOMETRY,
            ..gs
        });
        assert!(matches!(
            run(
                &mut f,
                "vs_flat_uniform",
                Some("fs_flat"),
                Fakes::GEOMETRY,
                PvPolicy::Prove
            )
            .verdict,
            Verdict::Refused(Fakes::GEOMETRY, _)
        ));
    }

    #[test]
    fn rewrite_discards_strips_and_never_touches_the_app() {
        let mut f = Fixture::new(1, Some(2));
        f.blend.logic_op_enable = 1;
        f.ia.topology = 9;
        let gs = f.stages[0];
        f.stages.push(ShaderStage {
            stage: STAGE_GEOMETRY,
            ..gs
        });
        let info = f.info();
        // SAFETY: info points into f.
        let r = unsafe { rewrite(&info, true, true) }.unwrap().unwrap();
        // SAFETY: r's pointers are its own boxes or f's arrays.
        unsafe {
            assert_eq!((*r.info.rasterization).discard, 1);
            assert!(
                (*r.info.rasterization).p_next.is_null(),
                "pv struct unlinked"
            );
            assert_eq!((*r.info.color_blend).logic_op_enable, 0);
            assert_eq!((*r.info.input_assembly).topology, 4);
        }
        assert_eq!(r.info.stage_count, 2);
        assert_eq!(
            (
                f.raster.discard,
                f.blend.logic_op_enable,
                f.ia.topology,
                f.stages.len()
            ),
            (0, 1, 9, 3)
        );
        assert!(!f.raster.p_next.is_null());
        // a dynamic discard enable cannot be overridden: no discard pipeline
        f.dynamic.push(DYNAMIC_STATE_RASTERIZER_DISCARD_ENABLE);
        let info = f.info();
        // SAFETY: as above.
        assert!(unsafe { rewrite(&info, true, true) }.unwrap().is_none());
        // SAFETY: as above.
        let r = unsafe { rewrite(&info, true, false) }.unwrap().unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { (*r.info.rasterization).discard }, 0);
    }
}
