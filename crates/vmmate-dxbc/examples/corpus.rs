//! `corpus <dir> [--next] [--msl <out-dir>]`: translate every `*.dxbc` in `dir` (a
//! `VMMATE_D3D_DUMP` directory) as the executor does at CreateShader time and print one
//! line per distinct failure with its count and an example file: the translator's to-do
//! list for a real app. Geometry, hull and domain shaders are described alone (their draw
//! functions depend on the other stages); input layout blobs (no program chunk) are
//! skipped. `--next` translates with the executor's `VMMATE_DXBC_NEXT=1` classes on. With
//! `--msl`, the translated sources are written there too (for compiling them with Metal).
use std::collections::BTreeMap;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::msl::{Options, gs, tess};

fn main() {
    let usage = "usage: corpus <dir> [--next] [--msl <out-dir>]";
    let mut args = std::env::args().skip(1);
    let dir = args.next().expect(usage);
    let (mut next, mut msl_out) = (false, None);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--next" => next = true,
            "--msl" => msl_out = Some(std::path::PathBuf::from(args.next().expect(usage))),
            _ => panic!("{usage}"),
        }
    }
    let opts = Options {
        append_consume: next,
        ..Default::default()
    };
    let mut ok = 0usize;
    let mut fails: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "dxbc"))
        .collect();
    entries.sort();
    let t0 = std::time::Instant::now();
    let mut layouts = 0usize;
    for p in &entries {
        let bytes = std::fs::read(p).expect("read");
        let kind = match vmmate_dxbc::Container::parse(&bytes) {
            Ok(c) if c.program().is_none() => {
                layouts += 1;
                continue;
            }
            Ok(c) => c
                .program()
                .and_then(vmmate_dxbc::program_header)
                .map(|h| h.kind),
            Err(_) => None,
        };
        let r = match kind {
            Some(ShaderKind::Geometry) => gs::describe(&bytes).map(|(t, _)| t),
            Some(ShaderKind::Hull | ShaderKind::Domain) => tess::describe_with(&bytes, next),
            _ => vmmate_dxbc::msl::translate_with(&bytes, opts),
        };
        match r {
            Ok(t) => {
                ok += 1;
                if let Some(d) = &msl_out {
                    let name = p.file_stem().map(|s| s.to_string_lossy().to_string());
                    let _ = std::fs::write(
                        d.join(format!("{}.metal", name.unwrap_or_default())),
                        t.source,
                    );
                }
            }
            Err(e) => {
                let k = e.to_string();
                let ent = fails.entry(k).or_insert((0, p.display().to_string()));
                ent.0 += 1;
            }
        }
    }
    let shaders = entries.len() - layouts;
    println!(
        "{shaders} shaders ({layouts} input layouts skipped), {ok} translated, {} failed, {:.1} us/shader",
        shaders - ok,
        t0.elapsed().as_secs_f64() * 1e6 / entries.len().max(1) as f64
    );
    let mut v: Vec<_> = fails.into_iter().collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1.0));
    for (msg, (n, ex)) in v {
        println!("{n:6}  {msg}  ({ex})");
    }
}
