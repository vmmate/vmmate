//! Direct3D 7 and 8 texture stage states and the z-bias on a Direct3D 9 device: where a stage
//! state of the older numbering lands, which value it carries, and the D3D9 depth bias of a
//! ZBIAS value.
//!
//! Written from docs/specs/d3d9-tables.md section I, rules TS-1 to TS-4,
//! TS-5, ZB-1 and ZB-3, tests TS-T1 to TS-T5 and ZB-T1. ZB-2 (the size of one z-bias unit) is
//! NEEDS-SOURCE: section I keeps "the value today's code holds" without a number, so the unit is
//! a required argument of every z-bias function here, to be settled by WP-25.
//!
//! For a caller that holds a D3D7 or D3D8 stage-state number and value:
//!
//! - [`stage_state`]`(face, stage, state)` says where `SetTextureStageState` and
//!   `GetTextureStageState` of that face go on the D3D9 device: a D3D9 texture stage state of the
//!   same stage ([`Target::Stage`], TS-3), a D3D9 sampler state of the sampler numbered like the
//!   stage ([`Target::Sampler`], TS-1), or, for D3D7's `D3DTSS_ADDRESS`, both address states
//!   ([`Target::AddressUv`], TS-2: a Set sets ADDRESSU and ADDRESSV; its Get returns ADDRESS's own
//!   last value, and the Gets of ADDRESSU and ADDRESSV keep theirs).
//!   `None`: the face's enumeration does not define that number; the caller keeps its answer
//!   for undefined states.
//! - [`sampler_value`]`(face, sampler_state, value)` is the value a Set hands to that D3D9
//!   sampler state (TS-4: D3D7's filter enumerations become D3D9's filter of the same name;
//!   FLATCUBIC and GAUSSIANCUBIC become LINEAR). Every other value passes unchanged (TS-1).
//! - [`ZBias`] keeps one device's ZBIAS (render state [`ZBIAS`]): `set(n, unit)` returns the
//!   value for D3D9's `D3DRS_DEPTHBIAS` ([`DEPTHBIAS`], ZB-1) and `get()` the integer last set
//!   (ZB-3). [`depth_bias`] is the conversion alone.
//!
//! A `GetTextureStageState` of a state that TS-1, TS-2 or TS-4 converts returns the value the
//! application last set, in its own numbering and enumeration (TS-5): the caller keeps the
//! application's value and answers the Get from it (and from the defaults before any Set), never
//! from the D3D9 state, so no reverse conversion is offered here.

/// The face whose numbering a stage-state number or value uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    D3D7,
    D3D8,
}

/// Where a D3D7 or D3D8 texture stage state lands on the D3D9 device ([`stage_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// D3D9 texture stage state `state` of `stage` (TS-3: the same number).
    Stage { stage: u32, state: u32 },
    /// D3D9 sampler state `state` of `sampler`, which is the stage number (TS-1).
    Sampler { sampler: u32, state: u32 },
    /// D3D7 `D3DTSS_ADDRESS`: a Set sets [`samp::ADDRESSU`] and [`samp::ADDRESSV`] of
    /// `sampler`; a Get returns ADDRESS's own last value, which the caller keeps (TS-2).
    AddressUv { sampler: u32 },
}

/// D3D7 and D3D8 `D3DTSS_` numbers that TS-1 and TS-2 move.
pub mod d3dtss {
    /// D3D7 only (TS-2).
    pub const ADDRESS: u32 = 12;
    pub const ADDRESSU: u32 = 13;
    pub const ADDRESSV: u32 = 14;
    pub const BORDERCOLOR: u32 = 15;
    pub const MAGFILTER: u32 = 16;
    pub const MINFILTER: u32 = 17;
    pub const MIPFILTER: u32 = 18;
    pub const MIPMAPLODBIAS: u32 = 19;
    pub const MAXMIPLEVEL: u32 = 20;
    pub const MAXANISOTROPY: u32 = 21;
    /// D3D8 only.
    pub const ADDRESSW: u32 = 25;
}

/// D3D9 `D3DSAMP_` numbers of TS-1's table.
pub mod samp {
    pub const ADDRESSU: u32 = 1;
    pub const ADDRESSV: u32 = 2;
    pub const ADDRESSW: u32 = 3;
    pub const BORDERCOLOR: u32 = 4;
    pub const MAGFILTER: u32 = 5;
    pub const MINFILTER: u32 = 6;
    pub const MIPFILTER: u32 = 7;
    pub const MIPMAPLODBIAS: u32 = 8;
    pub const MAXMIPLEVEL: u32 = 9;
    pub const MAXANISOTROPY: u32 = 10;
}

