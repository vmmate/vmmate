//! Direct3D 9 multisampling rules (block M9, `VMMATE_D3D9_MSAA=1`): what
//! `CheckDeviceMultiSampleType` answers, which sample count a `Create*` or swap chain request
//! becomes, and the RESZ depth-resolve answers.
//!
//! Written from docs/specs/d3d9-tables.md section E. Rules MS-6, MS-7,
//! MS-9 (NONE with any quality), MS-10's HRESULT and MS-11 keep the values that section states
//! until a Windows probe or a board result settles them (section F).

use crate::format::{self, d3dfmt};
use crate::resource::{D3DERR_INVALIDCALL, D3DERR_NOTAVAILABLE};

/// D3DMULTISAMPLE_TYPE values.
pub mod ms {
    pub const NONE: u32 = 0;
    pub const NONMASKABLE: u32 = 1;
    /// D3DMULTISAMPLE_16_SAMPLES: larger types are invalid calls.
    pub const MAX: u32 = 16;
}

/// Sample counts the device offers, bit `n - 1` for `n` samples: 2 and 4 (MS-3).
pub const COUNTS: u32 = 1 << 1 | 1 << 3;

/// `D3DRS_POINTSIZE` value that resolves the bound depth surface into the texture at sampler 0
/// (AMD's RESZ extension, MS-12).
pub const RESZ_CODE: u32 = 0x7fa0_5000;

/// `D3DPRESENTFLAG_LOCKABLE_BACKBUFFER`.
pub const LOCKABLE_BACKBUFFER: u32 = 0x1;

/// `D3DSWAPEFFECT_DISCARD`, the only swap effect a multisampled swap chain may use (MS-10).
const SWAPEFFECT_DISCARD: u32 = 1;

/// Whether a surface of D3DFORMAT `f` may be multisampled (MS-5): the colour render-target,
/// display and depth formats the executor renders to or depth-tests, `NULL` included; not the
/// lockable depth formats, compressed or CPU-only formats, the depth textures shaders read
/// (absent from [`format::info`]) or the 32-bit float colour formats (M1 and M2 cannot resolve
/// them).
pub fn multisamples(f: u32) -> bool {
    let Some(i) = format::info(f) else {
        return false;
    };
    if i.cpu_only || i.is_compressed() {
        return false;
    }
    match f {
        d3dfmt::D16_LOCKABLE
        | d3dfmt::D32F_LOCKABLE
        | d3dfmt::R32F
        | d3dfmt::G32R32F
        | d3dfmt::A32B32G32R32F => false,
        _ => i.render_target || i.depth || format::is_display(f),
    }
}

/// The quality levels of `D3DMULTISAMPLE_NONMASKABLE` (MS-4): one per supported count.
pub fn nonmaskable_levels() -> u32 {
    COUNTS.count_ones()
}

/// The sample count quality `q` of `D3DMULTISAMPLE_NONMASKABLE` selects: the (q+1)-th supported
/// count in ascending order (MS-4); None past the last.
fn nonmaskable_count(q: u32) -> Option<u32> {
    let mut left = q;
    let mut bits = COUNTS;
    while bits != 0 {
        let n = bits.trailing_zeros() + 1;
        if left == 0 {
            return Some(n);
        }
        left -= 1;
        bits &= bits - 1;
    }
    None
}

/// `CheckDeviceMultiSampleType` for format `f` and type `ty`: the quality levels, or the
/// HRESULT (section E.1). `Windowed` does not change the answer (MS-8).
pub fn check_multisample_type(f: u32, ty: u32) -> Result<u32, i32> {
    if ty > ms::MAX || f == d3dfmt::UNKNOWN {
        return Err(D3DERR_INVALIDCALL);
    }
    if ty == ms::NONE {
        return Ok(1);
    }
    if !multisamples(f) {
        return Err(D3DERR_NOTAVAILABLE);
    }
    if ty == ms::NONMASKABLE {
        return Ok(nonmaskable_levels());
    }
    if COUNTS & 1 << (ty - 1) != 0 {
        Ok(1)
    } else {
        Err(D3DERR_NOTAVAILABLE)
    }
}

