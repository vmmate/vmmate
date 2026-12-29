//! The bytes and the plan of a clear.

use vmmate_gpuclear::{
    BufferView, ClearError, ClearPlan, ClearValue, Pattern, ViewFormat, plan_clear,
};

fn uint(dxgi: u32, v: [u32; 4]) -> Vec<u8> {
    Pattern::new(ViewFormat::Typed(dxgi), ClearValue::Uint(v))
        .unwrap()
        .bytes()
        .to_vec()
}

fn float(dxgi: u32, v: [f32; 4]) -> Vec<u8> {
    Pattern::new(ViewFormat::Typed(dxgi), ClearValue::Float(v))
        .unwrap()
        .bytes()
        .to_vec()
}

/// Inputs and results from the public tests of vkd3d-proton (tests/d3d12_clear.c), as the first 32
/// bits of a cleared buffer.
#[test]
fn known_uint_clears() {
    for (dxgi, value, expected) in [
        (41, [0, 0, 0, 0], 0),
        (41, [1, 0, 0, 0], 1),
        (36, [0x1234, 0xabcd, 0, 0], 0xabcd_1234u32),
        (36, [0x10000, 0, 0, 0], 0),
        (12, [0x1234, 0x4567, 0x1234, 0x4567], 0x4567_1234),
        (35, [0x1234, 0xabcd, 0, 0], 0xabcd_1234),
        (54, [0x1234, 0, 0, 0], 0x1234_1234),
        (34, [0x1234, 0xabcd, 0, 0], 0xabcd_1234),
        (62, [0x11, 0x22, 0x33, 0x44], 0x1111_1111),
        (50, [0x11, 0x22, 0x33, 0x44], 0x2211_2211),
        (30, [0x11, 0x22, 0x33, 0x44], 0x4433_2211),
        (30, [0x100, 0, 0, 0], 0),
        (26, [0x7ff, 0x7ff, 0x3ff, 0], 0xffff_ffff),
        (26, [0x7ff, 0, 0x3ff, 0], 0xffc0_07ff),
        (25, [0x1010, 0x1020, 0x1030, 0x41], 0x4300_8010),
        (24, [0x1010, 0x1020, 0x1030, 0x41], 0x4300_8010),
        (67, [1, 2, 3, 4], 0x200c_0401),
        (87, [1, 2, 3, 4], 0x0401_0203),
        (65, [1, 2, 3, 4], 0x0404_0404),
    ] {
        assert_first_word(&uint(dxgi, value), expected, dxgi);
    }
}

/// From the same tests.
#[test]
fn known_float_clears() {
    let e = f32::from_bits(0x3f00_0080);
    for (dxgi, value, expected) in [
        (41, [1.0, 0.0, 0.0, 0.0], 0x3f80_0000u32),
        (35, [e, 1.0, 0.0, 0.0], 0xffff_8000),
        (35, [2.0, 0.0, 0.0, 0.0], 0x0000_ffff),
        (35, [-1.0, 0.0, 0.5, 0.5], 0),
        (34, [0.5, 1.0, 0.0, 0.0], 0x3c00_3800),
        (10, [0.5, 1.0, 0.5, 1.0], 0x3c00_3800),
        (26, [0.5, 1.0, 2.0, 0.0], 0x801e_0380),
        (26, [0.5, 0.0, -1.0, 0.5], 0x0000_0380),
        (26, [f32::MAX, -f32::MAX, f32::MAX, 0.0], 0xf7c0_07bf),
        (
            26,
            [f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, 0.0],
            0xf800_07c0,
        ),
        (
            24,
            [f32::from_bits(0x3f00_2008), 1.0, 0.0, 1.0],
            0xc00f_fe00,
        ),
        (28, [e, 1.0, 0.0, 0.0], 0x0000_ff80),
        (28, [f32::NAN; 4], 0),
        (87, [0.0, 0.0, e, 1.0], 0xff00_0080),
        (65, [0.0, 0.0, 0.0, e], 0x8080_8080),
    ] {
        assert_first_word(&float(dxgi, value), expected, dxgi);
    }
}

fn assert_first_word(element: &[u8], expected: u32, dxgi: u32) {
    let first: Vec<u8> = element.iter().copied().cycle().take(4).collect();
    assert_eq!(first, expected.to_le_bytes(), "format {dxgi}");
}

/// Direct3D's published conversion rules, where the cases above leave something open.
#[test]
fn conversion_rules() {
    // SNORM: -1 is the second lowest number; halves round away from 0
    assert_eq!(
        float(31, [1.0, -1.0, -9.0, f32::NAN]),
        [0x7f, 0x81, 0x81, 0]
    );
    assert_eq!(float(63, [0.5; 4]), [64]);
    assert_eq!(float(63, [-0.5; 4]), [(-64i8) as u8]);
    let half = |v: f32| u16::from_le_bytes(float(54, [v; 4]).try_into().unwrap());
    // towards 0, never up to the next number or to infinity
    assert_eq!(half(1.9999), 0x3fff);
    assert_eq!(half(65535.0), 0x7bff);
    assert_eq!(half(-1e9), 0xfbff);
    assert_eq!(half(f32::NEG_INFINITY), 0xfc00);
    assert_eq!(half(-0.0), 0x8000);
    let nan = half(f32::NAN);
    assert!(nan & 0x7c00 == 0x7c00 && nan & 0x3ff != 0);
    // the small format's own denormals: its smallest number, and just below it
    assert_eq!(half(2f32.powi(-24)), 1);
    assert_eq!(half(2f32.powi(-15)), 0x200);
    assert_eq!(half(2f32.powi(-25)), 0);
    assert_eq!(half(f32::MIN_POSITIVE), 0);
    // a denormal input is 0, with its sign; a NaN keeps its bits in a 32-bit view
    assert_eq!(float(41, [-1e-40; 4]), 0x8000_0000u32.to_le_bytes());
    let nan = f32::from_bits(0x7fc1_2345);
    assert_eq!(float(41, [nan; 4]), 0x7fc1_2345u32.to_le_bytes());
}