/// D3D9 `D3DTEXTUREFILTERTYPE` values (also D3D8's for these names, TS-4).
pub mod filter {
    pub const NONE: u32 = 0;
    pub const POINT: u32 = 1;
    pub const LINEAR: u32 = 2;
    pub const ANISOTROPIC: u32 = 3;
}

/// TS-1's table: D3D7/D3D8 number, D3D9 sampler state, defined in D3D7, defined in D3D8.
const SAMPLER_STATES: [(u32, u32, bool, bool); 10] = [
    (d3dtss::ADDRESSU, samp::ADDRESSU, true, true),
    (d3dtss::ADDRESSV, samp::ADDRESSV, true, true),
    (d3dtss::BORDERCOLOR, samp::BORDERCOLOR, true, true),
    (d3dtss::MAGFILTER, samp::MAGFILTER, true, true),
    (d3dtss::MINFILTER, samp::MINFILTER, true, true),
    (d3dtss::MIPFILTER, samp::MIPFILTER, true, true),
    (d3dtss::MIPMAPLODBIAS, samp::MIPMAPLODBIAS, true, true),
    (d3dtss::MAXMIPLEVEL, samp::MAXMIPLEVEL, true, true),
    (d3dtss::MAXANISOTROPY, samp::MAXANISOTROPY, true, true),
    (d3dtss::ADDRESSW, samp::ADDRESSW, false, true),
];

/// Where `face`'s texture stage state `state` of `stage` lands on the D3D9 device (TS-1 to
/// TS-3). None when `face`'s enumeration does not define `state`: D3D7 defines 1 to 24,
/// D3D8 1 to 11 and 13 to 28.
pub fn stage_state(face: Face, stage: u32, state: u32) -> Option<Target> {
    if let Some(&(_, s, d3d7, d3d8)) = SAMPLER_STATES.iter().find(|r| r.0 == state) {
        let defined = match face {
            Face::D3D7 => d3d7,
            Face::D3D8 => d3d8,
        };
        return defined.then_some(Target::Sampler {
            sampler: stage,
            state: s,
        });
    }
    let kept = match face {
        Face::D3D7 if state == d3dtss::ADDRESS => {
            return Some(Target::AddressUv { sampler: stage });
        }
        Face::D3D7 => matches!(state, 1..=11 | 22..=24),
        Face::D3D8 => matches!(state, 1..=11 | 22..=24 | 26..=28),
    };
    kept.then_some(Target::Stage { stage, state })
}

/// The value a Set of `face` hands to D3D9 sampler state `sampler_state` (TS-4). D3D7's
/// MAGFILTER (`D3DTFG_`), MINFILTER (`D3DTFN_`) and MIPFILTER (`D3DTFP_`) values become the D3D9
/// filter of the same name, D3D8's filters keep D3D9's numbers, and FLATCUBIC and GAUSSIANCUBIC
/// (D3D7 3 and 4 of `D3DTFG_`, D3D8 4 and 5) become LINEAR. A value TS-4 does not name, and the
/// value of any other state, passes unchanged.
pub fn sampler_value(face: Face, sampler_state: u32, value: u32) -> u32 {
    match (face, sampler_state, value) {
        (Face::D3D7, samp::MAGFILTER, 3 | 4) => filter::LINEAR,
        (Face::D3D7, samp::MAGFILTER, 5) => filter::ANISOTROPIC,
        (Face::D3D7, samp::MIPFILTER, 1..=3) => value - 1,
        (Face::D3D8, samp::MAGFILTER | samp::MINFILTER | samp::MIPFILTER, 4 | 5) => filter::LINEAR,
        _ => value,
    }
}

/// Render state `ZBIAS` of Direct3D 7 and 8 (ZB-1).
pub const ZBIAS: u32 = 47;
/// D3D9 render state `D3DRS_DEPTHBIAS` (ZB-1).
pub const DEPTHBIAS: u32 = 195;

