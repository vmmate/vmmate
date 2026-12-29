//! DXIL classes past the base translation (G19; docs/designs/dxil.md §9), each
//! behind a [`Coverage`] bit and refused as before when its bit is off:
//!
//! - SM 6.6 derivatives in compute, mesh and amplification shaders (`ddx`/`ddy`, implicit-LOD `Sample*`,
//!   `CalculateLevelOfDetailUnclamped`): quad shuffles over the SIMD-group's quads. D3D's 1D
//!   quads (numthreads X % 4 == 0, Y = Z = 1: four consecutive SV_GroupIndex) are Metal's
//!   linear lane order already; for 2D quads (X and Y even) the group's thread IDs are
//!   remapped from the linear thread index so that lanes 4k..4k+3 hold the 2x2 block
//!   (x, y), (x+1, y), (x, y+1), (x+1, y+1). SM 6.6+ quad reads in such a shader follow the
//!   same layout (D3D's derivatives spec). Implicit LOD becomes an explicit gradient (coarse,
//!   per quad); a sample bias scales it by 2^bias.
//! - SM 6.7 `QuadAny` / `QuadAll`: Metal's `quad_any` / `quad_all`, over the quad's active
//!   lanes as D3D defines them (fragment helper threads count as active).
//! - SM 6.7 `GatherRaw` on 16- and 32-bit integer views: component 0 of an integer gather.
//! - SV_ViewID: 0. vmmate-d3d refuses a PSO with ViewInstanceCount > 1 (stream.rs), and D3D
//!   defines SV_ViewID as 0 without view instancing.
//! - SM 6.1 `GetAttributeAtVertex`: MSL 4.0 `vertex_value<T>`, off by default (a Metal 4
//!   device and an MTLLanguageVersion 4.0 compile, which vmmate-metal does not ask for yet).

use std::collections::HashSet;
use std::sync::OnceLock;

use super::{Gen, Result, argv, malformed, unsupported};
use crate::Error;
use crate::container::ShaderKind;
use crate::ir::{TypeId, ValueId};
use crate::meta::{ResKind, comp};
use crate::ops;

/// The optional DXIL classes the translator may emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    /// Derivatives, implicit-LOD sampling and the unclamped LOD in compute shaders (every
    /// Apple GPU: quad shuffles in kernels).
    pub compute_derivatives: bool,
    /// `QuadAny` / `QuadAll`.
    pub quad_vote: bool,
    /// `GatherRaw` on R16_UINT / R32_UINT views.
    pub gather_raw: bool,
    /// SV_ViewID as 0: valid while the D3D12 front refuses view instancing.
    pub view_id_zero: bool,
    /// `GetAttributeAtVertex` through `vertex_value<T>`: only for a Metal 4 device whose
    /// pipeline source is compiled with MTLLanguageVersion 4.0.
    pub per_vertex: bool,
}

impl Coverage {
    /// Every class off: the refusals of the base translation.
    pub const NONE: Coverage = Coverage {
        compute_derivatives: false,
        quad_vote: false,
        gather_raw: false,
        view_id_zero: false,
        per_vertex: false,
    };
    /// The classes that need no device feature beyond the M1 baseline.
    pub const BASE: Coverage = Coverage {
        compute_derivatives: true,
        quad_vote: true,
        gather_raw: true,
        view_id_zero: true,
        per_vertex: false,
    };
}

/// [`Coverage::BASE`], or [`Coverage::NONE`] under the kill switch `VMMATE_DXIL_COVERAGE=0`
/// (read once per process).
impl Default for Coverage {
    fn default() -> Self {
        static KILLED: OnceLock<bool> = OnceLock::new();
        let killed = *KILLED
            .get_or_init(|| std::env::var_os("VMMATE_DXIL_COVERAGE").is_some_and(|v| v == "0"));
        if killed { Self::NONE } else { Self::BASE }
    }
}

