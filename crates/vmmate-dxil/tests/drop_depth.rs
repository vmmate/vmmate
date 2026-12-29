//! `Options::drop_depth`: a DXIL pixel shader writing SV_Depth / SV_DepthGreaterEqual /
//! SV_DepthLessEqual drawn with no depth attachment omits `[[depth(...)]]` from `PsOut` and
//! routes its depth stores to a local variable (`float vmm_depth = 0.0f;`), turning a
//! depth-only pixel shader into a `void` fragment entry while keeping colour, discard, and
//! UAV side effects, and `Translated::writes_depth` still reflects the shader.

use std::path::PathBuf;

use vmmate_dxil::meta::sem;
use vmmate_dxil::msl::{Binding, translate_shader};
use vmmate_dxil::{Options, parse, translate};

fn corpus(rel: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/corpus")
        .join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn root_options(bytes: &[u8]) -> Options {
    let c = vmmate_dxil::container::Container::parse(bytes).unwrap();
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
        None => vmmate_dxil::rootsig::synthesize(&parse(bytes).unwrap().info),
    };
    Options {
        binding: Binding::Root(layout),
        ..Default::default()
    }
}

/// Colour + depth + discard + UAV pixel shader (`gfx_features-PSMain.cso`):
/// `drop_depth` removes `[[depth(...)]]` from `PsOut` and routes the store to a local
/// `vmm_depth`, while preserving colour outputs, discard, UAV writes, and `writes_depth`.
#[test]
fn drop_depth_omits_depth_field_and_keeps_color_discard_and_uav() {
    let bytes = corpus("feature/gfx_features-PSMain.cso");
    for base in [Options::default(), root_options(&bytes)] {
        let full = translate(&bytes, &base).unwrap();
        assert!(full.writes_depth);
        assert!(full.source.contains("float vmm_depth [[depth(any)]];"));
        assert!(full.source.contains("out.vmm_depth = "));

        let dropped = translate(
            &bytes,
            &Options {
                drop_depth: true,
                ..base.clone()
            },
        )
        .unwrap();
        assert!(
            dropped.writes_depth,
            "writes_depth reflects the shader even with drop_depth"
        );
        assert!(!dropped.source.contains("[[depth("), "{}", dropped.source);
        assert!(
            !dropped.source.contains("out.vmm_depth"),
            "{}",
            dropped.source
        );
        for keep in [
            "struct PsOut {",
            "[[color(0)]]",
            "[[color(1)]]",
            "float vmm_depth = 0.0f;",
            "    vmm_depth = float(",
            "discard_fragment();",
            ".write(",
            "return out;",
        ] {
            assert!(
                dropped.source.contains(keep),
                "missing {keep:?}:\n{}",
                dropped.source
            );
        }

        // Combined with alpha_to_red: both transforms apply cleanly.
        let both = translate(
            &bytes,
            &Options {
                drop_depth: true,
                alpha_to_red: 1,
                ..base
            },
        )
        .unwrap();
        assert!(both.writes_depth);
        assert!(!both.source.contains("[[depth("), "{}", both.source);
        assert!(both.source.contains(".x = out."), "{}", both.source);
        assert!(both.source.contains("return out; }"), "{}", both.source);
    }
}

/// Depth-only pixel shader (`CubeToDpShaderRD`): `drop_depth` empties `PsOut` so the entry
/// returns `void`, declaring a local `float vmm_depth = 0.0f;` for stores; tested across
/// `SV_Depth`, `SV_DepthGreaterEqual`, and `SV_DepthLessEqual`.
#[test]
fn drop_depth_turns_depth_only_ps_into_void_entry_for_all_depth_semantics() {
    let bytes = corpus("godot47/CubeToDpShaderRD-f2416145a13db545.cso");
    let base = root_options(&bytes);
    let orig = parse(&bytes).unwrap();
    assert!(orig.info.outputs.iter().any(|e| e.kind == sem::DEPTH));

    for (kind, qual) in [
        (sem::DEPTH, "any"),
        (sem::DEPTH_GREATER_EQUAL, "greater"),
        (sem::DEPTH_LESS_EQUAL, "less"),
    ] {
        let mut sh = orig.clone();
        for e in &mut sh.info.outputs {
            if e.kind == sem::DEPTH {
                e.kind = kind;
            }
        }
        let kept = translate_shader(&sh, &base).unwrap();
        assert!(kept.writes_depth, "qual {qual}");
        assert!(
            kept.source
                .contains(&format!("float vmm_depth [[depth({qual})]];")),
            "qual {qual}:\n{}",
            kept.source
        );
        assert!(kept.source.contains("struct PsOut {"), "qual {qual}");
        assert!(kept.source.contains("fragment PsOut "), "qual {qual}");
        assert!(kept.source.contains("out.vmm_depth = "), "qual {qual}");

        let dropped = translate_shader(
            &sh,
            &Options {
                drop_depth: true,
                ..base.clone()
            },
        )
        .unwrap();
        assert!(dropped.writes_depth, "qual {qual}");
        assert!(
            !dropped.source.contains("[[depth("),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            !dropped.source.contains("struct PsOut"),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            !dropped.source.contains("out.vmm_depth"),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            dropped.source.contains("fragment void "),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            dropped.source.contains("float vmm_depth = 0.0f;"),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            dropped.source.contains("vmm_depth = float("),
            "qual {qual}:\n{}",
            dropped.source
        );
        assert!(
            dropped.source.contains("return;"),
            "qual {qual}:\n{}",
            dropped.source
        );
    }
}

/// Colour-only pixel shader and non-pixel shader: `writes_depth` is false and `drop_depth`
/// is a byte-for-byte no-op.
#[test]
fn drop_depth_is_noop_when_shader_does_not_write_depth() {
    for rel in [
        "dgs/HelloTriangle-PSMain.cso",
        "dgs/HelloTriangle-VSMain.cso",
    ] {
        let bytes = corpus(rel);
        let base = root_options(&bytes);
        let plain = translate(&bytes, &base).unwrap();
        assert!(!plain.writes_depth, "{rel}");
        let dropped = translate(
            &bytes,
            &Options {
                drop_depth: true,
                ..base
            },
        )
        .unwrap();
        assert!(!dropped.writes_depth, "{rel}");
        assert_eq!(plain.source, dropped.source, "{rel}");
    }
}
