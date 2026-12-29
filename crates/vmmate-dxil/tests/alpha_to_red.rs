//! `Options::alpha_to_red` (A8_UNORM render targets stored as R8, vmmate-d3d's
//! `VMMATE_D3D_A8_R8`): the selected targets' alpha is copied into red at every return, and
//! nothing else in the translation changes.

use std::path::PathBuf;

use vmmate_dxil::msl::Binding;
use vmmate_dxil::{Options, translate};

fn root_options(bytes: &[u8]) -> Options {
    let c = vmmate_dxil::container::Container::parse(bytes).unwrap();
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
        None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(bytes).unwrap().info),
    };
    Options {
        binding: Binding::Root(layout),
        ..Default::default()
    }
}

fn pixel_shaders() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "cso")
                && p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains("PS"))
            {
                out.push((p.display().to_string(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// `(field, attachment)` of every `[[color(n)]]` member of the output struct.
fn color_fields(msl: &str) -> Vec<(String, u32)> {
    msl.lines()
        .filter_map(|l| {
            let (decl, rest) = l.split_once(" [[color(")?;
            let n = rest.split(')').next()?.parse().ok()?;
            Some((decl.split_whitespace().last()?.to_string(), n))
        })
        .collect()
}

#[test]
fn alpha_to_red_copies_the_selected_targets_alpha_into_red_at_every_return() {
    let mut checked = 0;
    for (name, bytes) in pixel_shaders() {
        let base = root_options(&bytes);
        let Ok(plain) = translate(&bytes, &base) else {
            continue;
        };
        let fields = color_fields(&plain.source);
        if fields.is_empty() {
            continue;
        }
        assert!(plain.source.contains("return out;"), "{name}");
        for mask in [1u8, 0xff, 0xfe] {
            let t = translate(
                &bytes,
                &Options {
                    alpha_to_red: mask,
                    ..base.clone()
                },
            )
            .unwrap_or_else(|e| panic!("{name} mask {mask:#x}: {e}"));
            let swaps: String = fields
                .iter()
                .filter(|(_, n)| mask & (1 << n) != 0)
                .map(|(f, _)| format!("out.{f}.x = out.{f}.w; "))
                .collect();
            let want = if swaps.is_empty() {
                plain.source.clone()
            } else {
                plain
                    .source
                    .replace("return out;", &format!("{{ {swaps}return out; }}"))
            };
            assert_eq!(t.source, want, "{name} mask {mask:#x}");
        }
        checked += 1;
    }
    assert!(
        checked >= 3,
        "only {checked} pixel shaders with colour outputs"
    );
}

/// The golden shape for the DirectX-Graphics-Samples triangle (one SV_Target): its one
/// return writes alpha into red first.
#[test]
fn alpha_to_red_golden_hello_triangle() {
    let p =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus/dgs/HelloTriangle-PSMain.cso");
    let bytes = std::fs::read(p).unwrap();
    let opts = Options {
        alpha_to_red: 1,
        ..root_options(&bytes)
    };
    let t = translate(&bytes, &opts).unwrap();
    let fields = color_fields(&t.source);
    assert_eq!(fields.len(), 1);
    let f = &fields[0].0;
    assert_eq!(
        t.source
            .lines()
            .map(str::trim)
            .filter(|l| l.contains("return"))
            .collect::<Vec<_>>(),
        [format!("{{ out.{f}.x = out.{f}.w; return out; }}")]
    );
    let off = translate(&bytes, &root_options(&bytes)).unwrap();
    assert!(!off.source.contains(".x = out."));
}
