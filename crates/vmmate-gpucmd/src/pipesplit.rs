//! Which parts of a render pipeline a Metal 4 compiler can leave open (docs/designs/zero-stutter.md, SP1b).
//!
//! An MTL4Compiler builds one unspecialised render pipeline per shader part and specialises it per
//! output state: colour attachment formats, blending and write masks (`MTLPixelFormatUnspecialized`,
//! `MTLColorWriteMaskUnspecialized`, `MTL4BlendStateUnspecialized`). The depth format is no part of a
//! Metal 4 pipeline at all. What stays in the shader part from the output state is what selects the
//! functions or the attachment set: the colour slots in use, the dual-source fragment variant (an
//! SRC1 factor on target 0), the A8-as-R8 fragment variant (`cmd::blend_ext::ALPHA_TO_RED`), and
//! the drop-depth fragment variant (pixel shader writes depth with no depth attachment bound).
//! Pure, so the rules are tested on every host; the executor (vmmate-gpu pipeline.rs) builds its
//! unspecialised key from them.

use crate::cmd::blend_ext::ALPHA_TO_RED;
use crate::manifest::{Blend, COLOR_SLOTS};

/// MTLBlendFactor numbers of the second blend source (Source1Color, OneMinusSource1Color,
/// Source1Alpha, OneMinusSource1Alpha).
const SOURCE1_FACTORS: core::ops::RangeInclusive<u8> = 15..=18;

/// The output-state facts a Metal 4 pipeline cannot leave open: an unspecialised pipeline built
/// for one value serves only keys with the same value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FixedOutputs {
    /// Bit i: colour attachment i has a format (an attachment set is no specialisable state).
    pub used: u8,
    /// Target 0 blends with the pixel shader's second output (the dual-source fragment variant).
    pub dual_source: bool,
    /// Bit i: target i is an A8 view stored as R8 and the pixel shader writes it (the fragment
    /// variant moving alpha into red).
    pub alpha_to_red: u8,
    /// The pixel shader writes depth and the pass has no depth attachment (the fragment variant
    /// omitting `[[depth(...)]]`, so a Metal 4 base built without depth is never reused with a
    /// DSV and vice versa).
    pub drop_depth: bool,
}