/// What the pre-pass found for these classes.
#[derive(Debug, Clone, Default)]
pub(crate) struct CovScan {
    /// A compute shader uses derivatives, implicit-LOD sampling or CalculateLOD.
    derivs: bool,
    /// A compute shader uses quad reads or votes.
    quads: bool,
    /// The compute shader's thread IDs are remapped to D3D's 2D quads.
    pub remap: bool,
    /// Pixel shaders: input elements read by GetAttributeAtVertex.
    pub per_vertex: HashSet<u32>,
}

/// D3D12_ANISOTROPIC_FILTERING_BIT of a D3D12_FILTER.
const ANISOTROPIC_BIT: u32 = 0x40;

/// D3D's anisotropic LOD from the texel-space gradient lengths (D3D11 functional spec 7.18.11:
/// the minor axis is stretched by at most n samples). A zero minor axis takes n samples.
const H_LOD_ANISO: &str = "static inline float vmm_lod_aniso(float a, float b, float n) { float mx = max(a, b); float mn = min(a, b); return log2(mx / clamp(ceil(mx / mn), 1.0f, n)); }";

/// The largest thread group D3D allows (numthreads is app-controlled: checked here).
const MAX_GROUP: u64 = 1024;

/// The accessor a `vertex_value` input row ends in (`io.rs`).
pub(super) const FIRST_VERTEX: &str = ".get(vertex_index::first)";

