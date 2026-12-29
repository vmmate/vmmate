//! The Direct2D effects entry points (crates/vmmate-d2dfx), exported from this DLL so Wine's
//! d2d1 finds them in the process's Direct3D 11 (GetModuleHandle("vmmate_d3d.dll") /
//! "vmmate_d3d_arm64.dll" + GetProcAddress). Absent (Wine's d3d11) or switched off
//! (VMMATE_D2D unset), d2d1 keeps its own behaviour.

use std::ffi::c_void;
use vmmate_d2dfx::abi::{self, FxGraph, FxTarget};
use vmmate_d2dfx::builtin::Guid;

/// Nonzero when VMMATE_D2D=fx: d2d1 then flattens effect graphs for us.
#[unsafe(no_mangle)]
pub extern "system" fn vmmate_d2dfx_enabled() -> u32 {
    abi::enabled() as u32
}

/// The ABI version of `vmm_fx_graph` this DLL reads.
#[unsafe(no_mangle)]
pub extern "system" fn vmmate_d2dfx_version() -> u32 {
    abi::ABI_VERSION
}

/// ID2D1EffectContext::LoadPixelShader created `ps`: keep its input layout on it.
///
/// # Safety
/// `id` is a GUID, `ps` an ID3D11PixelShader, `code` `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmmate_d2dfx_shader_loaded(
    id: *const Guid,
    ps: *mut c_void,
    code: *const u8,
    size: u32,
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { abi::shader_loaded(id, ps, code, size) }.0
}

/// Draw an effect graph; see vmmate_d2dfx::abi::render.
///
/// # Safety
/// Pointers per the ABI.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn vmmate_d2dfx_render(
    graph: *const FxGraph,
    device: *mut c_void,
    target: *const FxTarget,
    out_tex: *mut *mut c_void,
    out_rect: *mut [i32; 4],
) -> i32 {
    // SAFETY: forwarded caller contract.
    unsafe { abi::render(graph, device, target, out_tex, out_rect) }.0
}

/// A Direct2D device on this Direct3D device is going away.
#[unsafe(no_mangle)]
pub extern "system" fn vmmate_d2dfx_device_released(device: *mut c_void) {
    abi::device_released(device)
}