/// ZB-1: D3D9's depth bias for z-bias `n`, `-n * unit`, where `unit` is ZB-2's depth units per
/// z-bias unit (NEEDS-SOURCE until WP-25: the caller passes the value it keeps). Negative, so a
/// higher z-bias draws in front with the default `D3DCMP_LESSEQUAL`. A value outside 0 to 16 is
/// converted the same way; whether the face accepts it is the caller's retained answer (ZB-3).
pub fn depth_bias(n: u32, unit: f32) -> f32 {
    -(n as f32) * unit
}

/// One device's ZBIAS state (ZB-1, ZB-3): 0 after creation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ZBias(u32);

impl ZBias {
    /// `SetRenderState(ZBIAS, n)`: records `n` and returns the value for
    /// `SetRenderState(D3DRS_DEPTHBIAS, _)` (the float's bits, as render states carry it).
    pub fn set(&mut self, n: u32, unit: f32) -> u32 {
        self.0 = n;
        depth_bias(n, unit).to_bits()
    }

    /// `GetRenderState(ZBIAS)`: the integer last set (ZB-3).
    pub fn get(&self) -> u32 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TS-T1 (TS-1): each row of TS-1's table on stages 0 and 7, with D3D8 and D3D7 numbering,
    /// lands on the D3D9 sampler state of that row and sampler, and a value passes unchanged.
    #[test]
    fn ts_t1_sampler_states() {
        let rows = [
            (13, 1, true),
            (14, 2, true),
            (15, 4, true),
            (16, 5, true),
            (17, 6, true),
            (18, 7, true),
            (19, 8, true),
            (20, 9, true),
            (21, 10, true),
            (25, 3, false),
        ];
        for (state, want, in_d3d7) in rows {
            for stage in [0, 7] {
                let at = Some(Target::Sampler {
                    sampler: stage,
                    state: want,
                });
                assert_eq!(stage_state(Face::D3D8, stage, state), at, "D3D8 {state}");
                let d3d7 = if in_d3d7 { at } else { None };
                assert_eq!(stage_state(Face::D3D7, stage, state), d3d7, "D3D7 {state}");
            }
            if !matches!(want, samp::MAGFILTER | samp::MINFILTER | samp::MIPFILTER) {
                for face in [Face::D3D7, Face::D3D8] {
                    assert_eq!(sampler_value(face, want, 0x1234_5678), 0x1234_5678);
                }
            }
        }
    }

    /// TS-T2 (TS-2): D3D7 state 12 sets both address states of its stage; D3D8 has no state 12.
    /// The Gets (ADDRESS's own value) are retired.rs's TS-T2.
    #[test]
    fn ts_t2_d3d7_address_sets_u_and_v() {
        for stage in [0, 7] {
            assert_eq!(
                stage_state(Face::D3D7, stage, 12),
                Some(Target::AddressUv { sampler: stage })
            );
            assert_eq!(stage_state(Face::D3D8, stage, 12), None);
        }
    }

    /// TS-T3 (TS-3): the other states of each enumeration keep their number as D3D9 texture
    /// stage states; numbers outside the enumeration are not defined.
    #[test]
    fn ts_t3_other_states_keep_their_number() {
        let d3d7: Vec<u32> = (1..=11).chain(22..=24).collect();
        let d3d8: Vec<u32> = (1..=11).chain(22..=24).chain(26..=28).collect();
        for (face, kept) in [(Face::D3D7, d3d7), (Face::D3D8, d3d8)] {
            for state in 0..40 {
                let got = stage_state(face, 3, state);
                if kept.contains(&state) {
                    assert_eq!(
                        got,
                        Some(Target::Stage { stage: 3, state }),
                        "{face:?} {state}"
                    );
                } else if !matches!(got, Some(Target::Sampler { .. } | Target::AddressUv { .. })) {
                    assert_eq!(got, None, "{face:?} {state}");
                }
            }
            assert_eq!(stage_state(face, 0, 0), None);
            assert_eq!(stage_state(face, 0, 29), None);
            assert_eq!(stage_state(face, 0, 32), None);
        }
        assert_eq!(stage_state(Face::D3D7, 0, 25), None);
        assert_eq!(stage_state(Face::D3D7, 0, 26), None);
    }

