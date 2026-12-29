//! The DXIL translator board: translate every `.cso` under the given directories with both
//! binding models and compile the MSL with Metal. Opens a Metal device: run it under
//! `scripts/with-lock.sh gpu-tests`.
//!
//! `cargo run -p vmmate-metal --example dxil_board -- [--json out.json] <dir>...`
//!
//! Prints per-directory pass rates and the most common failure reasons.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn walk(d: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if p.extension().is_some_and(|x| x == "cso" || x == "dxil") {
            out.push(p);
        }
    }
}

fn root_options(bytes: &[u8]) -> Result<vmmate_dxil::Options, vmmate_dxil::Error> {
    let c = vmmate_dxil::container::Container::parse(bytes)?;
    let layout = match c.root_signature() {
        Some(r) => vmmate_dxil::rootsig::parse_rts0(r)?,
        None => vmmate_dxil::rootsig::synthesize(&vmmate_dxil::parse(bytes)?.info),
    };
    Ok(vmmate_dxil::Options {
        binding: vmmate_dxil::msl::Binding::Root(layout),
        ..Default::default()
    })
}

/// A short failure class: the error kind and its first words, numbers dropped.
fn class(e: &str) -> String {
    let words: Vec<&str> = e.split_whitespace().take(6).collect();
    words
        .join(" ")
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect()
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut json = None;
    if let Some(i) = args.iter().position(|a| a == "--json") {
        json = args.get(i + 1).cloned();
        args.drain(i..(i + 2).min(args.len()));
    }
    if args.is_empty() {
        eprintln!("usage: dxil_board [--json out.json] <dir>...");
        std::process::exit(2);
    }
    let Some(dev) = vmmate_metal::Device::system_default() else {
        eprintln!("no Metal device");
        std::process::exit(1);
    };
    let mut rows = Vec::new();
    let mut total = (0usize, 0usize, 0usize);
    for dir in &args {
        let mut files = Vec::new();
        walk(Path::new(dir), &mut files);
        files.sort();
        // per model: [translated, compiled]
        let mut counts = [[0usize; 2]; 2];
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        for f in &files {
            let Ok(bytes) = std::fs::read(f) else {
                continue;
            };
            let mut statuses = Vec::new();
            for (mi, model) in ["slots", "root"].into_iter().enumerate() {
                let opts = if model == "root" {
                    match root_options(&bytes) {
                        Ok(o) => o,
                        Err(e) => {
                            statuses.push(format!("{model}: root signature: {e}"));
                            continue;
                        }
                    }
                } else {
                    vmmate_dxil::Options::default()
                };
                let status = match vmmate_dxil::translate(&bytes, &opts) {
                    Ok(t) => {
                        counts[mi][0] += 1;
                        match dev.compile(&t.source) {
                            Ok(lib) if lib.has_function(&t.entry) => {
                                counts[mi][1] += 1;
                                continue;
                            }
                            Ok(_) => format!("{model}: entry missing"),
                            Err(e) => {
                                let first = e
                                    .lines()
                                    .find(|l| l.contains("error:"))
                                    .unwrap_or("compile error")
                                    .to_string();
                                let msg = first
                                    .split("error:")
                                    .nth(1)
                                    .unwrap_or(&first)
                                    .trim()
                                    .to_string();
                                format!("{model}: metal: {msg}")
                            }
                        }
                    }
                    Err(e) => format!("{model}: {e}"),
                };
                statuses.push(status);
            }
            for st in &statuses {
                *reasons.entry(class(st)).or_default() += 1;
            }
            rows.push((
                f.display().to_string(),
                if statuses.is_empty() {
                    "ok".to_string()
                } else {
                    statuses.join(" | ")
                },
            ));
        }
        println!(
            "{dir}: {} shaders; root model: {} translate, {} compile; slot model: {} translate, {} compile",
            files.len(),
            counts[1][0],
            counts[1][1],
            counts[0][0],
            counts[0][1]
        );
        let mut rs: Vec<_> = reasons.into_iter().collect();
        rs.sort_by_key(|x| std::cmp::Reverse(x.1));
        for (r, n) in rs.iter().take(30) {
            println!("  {n:5}  {r}");
        }
        total.0 += counts[1][1];
        total.1 += counts[0][1];
        total.2 += files.len();
    }
    println!(
        "total: {} shaders; root model compiles {}, slot model compiles {}",
        total.2, total.0, total.1
    );
    if let Some(j) = json {
        let mut s = String::from("[\n");
        for (i, (f, st)) in rows.iter().enumerate() {
            let esc = |x: &str| x.replace('\\', "\\\\").replace('"', "\\\"");
            s.push_str(&format!(
                "  {{\"file\": \"{}\", \"status\": \"{}\"}}{}\n",
                esc(f),
                esc(st),
                if i + 1 < rows.len() { "," } else { "" }
            ));
        }
        s.push_str("]\n");
        if let Err(e) = std::fs::write(&j, s) {
            eprintln!("{j}: {e}");
        }
    }
}
