//! Pipeline-state validation as the D3D12 runtime makes it (`VMMATE_D3D12_VALIDATE=1`,
//! docs/designs/d3d12-validate.md): the refusals Windows makes at CreateGraphicsPipelineState /
//! CreateComputePipelineState / CreatePipelineState, each pinned by a test that runs on Windows
//! (Wine's vkd3d tests and vkd3d-proton's, asserted without a `todo` marker; [`RULES`]).
//!
//! The description arrives as plain data ([`Graphics`], [`Compute`]); the COM front
//! (vmmate-d3d com/d3d12/validate.rs) fills it from the app's D3D12 structures. Shader
//! containers are read tolerantly (no checksum, every offset bounds-checked): the program kind,
//! an embedded root signature (`RTS0`) and the pixel shader's output signature. A container
//! this side cannot read skips the rules that need it (the existing DXBC/DXIL check refuses
//! what is not a shader).

use crate::rootsig::{Param, RootSignature, rts0_payload};

/// D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT.
pub const ALLOW_STREAM_OUTPUT: u32 = 0x40;

/// The pipeline's root signature.
#[derive(Clone, Copy, Debug)]
pub enum Root<'a> {
    /// `pRootSignature` is null: the shaders' embedded one serves.
    None,
    /// One of ours.
    Model(&'a RootSignature),
    /// Another implementation's object: nothing is known about it.
    Foreign,
}

/// One render target's blend description (the fields the rules read).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtBlend {
    pub blend: bool,
    pub logic_op: bool,
    /// D3D12_BLEND values: SrcBlend, DestBlend, SrcBlendAlpha, DestBlendAlpha.
    pub factors: [u32; 4],
}

/// A graphics pipeline description (D3D12_GRAPHICS_PIPELINE_STATE_DESC, or a stream folded
/// into one). A stage is `Some` only with non-null bytecode of non-zero length.
#[derive(Clone, Copy, Debug)]
pub struct Graphics<'a> {
    pub vs: Option<&'a [u8]>,
    pub ps: Option<&'a [u8]>,
    pub gs: Option<&'a [u8]>,
    pub hs: Option<&'a [u8]>,
    pub ds: Option<&'a [u8]>,
    pub root: Root<'a>,
    pub independent_blend: bool,
    pub rt: [RtBlend; 8],
    /// DXGI_FORMAT values.
    pub rtv_formats: [u32; 8],
    pub num_render_targets: u32,
    /// StreamOutput.NumEntries != 0.
    pub stream_output: bool,
}

/// A compute pipeline description.
#[derive(Clone, Copy, Debug)]
pub struct Compute<'a> {
    pub cs: Option<&'a [u8]>,
    pub root: Root<'a>,
}

/// A refused description: the rule it breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    NoVertexShader,
    StageKind,
    NoRootSignature,
    EmbeddedRootSignaturesDiffer,
    InactiveTargetFormat,
    BlendAndLogicOp,
    IndependentBlendLogicOp,
    StreamOutputFlag,
    DualSource,
    IntegerBlend,
    ComputeNoRootSignature,
}

/// Every rule: (rule, id in d3d12-validate.md, the Windows-run test that pins it, reason).
pub const RULES: &[(Rule, &str, &str, &str)] = &[
    (
        Rule::NoVertexShader,
        "G1",
        "vkd3d-proton d3d12_pso.c test_create_pipeline_state pipeline_desc_4",
        "graphics pipeline without a vertex shader",
    ),
    (
        Rule::StageKind,
        "G2",
        "vkd3d-proton d3d12_pso.c test_mismatching_pso_stages",
        "a shader of another stage's kind",
    ),
    (
        Rule::NoRootSignature,
        "G3",
        "vkd3d tests/d3d12.c test_create_graphics_pipeline_state (pRootSignature NULL)",
        "no root signature, and no shader carries one",
    ),
    (
        Rule::EmbeddedRootSignaturesDiffer,
        "G4",
        "vkd3d-proton d3d12_root_signature.c test_root_signature_embedded",
        "no root signature, and the shaders carry different ones",
    ),
    (
        Rule::InactiveTargetFormat,
        "G5",
        "vkd3d tests/d3d12.c test_create_graphics_pipeline_state (inactive render target formats)",
        "a render target format past NumRenderTargets",
    ),
    (
        Rule::BlendAndLogicOp,
        "G6",
        "vkd3d tests/d3d12.c test_create_graphics_pipeline_state (BlendEnable or LogicOpEnable)",
        "blending and a logic op on one render target",
    ),
    (
        Rule::IndependentBlendLogicOp,
        "G7",
        "vkd3d tests/d3d12.c test_create_graphics_pipeline_state (IndependentBlendEnable, logic op)",
        "a logic op with independent blending",
    ),
    (
        Rule::StreamOutputFlag,
        "G8",
        "vkd3d tests/d3d12.c test_create_graphics_pipeline_state (stream output, root flag)",
        "stream output without ALLOW_STREAM_OUTPUT in the root signature",
    ),
    (
        Rule::DualSource,
        "G9",
        "vkd3d-proton d3d12_pso.c test_dual_source_blending",
        "dual-source blending with another render target written",
    ),
    (
        Rule::IntegerBlend,
        "G10",
        "vkd3d-proton d3d12_pso.c test_integer_blending_pipeline_state",
        "blending on an integer render target the pixel shader writes",
    ),
    (
        Rule::ComputeNoRootSignature,
        "C1",
        "vkd3d tests/d3d12.c test_create_compute_pipeline_state (pRootSignature NULL)",
        "compute pipeline without a root signature, and the shader carries none",
    ),
];

