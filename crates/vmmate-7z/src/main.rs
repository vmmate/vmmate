//! `vmmate-7z` — list / test / extract a .7z or 7z SFX (diagnostics and benchmarks).
//!
//! Usage: vmmate-7z l <archive> | t <archive> | x <archive> <dest-dir> [threads]

use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use vmmate_7z::{Archive, Limits};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: vmmate-7z l|t|x <archive> [dest] [threads]");
        return ExitCode::from(2);
    }
    let mut limits = Limits::default();
    let threads_arg = if args[1] == "x" {
        args.get(4)
    } else {
        args.get(3)
    };
    if let Some(t) = threads_arg.and_then(|t| t.parse().ok()) {
        limits.threads = t;
    }
    let t0 = Instant::now();
    let a = match Archive::open(Path::new(&args[2]), limits) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let opened = t0.elapsed();
    let r = match args[1].as_str() {
        "l" => {
            println!("archive offset: {}", a.archive_offset());
            if let Some(c) = a.sfx_config() {
                for (k, v) in &c.entries {
                    println!("sfx {k} = {v}");
                }
            }
            for (i, (f, m)) in a.folders().iter().zip(a.folder_methods()).enumerate() {
                println!(
                    "folder {i}: {m} unpack={} props={:?}",
                    f.unpack_size(),
                    f.coders
                        .iter()
                        .map(|c| c
                            .props
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>())
                        .collect::<Vec<_>>()
                );
            }
            let files = a.entries().iter().filter(|e| !e.is_dir).count();
            let bytes: u64 = a.entries().iter().map(|e| e.size).sum();
            println!(
                "entries: {} files: {files} bytes: {bytes}",
                a.entries().len()
            );
            return ExitCode::SUCCESS;
        }
        "t" => a.test(),
        "x" => match args.get(3) {
            Some(d) => a.extract(Path::new(d)),
            None => {
                eprintln!("x needs a destination directory");
                return ExitCode::from(2);
            }
        },
        other => {
            eprintln!("unknown command {other}");
            return ExitCode::from(2);
        }
    };
    match r {
        Ok(rep) => {
            println!(
                "ok: {} files, {} dirs, {} bytes, {} folders, {} skipped; header {:.3}s total {:.3}s",
                rep.files,
                rep.dirs,
                rep.bytes,
                rep.folders,
                rep.skipped.len(),
                opened.as_secs_f64(),
                t0.elapsed().as_secs_f64()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}