/// Every half value that a 32-bit float can hold comes back unchanged.
#[test]
fn every_half_survives() {
    for bits in 0..=u16::MAX {
        let (e, m) = (i32::from(bits >> 10 & 31), f32::from(bits & 0x3ff));
        let size = match e {
            31 => continue,
            0 => m * 2f32.powi(-24),
            _ => (1024.0 + m) * 2f32.powi(e - 25),
        };
        let v = if bits >> 15 == 1 { -size } else { size };
        assert_eq!(float(54, [v; 4]), bits.to_le_bytes(), "{bits:#x}");
    }
}

#[test]
fn raw_and_structured_views_use_the_first_value() {
    for format in [ViewFormat::Raw, ViewFormat::Structured] {
        let p = Pattern::new(format, ClearValue::Uint([0x0102_0304, 5, 6, 7])).unwrap();
        assert_eq!(p.bytes(), [4, 3, 2, 1]);
        assert_eq!(
            Pattern::new(format, ClearValue::Float([0.0; 4])),
            Err(ClearError::FloatOnNonFloat)
        );
    }
}

#[test]
fn formats_that_cannot_be_cleared() {
    // unknown, typeless, sRGB, depth, block compressed, past the end
    for dxgi in [0, 1, 27, 29, 39, 40, 71, 500] {
        assert_eq!(
            Pattern::new(ViewFormat::Typed(dxgi), ClearValue::Uint([0; 4])),
            Err(ClearError::UnsupportedFormat(dxgi))
        );
    }
    assert_eq!(
        Pattern::new(ViewFormat::Typed(42), ClearValue::Float([0.0; 4])),
        Err(ClearError::FloatOnNonFloat)
    );
}

fn plan(dxgi: u32, offset: u64, len: u64, v: u32) -> Result<ClearPlan, ClearError> {
    let format = ViewFormat::Typed(dxgi);
    plan_clear(
        BufferView {
            format,
            offset,
            len,
        },
        4096,
        ClearValue::Uint([v; 4]),
    )
}

#[test]
fn which_path() {
    let fill = |offset, len, byte| Ok(ClearPlan::Fill { offset, len, byte });
    let is_compute = |p| matches!(p, Ok(ClearPlan::Compute { .. }));
    assert_eq!(plan(42, 0, 4096, 0), fill(0, 4096, 0));
    assert_eq!(plan(42, 8, 16, 0x7f7f_7f7f), fill(8, 16, 0x7f));
    assert_eq!(plan(3, 16, 32, u32::MAX), fill(16, 32, 0xff));
    assert_eq!(plan(62, 4, 8, 0xab), fill(4, 8, 0xab));
    assert!(is_compute(plan(42, 0, 16, 0x7f7f_7f7e)));
    assert!(is_compute(plan(62, 1, 8, 0)));
    assert!(is_compute(plan(62, 4, 7, 0)));
    assert!(is_compute(plan(57, 2, 4, 0)));
    assert_eq!(plan(62, 3, 0, 1), Ok(ClearPlan::Nothing));
    assert_eq!(plan(42, 4096, 4, 0), Err(ClearError::OutOfBounds));
    assert_eq!(plan(62, u64::MAX, 2, 0), Err(ClearError::OutOfBounds));
    assert_eq!(plan(42, 0, 6, 0), Err(ClearError::PartialElement));
    assert_eq!(plan(62, 1, 8, 0).unwrap().cleared_bytes(), 8);
    assert_eq!(plan(42, 8, 16, 0).unwrap().cleared_bytes(), 16);
    assert_eq!(plan(42, 8, 16, 0).unwrap().dispatches().count(), 0);
}

/// A clear that needs several dispatches covers the view once, without a gap, and the pattern runs
/// on across the seams.
#[test]
fn a_large_clear_is_split() {
    let (offset, len) = (20, 12 * 300_000_000u64);
    let view = BufferView {
        format: ViewFormat::Typed(7),
        offset,
        len,
    };
    let value = ClearValue::Uint([0x0302_0100, 0x0706_0504, 0x0b0a_0908, 0]);
    let plan = plan_clear(view, 1 << 32, value).unwrap();
    let mut at = offset;
    for d in plan.dispatches() {
        assert!(d.bind_offset.is_multiple_of(16));
        assert_eq!(d.bind_offset + u64::from(d.params.lo), at);
        assert_eq!(d.threads, u64::from(d.params.hi).div_ceil(16));
        let bytes: Vec<u8> = d
            .params
            .pattern
            .iter()
            .flatten()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let first = bytes[d.params.lo as usize % 48];
        assert_eq!(u64::from(first), (at - offset) % 12);
        at = d.bind_offset + u64::from(d.params.hi);
    }
    assert_eq!(at, offset + len);
    assert_eq!(plan.dispatches().count(), 4);
}