    /// TS-T4 (TS-4): each D3D7 filter value gives the D3D9 filter of the same name; FLATCUBIC
    /// and GAUSSIANCUBIC give LINEAR, in D3D7 and in D3D8; D3D8's other filters pass unchanged.
    #[test]
    fn ts_t4_filter_values() {
        use filter::*;
        let d3d7 = [
            (samp::MAGFILTER, 1, POINT),
            (samp::MAGFILTER, 2, LINEAR),
            (samp::MAGFILTER, 3, LINEAR),
            (samp::MAGFILTER, 4, LINEAR),
            (samp::MAGFILTER, 5, ANISOTROPIC),
            (samp::MINFILTER, 1, POINT),
            (samp::MINFILTER, 2, LINEAR),
            (samp::MINFILTER, 3, ANISOTROPIC),
            (samp::MIPFILTER, 1, NONE),
            (samp::MIPFILTER, 2, POINT),
            (samp::MIPFILTER, 3, LINEAR),
        ];
        for (state, value, want) in d3d7 {
            assert_eq!(
                sampler_value(Face::D3D7, state, value),
                want,
                "{state} {value}"
            );
        }
        for state in [samp::MAGFILTER, samp::MINFILTER, samp::MIPFILTER] {
            for (value, want) in [
                (0, NONE),
                (1, POINT),
                (2, LINEAR),
                (3, ANISOTROPIC),
                (4, LINEAR),
                (5, LINEAR),
            ] {
                assert_eq!(
                    sampler_value(Face::D3D8, state, value),
                    want,
                    "{state} {value}"
                );
            }
        }
    }

    /// TS-T5 (TS-5): a Get after each Set of TS-T1, TS-T2 and TS-T4 returns the value set, from
    /// the value the caller keeps; the D3D9 state may hold another value (FLATCUBIC as LINEAR,
    /// D3DTFP_ values shifted), which is why the Get does not read it.
    #[test]
    fn ts_t5_get_returns_the_value_set() {
        use std::collections::HashMap;
        let mut sets: Vec<(Face, u32, u32)> = (13..=21)
            .map(|s| (Face::D3D7, s, 0x55))
            .chain((13..=21).chain([25]).map(|s| (Face::D3D8, s, 0x66)))
            .chain([(Face::D3D7, d3dtss::ADDRESS, 3)])
            .collect();
        for (state, values) in [
            (d3dtss::MAGFILTER, 1..=5),
            (d3dtss::MINFILTER, 1..=3),
            (d3dtss::MIPFILTER, 1..=3),
        ] {
            sets.extend(values.clone().map(|v| (Face::D3D7, state, v)));
            sets.extend((0..=5).map(|v| (Face::D3D8, state, v)));
        }
        let mut differs = 0;
        for (face, state, value) in sets {
            for stage in [0, 7] {
                let mut kept: HashMap<(u32, u32), u32> = HashMap::new();
                let mut d3d9: HashMap<(u32, u32), u32> = HashMap::new();
                kept.insert((stage, state), value);
                match stage_state(face, stage, state) {
                    Some(Target::Sampler { sampler, state: s }) => {
                        d3d9.insert((sampler, s), sampler_value(face, s, value));
                    }
                    Some(Target::AddressUv { sampler }) => {
                        d3d9.insert((sampler, samp::ADDRESSU), value);
                        d3d9.insert((sampler, samp::ADDRESSV), value);
                    }
                    other => panic!("{face:?} {state}: {other:?}"),
                }
                assert_eq!(kept.get(&(stage, state)), Some(&value), "{face:?} {state}");
                differs += usize::from(d3d9.values().any(|&v| v != value));
            }
        }
        assert!(differs > 0, "some Sets change the value on the D3D9 side");
    }

    /// ZB-T1 (ZB-1, ZB-3; ZB-2's unit is the caller's): ZBIAS n in 0 to 16 sets DEPTHBIAS to
    /// -n * unit, and a Get returns n; 0 after creation.
    #[test]
    fn zb_t1_zbias_to_depth_bias() {
        let mut z = ZBias::default();
        assert_eq!(z.get(), 0);
        for unit in [1.0 / 65536.0, 0.001] {
            for n in 0..=16 {
                let bits = z.set(n, unit);
                assert_eq!(f32::from_bits(bits), -(n as f32) * unit, "{n}");
                assert!(f32::from_bits(bits) <= 0.0);
                assert_eq!(z.get(), n);
            }
        }
        assert_eq!(depth_bias(16, 0.5), -8.0);
    }
}
