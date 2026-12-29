//! The immediate context's hold slots in the recorder's [crate::recorder::Holds]: the same layout
//! as com.rs's `hold` module, holding table handles where the i686 front holds COM pointers.

use vmmate_gpucmd::cmd::{ShaderStage, limits};

const STAGES: usize = 6;
pub const VB: usize = 0;
pub const IB: usize = 16;
pub const LAYOUT: usize = 17;
/// + stage
pub const SHADER: usize = 18;
pub const BLEND: usize = SHADER + STAGES;
pub const DEPTH: usize = BLEND + 1;
pub const RAST: usize = DEPTH + 1;
pub const RTV: usize = RAST + 1;
pub const DSV: usize = RTV + limits::RENDER_TARGETS as usize;
/// + stage * 14 + slot
pub const CB: usize = DSV + 1;
/// + stage * 16 + slot
pub const SAMPLER: usize = CB + STAGES * limits::CONSTANT_BUFFERS as usize;
/// + stage * 128 + slot
pub const SRV: usize = SAMPLER + STAGES * limits::SAMPLERS as usize;
/// Pixel-stage UAVs (OMSetRenderTargetsAndUnorderedAccessViews), + slot.
pub const PS_UAV: usize = SRV + STAGES * limits::SHADER_RESOURCES as usize;
/// Compute-stage UAVs, + slot.
pub const CS_UAV: usize = PS_UAV + limits::UAVS as usize;
/// Stream-output targets, + slot.
pub const SO: usize = CS_UAV + limits::UAVS as usize;
pub const COUNT: usize = SO + 4;

/// Index of the per-stage hold tables (the wire stage number, 0..6).
pub fn stage_slot(s: ShaderStage) -> usize {
    s as usize
}
