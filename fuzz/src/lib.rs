//! Helpers shared by the fuzz targets. fix_dxbc, d3d9_variants, d3d9_run and tokens are the
//! crates' own fuzz helpers (crates/vmmate-dxbc and crates/vmmate-d3d9 tests/fuzz_bodies/common.rs),
//! which their i686 drivers (tests/fuzz32.rs) include too.

use vmmate_dxbc::msl::{ComponentType, Options};

include!("../../crates/vmmate-dxbc/tests/fuzz_bodies/common.rs");
include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/common.rs");

/// DXBC -> MSL translation options from 16 bytes of entropy.
pub fn dxbc_options(e: &[u8; 16]) -> Options {
    let mut o = Options {
        point_size: e[0] & 1 != 0,
        sample_mask: (e[0] & 2 != 0).then(|| u32::from_le_bytes([e[1], e[2], e[3], e[4]])),
        dual_source: e[0] & 4 != 0,
        z_bias: e[0] & 8 != 0,
        append_consume: e[0] & 32 != 0,
        ..Options::default()
    };
    if e[0] & 16 != 0 {
        for (i, t) in o.input_types.iter_mut().enumerate() {
            let k = (e[5 + i % 11] >> (i / 11 * 2)) & 3;
            *t = match k {
                1 => Some(ComponentType::Float),
                2 => Some(ComponentType::Uint),
                3 => Some(ComponentType::Sint),
                _ => None,
            };
        }
    }
    o
}