/// The fixed part of a pipeline's output state: `colors` are MTLPixelFormat numbers (0 = no
/// attachment), `blend` the resolved blend state, `integer` bit i set when attachment i has an
/// integer format (never blended, as D3D ignores blending there), `ps_outputs` the pixel
/// shader's SV_Target bits (None without a pixel shader: no fragment variant then), `drop_depth`
/// true only when the pixel shader writes depth and the pass has no depth attachment.
pub fn fixed_outputs(
    colors: &[u16; COLOR_SLOTS],
    blend: &[Blend; COLOR_SLOTS],
    integer: u8,
    ps_outputs: Option<u8>,
    drop_depth: bool,
) -> FixedOutputs {
    let mut used = 0u8;
    let mut alpha_to_red = 0u8;
    for (i, (c, b)) in colors.iter().zip(blend).enumerate() {
        if *c != 0 {
            used |= 1 << i;
        }
        if b.write_mask & ALPHA_TO_RED != 0 {
            alpha_to_red |= 1 << i;
        }
    }
    // target 0 blends only when it is written (an unwritten attachment keeps its contents) and
    // not an integer format
    let b0 = &blend[0];
    let dual_source = b0.on
        && integer & 1 == 0
        && ps_outputs.is_none_or(|o| o & 1 != 0)
        && [b0.factors[0], b0.factors[1], b0.factors[3], b0.factors[4]]
            .iter()
            .any(|f| SOURCE1_FACTORS.contains(f));
    FixedOutputs {
        used,
        dual_source,
        alpha_to_red: alpha_to_red & ps_outputs.unwrap_or(0),
        drop_depth: drop_depth && ps_outputs.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA8: u16 = 70;
    const BGRA8: u16 = 80;
    const RGBA16F: u16 = 115;

    fn alpha_blend() -> Blend {
        // SourceAlpha, OneMinusSourceAlpha, Add; One, OneMinusSourceAlpha, Add
        Blend {
            on: true,
            factors: [4, 5, 0, 1, 5, 0],
            write_mask: 0xf,
        }
    }

    fn opaque(mask: u8) -> Blend {
        Blend {
            on: false,
            factors: [0; 6],
            write_mask: mask,
        }
    }

    #[test]
    fn formats_blending_and_write_masks_are_not_fixed() {
        let mut colors = [0u16; COLOR_SLOTS];
        colors[0] = RGBA8;
        let mut blend = [Blend::default(); COLOR_SLOTS];
        blend[0] = opaque(0xf);
        let a = fixed_outputs(&colors, &blend, 0, Some(1), false);
        colors[0] = BGRA8;
        blend[0] = alpha_blend();
        let b = fixed_outputs(&colors, &blend, 0, Some(1), false);
        colors[0] = RGBA16F;
        blend[0] = opaque(0b0101);
        let c = fixed_outputs(&colors, &blend, 0, Some(1), false);
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(
            a,
            FixedOutputs {
                used: 1,
                dual_source: false,
                alpha_to_red: 0,
                drop_depth: false,
            }
        );
    }

    #[test]
    fn the_attachment_set_is_fixed() {
        let blend = [Blend::default(); COLOR_SLOTS];
        let mut colors = [0u16; COLOR_SLOTS];
        colors[0] = RGBA8;
        colors[2] = RGBA8;
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0xff), false).used,
            0b101
        );
        colors[1] = RGBA16F;
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0xff), false).used,
            0b111
        );
        assert_eq!(
            fixed_outputs(&[0; COLOR_SLOTS], &blend, 0, Some(0xff), false).used,
            0
        );
        colors = [BGRA8; COLOR_SLOTS];
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0xff), false).used,
            0xff
        );
    }

    #[test]
    fn a_second_source_factor_on_target_0_selects_the_dual_source_variant() {
        let colors = [RGBA8, 0, 0, 0, 0, 0, 0, 0];
        for slot in [0usize, 1, 3, 4] {
            for f in 15..=18u8 {
                let mut b = alpha_blend();
                b.factors[slot] = f;
                let mut blend = [Blend::default(); COLOR_SLOTS];
                blend[0] = b;
                assert!(
                    fixed_outputs(&colors, &blend, 0, Some(1), false).dual_source,
                    "factor {slot} = {f}"
                );
                // the operations (slots 2 and 5) are no factors
                blend[0].on = false;
                assert!(
                    !fixed_outputs(&colors, &blend, 0, Some(1), false).dual_source,
                    "off: {slot} = {f}"
                );
            }
        }
        for op in 15..=18u8 {
            let mut b = alpha_blend();
            b.factors[2] = op;
            b.factors[5] = op;
            let mut blend = [Blend::default(); COLOR_SLOTS];
            blend[0] = b;
            assert!(
                !fixed_outputs(&colors, &blend, 0, Some(1), false).dual_source,
                "op {op}"
            );
        }
        // every other factor, and SRC1 factors on another target, keep the plain variant
        for f in (0..15u8).chain(19..=255) {
            let mut b = alpha_blend();
            b.factors = [f, f, 0, f, f, 0];
            let mut blend = [Blend::default(); COLOR_SLOTS];
            blend[0] = b;
            assert!(
                !fixed_outputs(&colors, &blend, 0, Some(1), false).dual_source,
                "factor {f}"
            );
        }
        let mut blend = [Blend::default(); COLOR_SLOTS];
        let mut b = alpha_blend();
        b.factors[0] = 15;
        blend[1] = b;
        assert!(
            !fixed_outputs(&[RGBA8, RGBA8, 0, 0, 0, 0, 0, 0], &blend, 0, Some(3), false)
                .dual_source
        );
    }

    #[test]
    fn an_integer_or_unwritten_target_0_is_never_dual_source() {
        let colors = [RGBA8, 0, 0, 0, 0, 0, 0, 0];
        let mut blend = [Blend::default(); COLOR_SLOTS];
        let mut b = alpha_blend();
        b.factors[1] = 16;
        blend[0] = b;
        assert!(fixed_outputs(&colors, &blend, 0, Some(1), false).dual_source);
        assert!(
            fixed_outputs(&colors, &blend, 0b10, Some(1), false).dual_source,
            "another target integer"
        );
        assert!(
            !fixed_outputs(&colors, &blend, 1, Some(1), false).dual_source,
            "integer target 0"
        );
        assert!(
            !fixed_outputs(&colors, &blend, 0, Some(0b10), false).dual_source,
            "target 0 unwritten"
        );
        // no pixel shader: no fragment variant, A8-as-R8 off
        assert!(fixed_outputs(&colors, &blend, 0, None, false).dual_source);
        let mut a8 = [Blend::default(); COLOR_SLOTS];
        a8[0].write_mask = ALPHA_TO_RED | 0xf;
        assert_eq!(fixed_outputs(&colors, &a8, 0, None, false).alpha_to_red, 0);
    }

    #[test]
    fn alpha_to_red_counts_only_targets_the_pixel_shader_writes() {
        let colors = [RGBA8; COLOR_SLOTS];
        let mut blend = [opaque(0xf); COLOR_SLOTS];
        blend[1] = opaque(0xf | ALPHA_TO_RED);
        blend[6] = opaque(ALPHA_TO_RED);
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0xff), false).alpha_to_red,
            0b0100_0010
        );
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0b0000_0010), false).alpha_to_red,
            0b10
        );
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, None, false).alpha_to_red,
            0
        );
        // the rest of the write mask is specialisable
        blend[1] = opaque(0b0001 | ALPHA_TO_RED);
        assert_eq!(
            fixed_outputs(&colors, &blend, 0, Some(0xff), false).alpha_to_red,
            0b0100_0010
        );
    }

    #[test]
    fn drop_depth_separates_fixed_outputs() {
        let colors = [RGBA8, 0, 0, 0, 0, 0, 0, 0];
        let blend = [opaque(0xf); COLOR_SLOTS];
        let with_dsv = fixed_outputs(&colors, &blend, 0, Some(1), false);
        let without_dsv = fixed_outputs(&colors, &blend, 0, Some(1), true);
        assert!(!with_dsv.drop_depth);
        assert!(without_dsv.drop_depth);
        assert_ne!(with_dsv, without_dsv);
        // no pixel shader: no fragment variant to drop depth from
        assert!(!fixed_outputs(&colors, &blend, 0, None, true).drop_depth);
    }
}
