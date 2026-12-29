//! The A8 border remap (`VMMATE_A8_BORDER`, on unless `=0` since the all-on build; docs/designs/d3d11-a8.md "Border
//! colours on Apple GPUs"). Apple GPUs apply a sampler's border preset to the one stored channel
//! of an A8Unorm texture or view before the alpha swizzle, so Metal's OpaqueBlack reads alpha 0
//! there where D3D11 reads 1 (measured on the M2). OpaqueWhite reads (0, 0, 0, 1), D3D's opaque
//! black exactly and the right alpha for its opaque white.
//!
//! A sampler created with OpaqueBlack and a clamp-to-border address mode gets an OpaqueWhite twin
//! (one more Metal sampler, made at CreateSampler). A draw binds the twin at a sampler slot of a
//! stage only when every texture the stage's shader reads through that slot
//! (`Shader::sample_pairs`, recorded by the DXBC translator) is an A8 view. A slot that also
//! reads another texture keeps the app's border, and the draw counts once in
//! `Stats::a8_border_conflicts`. The pairs are looked at only while a stage has an A8 view and a
//! twin bound (`Bindings::prepare`).

use std::sync::OnceLock;
use vmmate_metal::{AddressMode, BorderColor, SamplerDesc};

/// `VMMATE_A8_BORDER`, read once per process: on unless it is exactly `0`.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::allon::on_value(vmmate_brand::var("VMMATE_A8_BORDER").ok().as_deref())
    })
}

/// The sampler a remapped slot binds instead of `d`: `d` with Metal's OpaqueWhite. None when `d`
/// reads A8 borders right already (transparent black, opaque white, or no border addressing).
pub(crate) fn twin(d: &SamplerDesc) -> Option<SamplerDesc> {
    (d.border == BorderColor::OpaqueBlack && d.address.contains(&AddressMode::ClampToBorderColor))
        .then_some(SamplerDesc {
            border: BorderColor::OpaqueWhite,
            ..*d
        })
}

/// One stage's sampler slots for a draw: `pairs` (texture register, sampler register) as its
/// shader samples them, `twins` the slots whose bound sampler has a twin, `a8` the texture slots
/// holding A8 views. Returns the slots to bind as twins (every texture read through them is an
/// A8 view) and whether a twinned slot also reads another texture (it keeps the app's border).
/// Registers are app-chosen: out-of-range ones (never produced by the translator) count as
/// non-A8 textures and slots without a twin.
pub(crate) fn decide(pairs: &[(u8, u8)], twins: u16, a8: u128) -> (u16, bool) {
    let (mut with_a8, mut with_other) = (0u16, 0u16);
    for &(t, s) in pairs {
        let slot = 1u16.checked_shl(u32::from(s)).unwrap_or(0);
        if a8.checked_shr(u32::from(t)).unwrap_or(0) & 1 != 0 {
            with_a8 |= slot;
        } else {
            with_other |= slot;
        }
    }
    (
        with_a8 & !with_other & twins,
        with_a8 & with_other & twins != 0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(border: BorderColor, address: AddressMode) -> SamplerDesc {
        SamplerDesc {
            border,
            address: [AddressMode::ClampToEdge, address, AddressMode::ClampToEdge],
            ..SamplerDesc::default()
        }
    }

    /// Only opaque black with a border address mode gets a twin, and the twin differs in its
    /// border alone.
    #[test]
    fn only_opaque_black_border_samplers_get_an_opaque_white_twin() {
        let black = desc(BorderColor::OpaqueBlack, AddressMode::ClampToBorderColor);
        assert_eq!(
            twin(&black),
            Some(SamplerDesc {
                border: BorderColor::OpaqueWhite,
                ..black
            })
        );
        for d in [
            desc(
                BorderColor::TransparentBlack,
                AddressMode::ClampToBorderColor,
            ),
            desc(BorderColor::OpaqueWhite, AddressMode::ClampToBorderColor),
            desc(BorderColor::OpaqueBlack, AddressMode::ClampToEdge),
            desc(BorderColor::OpaqueBlack, AddressMode::Repeat),
        ] {
            assert_eq!(twin(&d), None, "{d:?}");
        }
    }

    /// A slot is remapped when every texture it reads is an A8 view and it has a twin; a slot
    /// shared with another texture keeps the app's border and reports the conflict.
    #[test]
    fn a_slot_is_remapped_only_when_every_texture_it_reads_is_a8() {
        // t0 (A8) and t1 (RGBA) through s0, t2 (A8) through s1, t3 (RGBA) through s2
        let pairs = [(0, 0), (1, 0), (2, 1), (3, 2)];
        let a8 = 0b0101;
        assert_eq!(decide(&pairs, 0b111, a8), (0b010, true));
        // s0 without a twin: no conflict to report, s1 still remapped
        assert_eq!(decide(&pairs, 0b110, a8), (0b010, false));
        // no twins at all: nothing changes
        assert_eq!(decide(&pairs, 0, a8), (0, false));
        // every texture A8: every twinned slot remapped
        assert_eq!(decide(&pairs, 0b111, 0b1111), (0b111, false));
        // no A8 view: nothing remapped, no conflict
        assert_eq!(decide(&pairs, 0b111, 0), (0, false));
        // a texture read through two samplers counts for both
        assert_eq!(decide(&[(0, 0), (0, 1)], 0b11, 1), (0b11, false));
        // no pairs (a DXIL shader, or one that only loads): nothing
        assert_eq!(decide(&[], 0b111, a8), (0, false));
    }

    /// App-chosen registers past the binding model cannot shift out of range: a texture past
    /// t127 is not A8, a sampler past s15 names no slot.
    #[test]
    fn out_of_range_registers_never_remap() {
        assert_eq!(decide(&[(200, 0)], 1, u128::MAX), (0, false));
        assert_eq!(decide(&[(0, 16), (0, 255)], u16::MAX, 1), (0, false));
        assert_eq!(decide(&[(127, 15)], 1 << 15, 1 << 127), (1 << 15, false));
    }
}