/// The sample count a resource of format `f` created with (`ty`, `quality`) gets, or the
/// HRESULT (MS-9): what `CheckDeviceMultiSampleType` answers, with a quality below its levels;
/// `D3DMULTISAMPLE_NONE` is one sample whatever the quality.
pub fn samples(f: u32, ty: u32, quality: u32) -> Result<u32, i32> {
    if ty == ms::NONE {
        return Ok(1);
    }
    let levels = check_multisample_type(f, ty).map_err(|_| D3DERR_INVALIDCALL)?;
    if quality >= levels {
        return Err(D3DERR_INVALIDCALL);
    }
    if ty == ms::NONMASKABLE {
        nonmaskable_count(quality).ok_or(D3DERR_INVALIDCALL)
    } else {
        Ok(ty)
    }
}

/// [`samples`] for a swap chain's back buffer, with its presentation `flags` and `swap_effect`
/// (MS-10, MS-11): a multisampled swap chain discards and has no lockable back buffer.
pub fn swap_chain_samples(
    f: u32,
    ty: u32,
    quality: u32,
    flags: u32,
    swap_effect: u32,
) -> Result<u32, i32> {
    if ty != ms::NONE && (swap_effect != SWAPEFFECT_DISCARD || flags & LOCKABLE_BACKBUFFER != 0) {
        return Err(D3DERR_INVALIDCALL);
    }
    samples(f, ty, quality)
}

/// Whether the RESZ resolve writes a texture of format `f` (MS-12; AMD's paper lists these
/// five recipients).
pub fn resz_target(f: u32) -> bool {
    matches!(
        f,
        d3dfmt::INTZ | d3dfmt::DF16 | d3dfmt::DF24 | d3dfmt::D24S8 | d3dfmt::D24X8
    )
}

