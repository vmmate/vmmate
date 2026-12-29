//! Integer, bit, conversion and control-flow instructions on the GPU with exact D3D
//! results (crates/vmmate-dxbc/tests/shaders/alu.rs).
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use support::raw::Bindings;
use support::*;
use vmmate_dxbc::msl::CBUFFER_SLOT_BASE;
use vmmate_metal::Pool;

#[test]
fn alu_cases_match_d3d_bit_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let mut failures = Vec::new();
    // MslOpt::HWLD: ftou / ftoi through the hardware conversion (vmmate-gpu turns it
    // on only where its self-test proves the GPU gives D3D's values, which this assumes here)
    let hwld = vmmate_dxbc::msl::Options {
        msl: vmmate_dxbc::msl::MslOpt(vmmate_dxbc::msl::MslOpt::HWLD),
        ..Default::default()
    };
    for opts in [Default::default(), hwld] {
        for c in shaders::alu::cases() {
            let cb: Vec<u32> = c.cb.iter().flatten().copied().collect();
            let px = render_raw_with(
                &dev,
                &c.shader,
                (1, 1),
                &Bindings {
                    bytes: vec![(CBUFFER_SLOT_BASE as usize, words(&cb))],
                    ..Default::default()
                },
                opts,
            )[0];
            let got = [
                px[0] as u32 | (px[1] as u32) << 16,
                px[2] as u32 | (px[3] as u32) << 16,
            ];
            if got != c.want {
                failures.push(format!(
                    "{} {opts:?}: got {:#x?} want {:#x?}",
                    c.name, got, c.want
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
