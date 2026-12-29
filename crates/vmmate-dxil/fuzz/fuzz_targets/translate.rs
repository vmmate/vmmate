//! Whole containers (checksum included): both binding models.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = vmmate_dxil::translate(data, &vmmate_dxil::Options::default());
    if let Ok(s) = vmmate_dxil::parse(data) {
        let layout = vmmate_dxil::rootsig::synthesize(&s.info);
        let _ = vmmate_dxil::msl::translate_shader(
            &s,
            &vmmate_dxil::Options {
                binding: vmmate_dxil::msl::Binding::Root(layout),
                ..Default::default()
            },
        );
    }
});
