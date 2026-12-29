//! D3D9 shader bytecode (vs_1_1..vs_3_0, ps_1_0..ps_3_0) -> DXBC SM5.
//!
//! [`parse`] decodes the token stream into a [`Program`]; [`translate_vs`] /
//! [`translate_ps`] produce a DXBC container (ISGN/OSGN/SHEX) per variant that VMMate's
//! executor translates to MSL like any Direct3D 11 shader, plus the [`ShaderInfo`] the
//! device binds resources from. The conventions (constant buffer slots, sampler
//! mapping, linkage by semantic, the legacy vs_1/2 output set, the half-pixel position
//! fixup, alpha test and fog variants) are defined in [`crate::abi`].
//!
//! What maps where:
//! - D3D9 arithmetic follows the D3D9 rules, not the DXBC ones: `rsq`/`log` of |x|,
//!   `rcp`/`rsq`/`log`/`logp` of zero return `±FLT_MAX` (finite, so `0 * rsq(0) == 0`),
//!   `pow(|x|, y)`, scalar ops read the `.w` lane of an unreplicated swizzle, `sincos`
//!   writes cos to x and sin to y, `cmp`/`cnd`, `lit`, `dst`, `crs`, `nrm`, `sgn`,
//!   `lrp`, `dp2add`, `expp`/`logp` (vs_1_1 forms), `mova` (round to nearest; vs_1_1
//!   `mov a0` floors) and the `m#x#` macros expand to DXBC sequences.
//! - Source modifiers DXBC lacks (bias, bx2, complement, x2) are computed into a scratch
//!   temp; neg/abs are DXBC operand modifiers. `_sat` is the DXBC saturate; ps_1_x
//!   shifts multiply; `_pp` is ignored; `_centroid` selects centroid interpolation.
//! - Control flow and subroutines: see [`translate`]'s module docs. ps_1_x texture ops:
//!   see `ps1`.
//!
//! Not implemented (Error::Unsupported): `texm3x3diff`; ps_1_0..1_3 projected `tex`
//! (D3DTTFF_PROJECTED is texture-stage state, not part of [`PsVariant`]); shader models
//! other than 1_x/2_0/2_x/3_0 (e.g. `_sw`).

mod emit;
mod parse;
mod ps1;
mod token;
mod translate;

pub use parse::{Program, measure, parse};

use crate::abi::{PackedInputs, PsVariant, ShaderInfo, VsVariant};
use std::fmt;

/// A shader that cannot be translated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a valid D3D9 shader token stream (or a register/opcode invalid for its version).
    Malformed(String),
    /// Valid, but not implemented.
    Unsupported(String),
    /// translate_vs on a pixel shader or the reverse.
    WrongStage,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Malformed(m) => write!(f, "malformed D3D9 shader: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported D3D9 shader feature: {m}"),
            Error::WrongStage => write!(f, "shader stage mismatch"),
        }
    }
}

impl std::error::Error for Error {}

impl Program {
    /// What the device needs to know about the shader (its default variant). For a
    /// shader the translator rejects, the version and declared inputs only.
    pub fn info(&self) -> ShaderInfo {
        let r = if self.vertex {
            translate::translate(
                self,
                translate::Variant::Vs(&VsVariant::default(), PackedInputs::default()),
            )
        } else {
            translate::translate(self, translate::Variant::Ps(&PsVariant::default()))
        };
        match r {
            Ok((_, info)) => info,
            Err(_) => ShaderInfo {
                vertex: self.vertex,
                major: self.major,
                minor: self.minor,
                ..Default::default()
            },
        }
    }
}

/// Translate a vertex shader: a DXBC SM5 container and its [`ShaderInfo`].
pub fn translate_vs(p: &Program, v: &VsVariant) -> Result<(Vec<u8>, ShaderInfo), Error> {
    translate_vs_packed(p, v, PackedInputs::default())
}

/// [`translate_vs`] for a declaration with packed 10:10:10 elements (UDEC3, DEC3N): the
/// inputs `packed` names read their 32-bit word and unpack it at entry.
pub fn translate_vs_packed(
    p: &Program,
    v: &VsVariant,
    packed: PackedInputs,
) -> Result<(Vec<u8>, ShaderInfo), Error> {
    if !p.vertex {
        return Err(Error::WrongStage);
    }
    translate::translate(p, translate::Variant::Vs(v, packed))
}

/// Translate a pixel shader: a DXBC SM5 container and its [`ShaderInfo`].
pub fn translate_ps(p: &Program, v: &PsVariant) -> Result<(Vec<u8>, ShaderInfo), Error> {
    if p.vertex {
        return Err(Error::WrongStage);
    }
    translate::translate(p, translate::Variant::Ps(v))
}

#[cfg(test)]
mod tests;
