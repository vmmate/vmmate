// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d3d8_decl fuzz entry point, shared by fuzz_targets/d3d8_decl.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver). D3D8's CreateVertexShader: the vertex shader
// declaration (D3DVSD_* tokens) measured as the device measures a pointer with no length, parsed,
// turned into the D3D9 D3DVERTEXELEMENT9 array (which the converted-declaration reader and FV-5's
// reader both accept exactly when no register repeats: D8-3) and an input layout; the shader function measured and converted to vs_1_1 with its dcl tokens, then
// parsed and translated (d3d9_run); a pixel shader function goes straight to d3d9_run.
// Input: one byte of declaration length (tokens), 16 bytes of variant entropy, then the
// declaration tokens followed by the function tokens. Needs d3d9_run and tokens in scope.
use vmmate_d3d9::{d3d8, fvf};

pub fn run(data: &[u8]) {
    let (head, rest) = data.split_at(data.len().min(17));
    let n = usize::from(head.first().copied().unwrap_or(0));
    let e = head.get(1..).unwrap_or(&[]);
    let t = tokens(rest);
    let (decl, code) = t.split_at(n.min(t.len()));

    let max = decl.len();
    let len = d3d8::declaration_len(
        |i| {
            assert!(i < max, "declaration_len read token {i} with max {max}");
            decl[i]
        },
        max,
    );
    if let Some(l) = len {
        assert!(l <= max);
    }
    let cmax = code.len();
    if let Some(l) = d3d8::function_len(
        |i| {
            assert!(i < cmax, "function_len read token {i} with max {cmax}");
            code[i]
        },
        cmax,
    ) {
        assert!(l <= cmax);
    }
    if code.first().is_some_and(|&v| d3d8::ps_version_ok(v)) {
        d3d9_run(code, e);
    }
    let Ok(d) = d3d8::parse_declaration(decl) else {
        return;
    };
    assert_eq!(
        len,
        Some(d.tokens),
        "declaration_len and parse_declaration disagree on the END token"
    );
    let e9 = d3d8::elements9(&d);
    assert_eq!(e9.len(), (d.elements.len() + 1) * 8);
    let n9 = e9.len() / 8;
    let read = |i: usize| {
        assert!(i < n9, "the declaration reader read element {i} of {n9}");
        e9[i * 8..i * 8 + 8].try_into().unwrap()
    };
    let repeated = d.elements.iter().enumerate().any(|(i, e)| {
        d.elements[..i]
            .iter()
            .any(|o| (o.usage, o.usage_index) == (e.usage, e.usage_index))
    });
    let converted = fvf::parse_converted_decl(read, n9);
    assert_eq!(
        converted.is_ok(),
        !repeated,
        "the converted reader refuses a conversion exactly when a register repeats (D8-3)"
    );
    assert_eq!(
        fvf::parse_decl(read, n9).is_ok(),
        !repeated,
        "FV-5 and the converted reader differ on a conversion"
    );
    let Ok(elems) = converted else {
        return;
    };
    assert_eq!(elems.len(), d.elements.len());
    let _ = fvf::input_layout(&elems, &fvf::ff_inputs(&elems));
    let _ = fvf::to_fvf(&elems);
    if let Some(v) = d3d8::vs_bytecode9(code, &d) {
        assert!(v.len() >= code.len());
        d3d9_run(&v, e);
    }
}
