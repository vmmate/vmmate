#![no_main]
//! GR1: arbitrary ring records through the decoder (`Ext::GammaRamp` and every other opcode),
//! arbitrary float gamma curves through Wine's conversion, and arbitrary ownership / fullscreen
//! sequences on the output's rules. See ../Cargo.toml.

#[allow(dead_code)]
#[path = "../../src/gamma.rs"]
mod gamma;

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::{Any, Ext, decode_any_record};

fuzz_target!(|data: &[u8]| {
    if let Ok(Any::Ext(Ext::GammaRamp { ramp, .. })) = decode_any_record(data) {
        let r = vmmate_gpucmd::cmd::gamma::unpack(&ramp);
        assert_eq!(
            r.is_some(),
            ramp.len() == vmmate_gpucmd::cmd::gamma::WORDS as usize
        );
        assert!(r.is_some() || ramp.is_empty());
    }
    let curve: Vec<[f32; 3]> = data
        .chunks_exact(12)
        .map(|c| {
            let f = |i: usize| f32::from_le_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]);
            [f(0), f(4), f(8)]
        })
        .collect();
    let r = gamma::ramp_from_curve(&curve);
    for (i, p) in curve.iter().take(256).enumerate() {
        for (ch, &f) in p.iter().enumerate() {
            let v = r[ch * 256 + i];
            if f.is_nan() || f <= 0.0 {
                assert_eq!(v, 0);
            } else if f >= 1.0 {
                assert_eq!(v, 65535);
            }
        }
    }
    let _ = gamma::applied(Some(&r), data.first().is_some_and(|b| b & 1 != 0));
    let mut o = gamma::Output::default();
    for &b in data.iter().take(64) {
        match b % 5 {
            0 => {
                let _ = o.take(b & 8 != 0, b & 16 != 0);
            }
            1 => o.release(),
            2 => o.fullscreen(true),
            3 => o.fullscreen(false),
            _ if o.in_fullscreen() => o.ramp = Some(Box::new(r)),
            _ => {}
        }
        if !o.in_fullscreen() {
            assert!(o.ramp.is_none());
        }
    }
});
