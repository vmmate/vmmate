//! vmmate's Direct2D effects renderer (docs/designs/d2d-effects.md).
//!
//! Wine's d2d1 keeps the Direct2D object model (factories, device contexts, effects,
//! properties, transform graphs); at ID2D1DeviceContext::DrawImage of an effect it flattens
//! the effect graph into the C ABI of [`abi`] and calls [`abi::render`] (exported by
//! vmmate_d3d.dll, the process's Direct3D 11), which plans the graph ([`graph`]), draws it
//! with Direct3D 11 passes (`d3d`, built-in effects as HLSL passes, app pixel shaders as
//! loaded) and returns a texture Wine's d2d1 composites like a bitmap. Off unless
//! VMMATE_D2D=fx or ours; anything unsupported returns E_NOTIMPL and Wine's d2d1 behaves as before.

pub mod builtin;
pub mod cpu;
pub mod graph;
pub mod pool;
pub mod rect;
pub mod shaders;

#[cfg(windows)]
pub mod abi;
#[cfg(windows)]
mod d3d;

/// Whether the renderer is switched on: VMMATE_D2D=fx or ours (Direct2D on vmmate's Direct3D
/// 11, effects included), or 1/on.
pub fn enabled_by(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("fx" | "ours" | "1" | "on"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn switch_values() {
        assert!(super::enabled_by(Some("fx")));
        assert!(super::enabled_by(Some("1")));
        assert!(super::enabled_by(Some("ours")));
        assert!(!super::enabled_by(Some("0")));
        assert!(!super::enabled_by(Some("")));
        assert!(!super::enabled_by(None));
    }
}
