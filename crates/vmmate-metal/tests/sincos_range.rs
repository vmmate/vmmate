//! GPU probe: the translators emit Metal's default `sin`/`cos`/`tan` (fast forms under the default
//! fast-math compile options) for D3D's `sin`/`cos`/`sincos` (vmmate-dxbc) and DXIL `Sin`/`Cos`/
//! `Tan`. Metal documents the fast forms' error only on [-pi, pi]; D3D asks 0.0008 absolute error
//! over [-100 pi, 100 pi] (D3D11.3 functional spec 3.1.4 / DXIL ULP table), and hash shaders
//! (`frac(sin(x) * 43758.5)`) amplify any error past it. This compares fast and precise forms with
//! an f64 reference over that range (d3d12-perf3).
#![cfg(target_os = "macos")]

#[path = "support/raw.rs"]
mod raw;

use raw::Bindings;
use vmmate_metal::{Device, Pool};

const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
kernel void probe(device const float *x [[buffer(0)]], device float4 *out [[buffer(1)]],
                  device float2 *t [[buffer(2)]], uint i [[thread_position_in_grid]]) {
    float v = x[i];
    out[i] = float4(sin(v), cos(v), precise::sin(v), precise::cos(v));
    t[i] = float2(tan(v), precise::tan(v));
}
"#;

/// D3D's bound on [-100 pi, 100 pi].
const D3D_ABS: f64 = 0.0008;

#[test]
fn fast_sin_cos_meet_d3d_bound_over_100_pi() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = Device::system_default().unwrap();
    let f = dev
        .compile(MSL)
        .and_then(|l| l.function("probe"))
        .expect("probe compiles");
    let p = raw::compute_pipeline(&dev, &f);
    // dense sweep of [-100 pi, 100 pi] plus the endpoints and values near multiples of pi/2
    let lim = 100.0 * std::f64::consts::PI;
    let n = 1 << 20;
    let mut xs: Vec<f32> = (0..n)
        .map(|i| (-lim + 2.0 * lim * i as f64 / (n - 1) as f64) as f32)
        .collect();
    for k in -200..=200 {
        let c = k as f64 * std::f64::consts::FRAC_PI_2;
        xs.push(c as f32);
        xs.push(f32::from_bits((c as f32).to_bits().wrapping_add(1)));
    }
    let xb: Vec<u8> = xs.iter().flat_map(|v| v.to_le_bytes()).collect();
    let inb = dev.new_buffer_with_bytes(&xb).unwrap();
    let out = dev
        .new_buffer_with_bytes(&vec![0u8; xs.len() * 16])
        .unwrap();
    let tb = dev.new_buffer_with_bytes(&vec![0u8; xs.len() * 8]).unwrap();
    let q = dev.new_queue().unwrap();
    let b = Bindings {
        buffers: vec![(0, &inb), (1, &out), (2, &tb)],
        ..Default::default()
    };
    raw::dispatch(q.raw(), &p, &b, [xs.len().div_ceil(64), 1, 1], [64, 1, 1]);
    let mut o = vec![0u8; xs.len() * 16];
    out.read(0, &mut o).unwrap();
    let mut to = vec![0u8; xs.len() * 8];
    tb.read(0, &mut to).unwrap();
    let f =
        |b: &[u8], i: usize| f64::from(f32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap()));
    // max abs error: fast sin, fast cos, precise sin, precise cos; tan relative to precise::tan
    // where |tan| < 100 (tan's bound is relative)
    let (mut e, mut et) = ([0f64; 4], 0f64);
    let mut worst = [0f32; 4];
    for (i, &x) in xs.iter().enumerate() {
        let xd = f64::from(x);
        let r = [xd.sin(), xd.cos(), xd.sin(), xd.cos()];
        for k in 0..4 {
            let d = (f(&o, i * 4 + k) - r[k]).abs();
            if d > e[k] {
                e[k] = d;
                worst[k] = x;
            }
        }
        let tr = xd.tan();
        if tr.abs() < 100.0 {
            et = et.max((f(&to, i * 2) - tr).abs() / tr.abs().max(1.0));
        }
    }
    eprintln!(
        "max abs error over +-100 pi: fast sin {:.3e} (x {}), fast cos {:.3e} (x {}), precise sin {:.3e}, precise cos {:.3e}; fast tan rel {:.3e}",
        e[0], worst[0], e[1], worst[1], e[2], e[3], et
    );
    assert!(
        e[0] <= D3D_ABS && e[1] <= D3D_ABS,
        "fast sin/cos past D3D's bound: {e:?}"
    );
    assert!(et <= 0.01, "fast tan relative error {et}");
}