/// MS-T1 to MS-T16 (docs/specs/d3d9-tables.md E.4). "Check" is [`check_multisample_type`],
/// "create" [`samples`] (a render target or depth surface), a swap chain [`swap_chain_samples`].
#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::d3dfmt as d;

    const INVALIDCALL: Result<u32, i32> = Err(D3DERR_INVALIDCALL);
    const NOTAVAILABLE: Result<u32, i32> = Err(D3DERR_NOTAVAILABLE);

    #[test]
    fn ms_t1_none_has_one_level() {
        assert_eq!(check_multisample_type(d::X8R8G8B8, ms::NONE), Ok(1));
    }

    #[test]
    fn ms_t2_nonmaskable_has_a_level_per_count() {
        assert_eq!(check_multisample_type(d::X8R8G8B8, ms::NONMASKABLE), Ok(2));
        assert_eq!(nonmaskable_levels(), 2);
    }

    #[test]
    fn ms_t3_two_and_four_samples() {
        assert_eq!(check_multisample_type(d::X8R8G8B8, 2), Ok(1));
        assert_eq!(check_multisample_type(d::X8R8G8B8, 4), Ok(1));
    }

    #[test]
    fn ms_t4_other_counts_are_not_available() {
        for n in [3, 5, 6, 7, 8, 9, 15, 16] {
            assert_eq!(check_multisample_type(d::A8R8G8B8, n), NOTAVAILABLE, "{n}");
        }
    }

    #[test]
    fn ms_t5_types_past_sixteen_are_invalid() {
        assert_eq!(check_multisample_type(d::X8R8G8B8, 17), INVALIDCALL);
        assert_eq!(check_multisample_type(d::X8R8G8B8, 65536), INVALIDCALL);
    }

    #[test]
    fn ms_t6_compressed_is_not_available() {
        assert_eq!(check_multisample_type(d::DXT5, 2), NOTAVAILABLE);
    }

    #[test]
    fn ms_t7_formats_that_multisample() {
        for f in [
            d::A8R8G8B8,
            d::X8R8G8B8,
            d::R5G6B5,
            d::A16B16G16R16F,
            d::D24S8,
            d::D24X8,
            d::D16,
            d::D32,
            d::NULL,
        ] {
            assert!(multisamples(f), "{f:#x}");
            assert_eq!(check_multisample_type(f, 4), Ok(1), "{f:#x}");
        }
    }

    #[test]
    fn ms_t8_formats_that_do_not() {
        for f in [
            d::D16_LOCKABLE,
            d::D32F_LOCKABLE,
            d::DXT1,
            d::DXT3,
            d::YUY2,
            d::ATI2,
            d::INTZ,
            d::DF16,
            d::DF24,
            d::RESZ,
            d::R32F,
            d::G32R32F,
            d::A32B32G32R32F,
            d::L8,
            d::P8,
            d::V8U8,
            65536,
        ] {
            assert!(!multisamples(f), "{f:#x}");
            assert_eq!(check_multisample_type(f, 2), NOTAVAILABLE, "{f:#x}");
            assert_eq!(samples(f, 2, 0), INVALIDCALL, "{f:#x}");
        }
    }

    #[test]
    fn ms_t9_none_is_one_sample_at_any_quality() {
        assert_eq!(samples(d::X8R8G8B8, ms::NONE, 0), Ok(1));
        assert_eq!(samples(d::X8R8G8B8, ms::NONE, 7), Ok(1));
    }

    #[test]
    fn ms_t10_nonmaskable_qualities_select_ascending_counts() {
        assert_eq!(samples(d::X8R8G8B8, ms::NONMASKABLE, 0), Ok(2));
        assert_eq!(samples(d::X8R8G8B8, ms::NONMASKABLE, 1), Ok(4));
    }

    #[test]
    fn ms_t11_invalid_creates() {
        for (ty, q) in [
            (ms::NONMASKABLE, 2),
            (ms::NONMASKABLE, u32::MAX),
            (2, 1),
            (15, 0),
            (8, 0),
            (17, 0),
            (u32::MAX, 0),
        ] {
            assert_eq!(samples(d::X8R8G8B8, ty, q), INVALIDCALL, "({ty}, {q})");
        }
    }

    #[test]
    fn ms_t12_counted_creates() {
        assert_eq!(samples(d::X8R8G8B8, 2, 0), Ok(2));
        assert_eq!(samples(d::X8R8G8B8, 4, 0), Ok(4));
        assert_eq!(samples(d::D24S8, 4, 0), Ok(4));
    }

    #[test]
    fn ms_t13_check_and_create_agree() {
        for f in [d::A8R8G8B8, d::D24S8, d::DXT1] {
            for ty in 0..=17 {
                match check_multisample_type(f, ty) {
                    Ok(levels) => {
                        for q in 0..levels {
                            assert!(samples(f, ty, q).is_ok(), "{f:#x} ({ty}, {q})");
                        }
                        if ty != ms::NONE {
                            assert_eq!(samples(f, ty, levels), INVALIDCALL, "{f:#x} {ty}");
                        }
                    }
                    Err(_) => assert_eq!(samples(f, ty, 0), INVALIDCALL, "{f:#x} {ty}"),
                }
            }
        }
    }

    #[test]
    fn ms_t14_discard_swap_chain_multisamples() {
        assert_eq!(swap_chain_samples(d::A8R8G8B8, 2, 0, 0, 1), Ok(2));
    }

    #[test]
    fn ms_t15_other_swap_effects_refuse_multisampling() {
        for effect in [2, 3, 5] {
            for ty in [4, ms::NONMASKABLE] {
                assert_eq!(
                    swap_chain_samples(d::A8R8G8B8, ty, 0, 0, effect),
                    INVALIDCALL,
                    "effect {effect} type {ty}"
                );
            }
            assert_eq!(
                swap_chain_samples(d::A8R8G8B8, ms::NONE, 0, 0, effect),
                Ok(1)
            );
        }
    }

    #[test]
    fn ms_t16_lockable_back_buffer() {
        assert_eq!(
            swap_chain_samples(d::A8R8G8B8, ms::NONE, 0, LOCKABLE_BACKBUFFER, 1),
            Ok(1)
        );
        // MS-11, unconfirmed, value retained: a multisampled lockable back buffer is refused
        assert_eq!(
            swap_chain_samples(d::A8R8G8B8, 2, 0, LOCKABLE_BACKBUFFER, 1),
            INVALIDCALL
        );
    }

    /// MS-6 and MS-7's retained answers and MS-12's recipients.
    #[test]
    fn retained_answers_and_resz_targets() {
        assert_eq!(check_multisample_type(d::UNKNOWN, ms::NONE), INVALIDCALL);
        assert_eq!(check_multisample_type(65536, ms::NONE), Ok(1));
        for f in [d::INTZ, d::DF16, d::DF24, d::D24S8, d::D24X8] {
            assert!(resz_target(f), "{f:#x}");
        }
        for f in [d::D16, d::D32, d::A8R8G8B8, d::RESZ, d::UNKNOWN] {
            assert!(!resz_target(f), "{f:#x}");
        }
    }
}
