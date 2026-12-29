//! Write the golden kernels for the Mac acceptance test:
//! per kernel and for all three together, NAME.metallib, NAME.ll (our printer) and NAME.bc (the
//! bare bitcode), plus cases.txt with the dispatches, their buffer files and expected outputs.
//!
//!   cargo run -p vmmate-air --example air-golden -- <out-dir> [metal31|metal32]

use std::fmt::Write;
use std::path::PathBuf;

use vmmate_air::air::AirTarget;
use vmmate_air::bitcode::{self, BitcodeOptions};
use vmmate_air::{golden, text};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next().map(PathBuf::from) else {
        eprintln!("usage: air-golden <out-dir> [metal31|metal32]");
        std::process::exit(2);
    };
    let target = match args.next().as_deref() {
        None | Some("metal31") => AirTarget::metal31(),
        Some("metal32") => AirTarget::metal32(),
        Some(other) => {
            eprintln!("unknown target {other}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(&dir, &target) {
        eprintln!("air-golden: {e}");
        std::process::exit(1);
    }
}

fn run(dir: &std::path::Path, target: &AirTarget) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let write = |name: &str, data: &[u8]| {
        std::fs::write(dir.join(name), data).map_err(|e| format!("{name}: {e}"))
    };
    let bare = BitcodeOptions {
        darwin_wrapper: false,
        ..Default::default()
    };
    let kernels = [
        Some(golden::FILL),
        Some(golden::SAXPY),
        Some(golden::REDUCE),
        None,
    ];
    for k in kernels {
        let name = k.unwrap_or("air_golden_all");
        let m = golden::module(target, k);
        write(&format!("{name}.ll"), text::print(&m).as_bytes())?;
        write(
            &format!("{name}.bc"),
            &bitcode::write(&m, &bare).map_err(|e| e.to_string())?,
        )?;
        write(
            &format!("{name}.metallib"),
            &golden::library(target, k, &BitcodeOptions::default())?,
        )?;
    }
    let mut cases = String::new();
    let _ = writeln!(
        cases,
        "# kernel library grid threadgroup buffer=index:init-file[:expect-file]..."
    );
    for c in golden::cases() {
        let mut line = format!(
            "{} {}.metallib {} {}",
            c.kernel, c.kernel, c.grid, c.threadgroup
        );
        for b in &c.buffers {
            let init = format!("{}.b{}.init.bin", c.kernel, b.index);
            write(&init, &b.init)?;
            let _ = write!(line, " buffer={}:{}", b.index, init);
            if let Some(e) = &b.expect {
                let exp = format!("{}.b{}.expect.bin", c.kernel, b.index);
                write(&exp, e)?;
                let _ = write!(line, ":{exp}");
            }
        }
        let _ = writeln!(cases, "{line}");
        // the same dispatch from the three-kernel library
        let all = line.replacen(
            &format!("{}.metallib", c.kernel),
            "air_golden_all.metallib",
            1,
        );
        let _ = writeln!(cases, "{all}");
    }
    write("cases.txt", cases.as_bytes())
}
