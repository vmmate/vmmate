//! Every in-repo DXIL corpus shader (crates/vmmate-dxil/tests/corpus) must translate to MSL
//! that Apple's Metal compiler accepts, with the expected entry point.
#![cfg(target_os = "macos")]

use std::path::PathBuf;

use vmmate_metal::Device;

fn root_options(bytes: &[u8]) -> vmmate_dxil::Options {
    let c = vmmate_dxil::container::Container::parse(bytes).unwrap();
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r).unwrap(),
        None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(bytes).unwrap().info),
    };
    vmmate_dxil::Options {
        binding: vmmate_dxil::msl::Binding::Root(layout),
        ..Default::default()
    }
}

fn corpus() -> Vec<(PathBuf, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../vmmate-dxil/tests/corpus");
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
                let b = std::fs::read(&p).unwrap();
                out.push((p, b));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn every_translated_dxil_corpus_shader_compiles_on_metal() {
    vmmate_gpulock::gpu_test_guard!();
    let corpus = corpus();
    assert!(!corpus.is_empty(), "no DXIL corpus");
    let dev = Device::system_default().expect("Metal device");
    let (mut ok, mut failures) = (0, Vec::new());
    let mut records = 0;
    for (path, bytes) in &corpus {
        for (model, opts) in [
            ("slots", vmmate_dxil::Options::default()),
            // the slot model with texture records (VMMATE_GPU_RECORDS)
            (
                "records",
                vmmate_dxil::Options {
                    texture_records: true,
                    ..Default::default()
                },
            ),
            ("root", root_options(bytes)),
            (
                "slots specload",
                vmmate_dxil::Options {
                    msl: vmmate_dxil::msl::MslOpt(vmmate_dxil::msl::MslOpt::SPECLOAD),
                    ..Default::default()
                },
            ),
            (
                "root specload",
                vmmate_dxil::Options {
                    msl: vmmate_dxil::msl::MslOpt(vmmate_dxil::msl::MslOpt::SPECLOAD),
                    ..root_options(bytes)
                },
            ),
            (
                "slots hwld",
                vmmate_dxil::Options {
                    msl: vmmate_dxil::msl::MslOpt::ALL,
                    ..Default::default()
                },
            ),
            (
                "root hwld",
                vmmate_dxil::Options {
                    msl: vmmate_dxil::msl::MslOpt::ALL,
                    ..root_options(bytes)
                },
            ),
        ] {
            // SM 6.6 descriptor-heap shaders and Godot (registers past D3D11 slots) need the root model
            if !model.starts_with("root")
                && (path.display().to_string().contains("sm66")
                    || path.display().to_string().contains("godot47")
                    || path.display().to_string().contains("/mesh/"))
            {
                continue;
            }
            let t = vmmate_dxil::translate(bytes, &opts)
                .unwrap_or_else(|e| panic!("{} ({model}): {e}", path.display()));
            records += usize::from(t.texture_records);
            match dev.compile(&t.source) {
                Ok(lib) if lib.has_function(&t.entry) => ok += 1,
                Ok(_) => failures.push(format!(
                    "{} ({model}): entry {} missing",
                    path.display(),
                    t.entry
                )),
                Err(e) => failures.push(format!(
                    "{} ({model}): {}\n--- msl ---\n{}",
                    path.display(),
                    e.lines().take(8).collect::<Vec<_>>().join("\n"),
                    t.source
                )),
            }
        }
    }
    eprintln!(
        "{ok} compiled ({records} with texture records), {} failed",
        failures.len()
    );
    assert!(records > 0, "no corpus shader took a texture record");
    if let Some(first) = failures.first() {
        panic!(
            "{} of {} shaders fail to compile; first:\n{first}",
            failures.len(),
            ok + failures.len()
        );
    }
}
