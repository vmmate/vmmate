//! Raw LLVM bitcode (no container checksum in the way): the first byte picks the shader kind.
#![no_main]
use libfuzzer_sys::fuzz_target;
use vmmate_dxil::container::ShaderKind;

fuzz_target!(|data: &[u8]| {
    let Some((&k, bc)) = data.split_first() else { return };
    let kind = match k % 5 {
        0 => ShaderKind::Vertex,
        1 => ShaderKind::Pixel,
        2 => ShaderKind::Compute,
        3 => ShaderKind::Mesh,
        _ => ShaderKind::Amplification,
    };
    let Ok(module) = vmmate_dxil::ir::parse_module(bc) else { return };
    let Ok(info) = vmmate_dxil::meta::shader_info(&module, kind) else { return };
    let sh = vmmate_dxil::Shader {
        kind,
        module,
        info,
        feature_flags: 0,
        digest: vmmate_dxil::container::Digest::Unsigned,
    };
    let _ = vmmate_dxil::msl::translate_shader(&sh, &vmmate_dxil::Options::default());
});
