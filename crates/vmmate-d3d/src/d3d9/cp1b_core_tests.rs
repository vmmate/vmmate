//! CP-1b (d3d9-tables.md): each point's size is clamped to the lower of D3DRS_POINTSIZE_MAX
//! and the MaxPointSize the device advertises in its switch state, a POINTSIZE_MAX above the
//! cap is stored as set, and a new device's POINTSIZE_MAX is its MaxPointSize. The constants of both the
//! shader path and the fixed-function path, with no executor.

use std::sync::Arc;

use vmmate_d3d9::abi::{ff_vs, vs_vmm};
use vmmate_d3d9::fvf::{self, d3dfvf};

use super::*;

fn with_switch(on: bool, f: impl FnOnce()) {
    CAPS_TEST.with(|s| s.set(Some(on)));
    f();
    CAPS_TEST.with(|s| s.set(None));
}

fn core() -> Core {
    Core::new(Arc::new(Graveyard::default()), 16, 16, false)
}

#[test]
fn cp1b_new_device_point_size_max_is_the_max_point_size() {
    for (on, cap) in [(false, 0x4380_0000), (true, 0x43ff_8000)] {
        with_switch(on, || {
            let c = core();
            assert_eq!(c.rs[d3drs::POINTSIZE_MAX], cap, "switch {on}");
            assert_eq!(c.rs[d3drs::POINTSIZE], 1.0f32.to_bits());
            assert_eq!(c.rs[d3drs::POINTSIZE_MIN], 1.0f32.to_bits());
            for z in [false, true] {
                assert_eq!(rs::default_render_states(z, on)[d3drs::POINTSIZE_MAX], cap);
            }
            // CP-T: a point of D3DRS_POINTSIZE 1000 is clamped at the cap by the default
            let mut c = core();
            c.set_render_state(d3drs::POINTSIZE as u32, 1000.0f32.to_bits());
            let k = c.vs_vmm(true)[vs_vmm::POINT_SIZE as usize];
            assert_eq!((k[0], k[2]), (1000.0, f32::from_bits(cap)), "switch {on}");
        });
    }
}

#[test]
fn cp1b_points_clamp_at_the_advertised_max_point_size() {
    let decl = Decl9::new(fvf::from_fvf(d3dfvf::XYZ), d3dfvf::XYZ);
    for (on, cap) in [(false, 256.0f32), (true, 511.0)] {
        assert_eq!(ff::max_point_size(on), cap);
        with_switch(on, || {
            for (set, want) in [
                (64.0f32, 64.0f32),
                (cap - 1.0, cap - 1.0),
                (cap, cap),
                (cap + 1.0, cap),
                (1000.0, cap),
                (f32::MAX, cap),
            ] {
                let mut c = core();
                c.set_render_state(d3drs::POINTSIZE_MAX as u32, set.to_bits());
                assert_eq!(c.rs[d3drs::POINTSIZE_MAX], set.to_bits(), "stored, {set}");
                let sm = c.vs_vmm(true)[vs_vmm::POINT_SIZE as usize][2];
                assert_eq!(sm, want, "shader path, switch {on}, {set}");
                let owned = FfOwned::new(&c, &decl, [SamplerDim::None; 8]);
                let fixed = ff::vs_constants(&owned.view())[ff_vs::POINT_SIZE as usize][2];
                assert_eq!(fixed, want, "fixed-function path, switch {on}, {set}");
            }
        });
    }
}