impl Rule {
    fn row(self) -> &'static (Rule, &'static str, &'static str, &'static str) {
        RULES
            .iter()
            .find(|r| r.0 == self)
            .expect("every rule has a RULES row")
    }
    /// The rule's id in d3d12-validate.md (G1, ...).
    pub fn id(self) -> &'static str {
        self.row().1
    }
    /// The refused12 reason.
    pub fn reason(self) -> &'static str {
        self.row().3
    }
}

/// Program kinds (the version token's high 16 bits, DXBC and DXIL alike).
mod kind {
    pub const PIXEL: u32 = 0;
    pub const VERTEX: u32 = 1;
    pub const GEOMETRY: u32 = 2;
    pub const HULL: u32 = 3;
    pub const DOMAIN: u32 = 4;
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// A container's chunks (tag, payload), bounds-checked and without the checksum test; at most
/// one chunk per four bytes of the blob. None: not a DXBC container.
fn chunks(blob: &[u8]) -> Option<Vec<vmmate_dxbc::Chunk<'_>>> {
    if blob.get(..4)? != b"DXBC" {
        return None;
    }
    let count = u32_at(blob, 28)? as usize;
    if count > blob.len() / 4 {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = u32_at(blob, 32usize.checked_add(i.checked_mul(4)?)?)? as usize;
        let size = u32_at(blob, off.checked_add(4)?)? as usize;
        let start = off.checked_add(8)?;
        let data = blob.get(start..start.checked_add(size)?)?;
        let tag: [u8; 4] = blob.get(off..off + 4)?.try_into().ok()?;
        out.push(vmmate_dxbc::Chunk { tag, data });
    }
    Some(out)
}

