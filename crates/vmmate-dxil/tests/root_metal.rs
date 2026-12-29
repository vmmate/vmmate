//! The DXIL corpus in the D3D12 root binding model compiles with Apple's offline compiler
//! (`xcrun metal`, no GPU), uses only the shared fixed indices
//! (`vmmate_dxbc::msl::bindidx`), and embedded static samplers become `constexpr sampler`s
//! where MSL can express them.

#[path = "../../vmmate-dxbc/tests/metalc.rs"]
mod metalc;

use std::path::PathBuf;

use vmmate_dxbc::msl::bindidx;
use vmmate_dxil::msl::Binding;
use vmmate_dxil::{Options, translate};

fn corpus() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "cso" || x == "dxil") {
                out.push((p.display().to_string(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn root_model_corpus_compiles_offline_with_shared_indices() {
    let mut msl = Vec::new();
    let (mut constexpr, mut slots) = (0, 0);
    let mut failures = Vec::new();
    for (name, bytes) in corpus() {
        let c = vmmate_dxil::container::Container::parse(&bytes).unwrap();
        let layout = match c.root_signature() {
            Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
            None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(&bytes).unwrap().info),
        };
        let opts = Options {
            binding: Binding::Root(layout.clone()),
            ..Default::default()
        };
        let t = match translate(&bytes, &opts) {
            Ok(t) => t,
            Err(e) => {
                // only shaders the slot model takes count as root-model failures
                if translate(&bytes, &Options::default()).is_ok() {
                    failures.push(format!("{name}: {e}"));
                }
                continue;
            }
        };
        for st in &layout.static_samplers {
            if st.constexpr_args().is_some() {
                constexpr += 1;
            } else {
                slots += 1;
            }
        }
        let buffers = metalc::indices(&t.source, "buffer");
        let allowed = [
            layout.arg_buffer_index,
            layout.heaps_index,
            bindidx::ROOT_AUX,
        ];
        assert!(
            buffers.iter().all(|b| allowed.contains(b)),
            "{name}: buffer indices {buffers:?}"
        );
        assert_eq!(metalc::indices(&t.source, "texture"), vec![], "{name}");
        msl.push((name, t.source));
    }
    eprintln!(
        "{} root-model translations; static samplers: {constexpr} constexpr, {slots} slots",
        msl.len()
    );
    assert!(!msl.is_empty());
    assert!(
        failures.is_empty(),
        "root model fails where slots translate: {failures:#?}"
    );
    if let Some(errors) = metalc::compile("dxil-root", &msl) {
        assert!(errors.is_empty(), "xcrun metal: {errors:#?}");
    }
}
