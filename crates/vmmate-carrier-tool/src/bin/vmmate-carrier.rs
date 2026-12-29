// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier-tool/LICENSE)
//! `vmmate-carrier`: the engine build's carrier tool (docs/designs/opt-launch-shared-image.md,
//! "Step 1" and "Wiring").
//!
//!     vmmate-carrier write [--minos X.Y] <pe> <carrier>
//!         exit 0: written (unsigned; package.sh signs it); 2: not a carrier candidate (not native
//!         code, or no executable section); 3: native, but a shape the format refuses (logged; the
//!         loader keeps copying it); 1: error. Nothing is written unless 0. minos defaults to
//!         $MACOSX_DEPLOYMENT_TARGET (engine/macos-floor.sh exports it); without either it refuses.
//!     vmmate-carrier check <carrier> <pe>
//!         exit 0: the carrier matches the PE; 1: it does not, or an error.

use std::path::Path;
use std::process::ExitCode;
use vmmate_carrier_tool::{format, writer};

const USAGE: &str = "usage: vmmate-carrier write [--minos X.Y] <pe> <carrier>\n       vmmate-carrier check <carrier> <pe>";

fn write(minos: &str, pe: &Path, out: &Path) -> Result<ExitCode, String> {
    let minos = format::parse_version(minos).ok_or_else(|| format!("bad --minos {minos:?}"))?;
    let bytes = std::fs::read(pe).map_err(|e| format!("{}: {e}", pe.display()))?;
    let carrier = match writer::build(&bytes, minos) {
        Ok(c) => c,
        Err(e) if e.is_skip() || e.is_refused() => {
            eprintln!("vmmate-carrier: {}: skipped: {e}", pe.display());
            return Ok(ExitCode::from(if e.is_skip() { 2 } else { 3 }));
        }
        Err(e) => return Err(format!("{}: {e}", pe.display())),
    };
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}", std::process::id()));
    std::fs::write(&tmp, &carrier)
        .and_then(|()| std::fs::rename(&tmp, out))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", out.display())
        })?;
    Ok(ExitCode::SUCCESS)
}

fn check(carrier: &Path, pe: &Path) -> Result<ExitCode, String> {
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    writer::check(&read(carrier)?, &read(pe)?)
        .map_err(|e| format!("{}: {e}", carrier.display()))?;
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["write", "--minos", minos, pe, out] => write(minos, Path::new(pe), Path::new(out)),
        ["write", pe, out] => match std::env::var("MACOSX_DEPLOYMENT_TARGET") {
            Ok(minos) => write(&minos, Path::new(pe), Path::new(out)),
            Err(_) => Err(
                "no --minos and no MACOSX_DEPLOYMENT_TARGET (source engine/macos-floor.sh)".into(),
            ),
        },
        ["check", carrier, pe] => check(Path::new(carrier), Path::new(pe)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(64);
        }
    };
    result.unwrap_or_else(|e| {
        eprintln!("vmmate-carrier: {e}");
        ExitCode::FAILURE
    })
}