impl Gen<'_> {
    /// Pre-pass over one dx.op call.
    pub(super) fn scan_coverage(&mut self, op: u32, args: &[ValueId]) -> Result<()> {
        let c = self.opts.coverage;
        let compute_like = self.compute_like();
        match (self.kind, op) {
            (
                _,
                ops::DERIV_COARSE_X
                | ops::DERIV_COARSE_Y
                | ops::DERIV_FINE_X
                | ops::DERIV_FINE_Y
                | ops::SAMPLE
                | ops::SAMPLE_BIAS
                | ops::SAMPLE_CMP
                | ops::SAMPLE_CMP_BIAS
                | ops::CALCULATE_LOD,
            ) if compute_like && c.compute_derivatives => self.cov.derivs = true,
            (_, ops::QUAD_READ_LANE_AT | ops::QUAD_OP | ops::QUAD_VOTE) if compute_like => {
                self.cov.quads = true;
            }
            (ShaderKind::Pixel, ops::ATTRIBUTE_AT_VERTEX) if c.per_vertex => {
                let id = self.const_u32(args, 1)?;
                self.cov.per_vertex.insert(id);
            }
            _ => {}
        }
        Ok(())
    }

    /// Compute, mesh and amplification shaders, after the pre-pass: the quad layout. A shader
    /// with derivatives needs D3D's 1D or 2D layout; 2D layouts (and SM 6.6+ quad reads in
    /// one) remap the thread IDs, SV_GroupIndex (`vmm_lt`, which the mesh copy-out and
    /// DispatchMesh also use: a permutation of the group's threads) included. Returns the
    /// remap's entry parameters and prologue lines.
    pub(super) fn compute_quads(&mut self) -> Result<(Vec<String>, Vec<String>)> {
        if !self.compute_like() || !self.opts.coverage.compute_derivatives {
            return Ok((Vec::new(), Vec::new()));
        }
        let sm66 = (self.sh.info.sm_major, self.sh.info.sm_minor) >= (6, 6);
        if !self.cov.derivs && !(self.cov.quads && sm66) {
            return Ok((Vec::new(), Vec::new()));
        }
        let [x, y, z] = self.sh.info.num_threads;
        let total = u64::from(x)
            .saturating_mul(u64::from(y))
            .saturating_mul(u64::from(z));
        if total == 0 || total > MAX_GROUP {
            return malformed("numthreads");
        }
        let one_d = x % 4 == 0 && y == 1 && z == 1;
        let two_d = x % 2 == 0 && y % 2 == 0;
        if one_d || !two_d {
            if !one_d && self.cov.derivs {
                return unsupported(format!(
                    "compute derivatives without a quad layout (numthreads {x}, {y}, {z})"
                ));
            }
            return Ok((Vec::new(), Vec::new()));
        }
        // total <= 1024: every product below fits (u32 and MSL's uint)
        let qw = x / 2;
        let qpp = qw.saturating_mul(y / 2);
        let xy = x.saturating_mul(y);
        self.cov.remap = true;
        let params = vec![
            "uint vmm_hlt [[thread_index_in_threadgroup]]".to_string(),
            "uint3 vmm_gid [[threadgroup_position_in_grid]]".to_string(),
        ];
        let prologue = vec![
            format!(
                "uint3 vmm_gtid; {{ uint vmm_q = vmm_hlt >> 2u; uint vmm_j = vmm_hlt & 3u; uint vmm_s = vmm_q % {qpp}u; vmm_gtid = uint3((vmm_s % {qw}u) * 2u + (vmm_j & 1u), (vmm_s / {qw}u) * 2u + (vmm_j >> 1u), vmm_q / {qpp}u); }}"
            ),
            format!("uint vmm_lt = vmm_gtid.x + vmm_gtid.y * {x}u + vmm_gtid.z * {xy}u;"),
            format!("uint3 vmm_dtid = vmm_gid * uint3({x}u, {y}u, {z}u) + vmm_gtid;"),
        ];
        Ok((params, prologue))
    }

    /// Whether compute derivatives are emitted for this shader (compute, mesh and
    /// amplification: SM 6.6's quad rules cover all three).
    pub(super) fn cs_derivatives(&self) -> bool {
        self.compute_like() && self.opts.coverage.compute_derivatives
    }

    /// A derivative in a compute shader: differences across the lane's quad (coarse: the
    /// quad's upper-left lane against its right / lower neighbour; fine: the lane's own row
    /// or column).
    pub(super) fn cs_deriv(&mut self, op: u32, a: &str) -> String {
        let q = |l: &str| format!("quad_shuffle({a}, ushort({l}))");
        match op {
            ops::DERIV_COARSE_X => format!("({} - {})", q("1"), q("0")),
            ops::DERIV_COARSE_Y => format!("({} - {})", q("2"), q("0")),
            ops::DERIV_FINE_X => {
                self.io_param("ushort vmm_qj [[thread_index_in_quadgroup]]");
                format!("({} - {})", q("vmm_qj | 1"), q("vmm_qj & 2"))
            }
            _ => {
                self.io_param("ushort vmm_qj [[thread_index_in_quadgroup]]");
                format!("({} - {})", q("vmm_qj | 2"), q("vmm_qj & 1"))
            }
        }
    }

    /// The coarse (ddx, ddy) per coordinate component of a compute shader's implicit-LOD
    /// access to a texture of kind `k`.
    fn cs_coord_derivs(&mut self, k: ResKind, c: &[ValueId]) -> Result<(Vec<String>, Vec<String>)> {
        let n = match k {
            ResKind::Texture1D | ResKind::Texture1DArray => 1,
            ResKind::Texture2D | ResKind::Texture2DArray => 2,
            ResKind::Texture3D | ResKind::TextureCube | ResKind::TextureCubeArray => 3,
            k => return unsupported(format!("implicit-derivative sampling of a {k:?}")),
        };
        let (mut dx, mut dy) = (Vec::new(), Vec::new());
        for i in 0..n {
            let v = *c
                .get(i)
                .ok_or_else(|| Error::Malformed("missing coordinate".into()))?;
            if self.is_undef(v) {
                dx.push("0.0f".to_string());
                dy.push("0.0f".to_string());
                continue;
            }
            let a = format!("float({})", self.val(v)?);
            dx.push(self.cs_deriv(ops::DERIV_COARSE_X, &a));
            dy.push(self.cs_deriv(ops::DERIV_COARSE_Y, &a));
        }
        Ok((dx, dy))
    }

    /// The gradient option of a compute shader's implicit-LOD sample of kind `k` at
    /// coordinates `c`, scaled by 2^bias when a bias is given (that moves the LOD by
    /// exactly the bias; D3D clamps it to [-16, 15.99]).
    pub(super) fn cs_gradient(
        &mut self,
        k: ResKind,
        c: &[ValueId],
        bias: Option<ValueId>,
    ) -> Result<String> {
        let (dx, dy) = self.cs_coord_derivs(k, c)?;
        let s = match bias {
            Some(b) => format!(" * exp2(clamp(float({}), -16.0f, 15.99f))", self.val(b)?),
            None => String::new(),
        };
        let (dx, dy) = (dx.join(", "), dy.join(", "));
        Ok(match k {
            ResKind::Texture1D | ResKind::Texture1DArray => {
                format!("gradient2d(float2({dx}, 0.0f){s}, float2({dy}, 0.0f){s})")
            }
            ResKind::Texture2D | ResKind::Texture2DArray => {
                format!("gradient2d(float2({dx}){s}, float2({dy}){s})")
            }
            ResKind::Texture3D => format!("gradient3d(float3({dx}){s}, float3({dy}){s})"),
            _ => format!("gradientcube(float3({dx}){s}, float3({dy}){s})"),
        })
    }

    /// `CalculateLevelOfDetailUnclamped` in a compute shader, from the texel-space gradient
    /// lengths a, b: with a static anisotropic sampler of the root signature (max anisotropy
    /// N), D3D's anisotropic LOD log2(max / min(ceil(max / min), N)); otherwise the isotropic
    /// log2(max(a, b)) (a sampler bound at run time is not visible to the shader: an
    /// anisotropic one gets the isotropic LOD, a gap). The clamped form needs the sampler's
    /// LOD range: refused.
    pub(super) fn cs_calculate_lod(
        &mut self,
        r: Option<ValueId>,
        ty: TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        if self.const_int(argv(args, 6)?) != Some(0) {
            return unsupported("CalculateLevelOfDetail (clamped) in compute shaders");
        }
        let h = self.handle(argv(args, 1)?)?;
        let aniso = self.static_anisotropy(&self.handle(argv(args, 2)?)?.expr);
        let t = h.expr.clone();
        let size = match h.kind {
            ResKind::Texture1D | ResKind::Texture1DArray => format!("float({t}.get_width())"),
            ResKind::Texture2D | ResKind::Texture2DArray => {
                format!("float2({t}.get_width(), {t}.get_height())")
            }
            ResKind::Texture3D => {
                format!("float3({t}.get_width(), {t}.get_height(), {t}.get_depth())")
            }
            k => return unsupported(format!("CalculateLevelOfDetail of a {k:?} in compute")),
        };
        let c = args
            .get(3..6)
            .ok_or_else(|| Error::Malformed("missing dx.op arguments".into()))?;
        let (dx, dy) = self.cs_coord_derivs(h.kind, c)?;
        let n = dx.len();
        let len = |d: &[String]| {
            if n == 1 {
                format!("abs({} * {size})", d.join(", "))
            } else {
                format!("length(float{n}({}) * {size})", d.join(", "))
            }
        };
        let e = match aniso {
            Some(n) => {
                self.helper(H_LOD_ANISO);
                format!("vmm_lod_aniso({}, {}, {n}.0f)", len(&dx), len(&dy))
            }
            None => format!("log2(max({}, {}))", len(&dx), len(&dy)),
        };
        self.assign(r, ty, &e)
    }

    /// The max anisotropy (1-16) of the root signature's static sampler named `expr` when it
    /// filters anisotropically (D3D12_ANISOTROPIC_FILTERING_BIT), else None.
    fn static_anisotropy(&self, expr: &str) -> Option<u32> {
        let super::Binding::Root(l) = &self.opts.binding else {
            return None;
        };
        l.static_samplers
            .iter()
            .filter(|st| super::root::visible(st.visibility, self.kind))
            .find(|st| format!("vmm_ss{}_{}", st.space, st.reg) == expr)
            .and_then(|st| st.desc)
            .filter(|d| d.filter & ANISOTROPIC_BIT != 0)
            .map(|d| d.max_anisotropy.clamp(1, 16))
    }

    /// `QuadAny` (kind 0) / `QuadAll` (kind 1) over the quad's active lanes (a lane that has
    /// returned does not vote, as in D3D).
    pub(super) fn quad_vote(
        &mut self,
        r: Option<ValueId>,
        ty: TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let c = self.val(argv(args, 1)?)?;
        let f = match self.const_int(argv(args, 2)?) {
            Some(0) => "quad_any",
            Some(1) => "quad_all",
            _ => return malformed("quad vote kind"),
        };
        self.assign(r, ty, &format!("{f}(bool({c}))"))
    }

    /// Whether `GatherRaw` can read a texture of component type `c`: 16- and 32-bit
    /// integer views (R16_UINT, R32_UINT); 64-bit ones (R32G32_UINT, a uint64_t result: the
    /// metadata narrows such textures to 32 bits) are refused.
    pub(super) fn gather_raw_ok(&self, c: u32, depth: bool, ty: TypeId) -> Result<()> {
        if let crate::ir::Type::Struct { elems, .. } = self.ty(ty)
            && elems.first().is_some_and(|&e| self.int_width(e) == 64)
        {
            return unsupported("GatherRaw of a 64-bit texture");
        }
        match c {
            comp::U32 | comp::I32 | comp::U16 | comp::I16 if !depth => Ok(()),
            comp::U64 | comp::I64 => unsupported("GatherRaw of a 64-bit texture"),
            _ => unsupported("GatherRaw of a non-integer texture"),
        }
    }

    /// `GetAttributeAtVertex(id, row, col, vertex)`: the element's `vertex_value` read at
    /// vertex 0, 1 or 2 (Metal's first, second, third: the vertices its barycentric x, y, z weigh).
    pub(super) fn attribute_at_vertex(
        &mut self,
        r: Option<ValueId>,
        ty: TypeId,
        args: &[ValueId],
    ) -> Result<()> {
        let id = self.const_u32(args, 1)?;
        if !self.cov.per_vertex.contains(&id) {
            return malformed("GetAttributeAtVertex input");
        }
        let row = match self.const_int(argv(args, 2)?) {
            Some(x) => u32::try_from(x).map_err(|_| Error::Malformed("input row".into()))?,
            None => return unsupported("dynamically indexed inputs"),
        };
        let col = self.const_u32(args, 3)?;
        let e = self.load_input(id, row, col, ty)?;
        if !e.contains(FIRST_VERTEX) {
            return malformed("GetAttributeAtVertex input is not per-vertex");
        }
        // (DXIL validation makes the vertex an immediate)
        let v = match self.const_int(argv(args, 4)?) {
            Some(0) => "first",
            Some(1) => "second",
            Some(2) => "third",
            _ => return malformed("GetAttributeAtVertex vertex index"),
        };
        let expr = e.replace(FIRST_VERTEX, &format!(".get(vertex_index::{v})"));
        self.assign(r, ty, &expr)
    }

    /// A constant dx.op operand that must fit a u32 (an input id, row or column).
    fn const_u32(&self, args: &[ValueId], i: usize) -> Result<u32> {
        args.get(i)
            .and_then(|v| self.const_int(*v))
            .and_then(|x| u32::try_from(x).ok())
            .ok_or_else(|| Error::Malformed("dx.op operand is not a u32 constant".into()))
    }
}