/// The program kind of a shader container (SHDR/SHEX or DXIL), None when unreadable.
fn program_kind(c: &[vmmate_dxbc::Chunk<'_>]) -> Option<u32> {
    c.iter()
        .find(|c| matches!(&c.tag, b"SHDR" | b"SHEX" | b"DXIL"))
        .and_then(|c| u32_at(c.data, 0))
        .map(|v| v >> 16)
}

/// The render-target registers a pixel shader writes (its output signature's SV_Target
/// elements, by name: fxc's OSGN gives them system value 0, not D3D_NAME_TARGET). None:
/// unreadable.
fn ps_targets(ps: &[u8]) -> Option<Vec<u32>> {
    let c = vmmate_dxbc::Container {
        chunks: chunks(ps)?,
    };
    let sig = c.output_signature().ok()?;
    Some(
        sig.iter()
            .filter(|e| e.semantic.eq_ignore_ascii_case("SV_Target") && e.register != u32::MAX)
            .map(|e| e.register)
            .collect(),
    )
}

/// The root signature a shader carries.
enum Embedded {
    /// A readable container without an RTS0 chunk.
    None,
    /// One this side cannot read (an unreadable container, or an RTS0 that does not parse): it
    /// may carry one, so nothing is refused on its account.
    Unknown,
    Model(RootSignature),
}

fn embedded(code: &[u8]) -> Embedded {
    let Some(c) = chunks(code) else {
        return Embedded::Unknown;
    };
    let Some(rts0) = c.iter().find(|c| &c.tag == b"RTS0") else {
        return Embedded::None;
    };
    match rts0_payload(rts0.data).and_then(RootSignature::parse) {
        Ok(m) => Embedded::Model(m),
        Err(_) => Embedded::Unknown,
    }
}

/// A root signature with what its version changes cleared (the version; range, root
/// descriptor and sampler flags): shaders compiled with different root signature versions
/// carry the same signature.
fn normalized(r: &RootSignature) -> RootSignature {
    let mut r = r.clone();
    r.version = 0;
    for p in &mut r.params {
        match &mut p.param {
            Param::Table(ranges) => ranges.iter_mut().for_each(|r| r.flags = 0),
            Param::View { flags, .. } => *flags = 0,
            Param::Constants { .. } => {}
        }
    }
    r.samplers.iter_mut().for_each(|s| s.flags = 0);
    r
}

/// The root signature the stages carry: Some(Some) one they agree on, Some(None) one this side
/// cannot read, None none at all; Err when two readable ones differ.
fn embedded_root(stages: &[&[u8]]) -> Result<Option<Option<RootSignature>>, Rule> {
    let (mut found, mut unknown): (Option<RootSignature>, bool) = (None, false);
    for s in stages {
        match embedded(s) {
            Embedded::None => {}
            Embedded::Unknown => unknown = true,
            Embedded::Model(m) => match &found {
                Some(f) if normalized(f) != normalized(&m) => {
                    return Err(Rule::EmbeddedRootSignaturesDiffer);
                }
                Some(_) => {}
                None => found = Some(m),
            },
        }
    }
    Ok(match (found, unknown) {
        (Some(m), _) => Some(Some(m)),
        (None, true) => Some(None),
        (None, false) => None,
    })
}

/// D3D12_BLEND_SRC1_COLOR, INV_SRC1_COLOR, SRC1_ALPHA, INV_SRC1_ALPHA.
fn dual_source(b: &RtBlend) -> bool {
    b.blend && b.factors.iter().any(|f| (16..=19).contains(f))
}

/// Integer DXGI formats (UINT and SINT): blending on them is invalid.
pub fn integer_format(f: u32) -> bool {
    matches!(
        f,
        3 | 4 // R32G32B32A32_UINT, _SINT
            | 7 | 8 // R32G32B32_UINT, _SINT
            | 12 | 14 // R16G16B16A16_UINT, _SINT
            | 17 | 18 // R32G32_UINT, _SINT
            | 25 // R10G10B10A2_UINT
            | 30 | 32 // R8G8B8A8_UINT, _SINT
            | 36 | 38 // R16G16_UINT, _SINT
            | 42 | 43 // R32_UINT, _SINT
            | 50 | 52 // R8G8_UINT, _SINT
            | 57 | 59 // R16_UINT, _SINT
            | 62 | 64 // R8_UINT, _SINT
    )
}

/// Validates a graphics pipeline description.
pub fn graphics(g: &Graphics<'_>) -> Result<(), Rule> {
    let Some(vs) = g.vs else {
        return Err(Rule::NoVertexShader);
    };
    let slots = [
        (Some(vs), kind::VERTEX),
        (g.ps, kind::PIXEL),
        (g.gs, kind::GEOMETRY),
        (g.hs, kind::HULL),
        (g.ds, kind::DOMAIN),
    ];
    let stages: Vec<&[u8]> = slots.iter().filter_map(|s| s.0).collect();
    for (code, want) in slots {
        if let Some(k) = code.and_then(chunks).as_deref().and_then(program_kind)
            && k != want
        {
            return Err(Rule::StageKind);
        }
    }
    let embedded_model;
    let root = match g.root {
        Root::None => {
            embedded_model = embedded_root(&stages)?.ok_or(Rule::NoRootSignature)?;
            embedded_model.as_ref()
        }
        Root::Model(m) => Some(m),
        Root::Foreign => None,
    };
    let n = (g.num_render_targets as usize).min(8);
    if g.rtv_formats[n..].iter().any(|&f| f != 0) {
        return Err(Rule::InactiveTargetFormat);
    }
    for i in 0..n {
        let b = &g.rt[if g.independent_blend { i } else { 0 }];
        if b.blend && b.logic_op {
            return Err(Rule::BlendAndLogicOp);
        }
        if g.independent_blend && b.logic_op {
            return Err(Rule::IndependentBlendLogicOp);
        }
    }
    if g.stream_output && root.is_some_and(|r| r.flags & ALLOW_STREAM_OUTPUT == 0) {
        return Err(Rule::StreamOutputFlag);
    }
    let Some(targets) = g.ps.and_then(ps_targets) else {
        return Ok(());
    };
    if dual_source(&g.rt[0]) {
        for &r in targets.iter().filter(|&&r| r > 0) {
            let i = r as usize;
            if g.rtv_formats.get(i).is_some_and(|&f| f != 0)
                || (g.independent_blend && g.rt.get(i).is_some_and(|b| b.blend))
            {
                return Err(Rule::DualSource);
            }
        }
    }
    // RT0, and a later target only with its own blend description: Windows' answer for a later
    // integer target under RT0's broadcast description is not pinned by a test (accepted)
    for i in 0..n {
        if (i == 0 || g.independent_blend)
            && g.rt[i].blend
            && integer_format(g.rtv_formats[i])
            && targets.contains(&(i as u32))
        {
            return Err(Rule::IntegerBlend);
        }
    }
    Ok(())
}

/// Validates a compute pipeline description (the compute shader's presence is the caller's).
pub fn compute(c: &Compute<'_>) -> Result<(), Rule> {
    if matches!(c.root, Root::None)
        && c.cs
            .is_some_and(|cs| matches!(embedded(cs), Embedded::None))
    {
        return Err(Rule::ComputeNoRootSignature);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
