//! Every corpus shader (tests/dxbc/*) must translate to MSL that Apple's Metal compiler
//! accepts, with the expected entry point.
#![cfg(target_os = "macos")]

use vmmate_metal::Device;

#[test]
fn every_translated_corpus_shader_compiles_on_metal() {
    vmmate_gpulock::gpu_test_guard!();
    let corpus = vmmate_dxbc::tests_support::corpus();
    if corpus.is_empty() {
        eprintln!("no DXBC corpus present; skipped");
        return;
    }
    let dev = Device::system_default().expect("Metal device");
    let (mut ok, mut failures) = (0, Vec::new());
    for (path, bytes) in &corpus {
        let Ok(c) = vmmate_dxbc::Container::parse(bytes) else {
            continue;
        };
        if c.program().is_none() {
            continue;
        }
        // the slot layout and texture records (VMMATE_GPU_RECORDS)
        for records in [false, true] {
            let opts = vmmate_dxbc::msl::Options {
                texture_records: records,
                ..Default::default()
            };
            let t = vmmate_dxbc::msl::translate_with(bytes, opts).expect("translates");
            if records && !t.source.contains("VmmTexRec") {
                continue;
            }
            match dev.compile(&t.source) {
                Ok(lib) if lib.has_function(t.entry) => ok += 1,
                Ok(_) => failures.push(format!("{}: entry {} missing", path.display(), t.entry)),
                Err(e) => failures.push(format!(
                    "{} (records {records}): {}\n--- msl ---\n{}",
                    path.display(),
                    e.lines().take(6).collect::<Vec<_>>().join("\n"),
                    t.source
                )),
            }
        }
    }
    eprintln!("{ok} compiled, {} failed", failures.len());
    if let Some(first) = failures.first() {
        panic!(
            "{} of {} shaders fail to compile; first:\n{first}",
            failures.len(),
            ok + failures.len()
        );
    }
}
