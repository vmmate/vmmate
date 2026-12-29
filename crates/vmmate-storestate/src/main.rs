//! vmmate-storestate <steam|battlenet|epic|gog|ea> <drive_c> [--since UNIX]
//! vmmate-storestate mac-steam <Mac Steam data folder> [--marker TEXT]
//! One JSON object on stdout; exit 2 on a usage error.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        a.iter()
            .position(|x| x == name)
            .and_then(|i| a.get(i + 1))
            .cloned()
    };
    let (Some(store), Some(dir)) = (a.first(), a.get(1)) else {
        eprintln!(
            "usage: vmmate-storestate <steam|battlenet|epic|gog|ea|mac-steam> <dir> [--since UNIX] [--marker TEXT]"
        );
        return ExitCode::from(2);
    };
    let out = if store == "mac-steam" {
        vmmate_storestate::macsteam::state(
            Path::new(dir),
            &flag("--marker").unwrap_or_else(|| "/Applications/vmmate/".into()),
        )
    } else {
        let since = flag("--since").and_then(|s| s.parse().ok()).unwrap_or(0);
        match vmmate_storestate::state(store, Path::new(dir), since) {
            Some(v) => v,
            None => {
                eprintln!(
                    "unknown store {store:?}; one of {:?} or mac-steam",
                    vmmate_storestate::STORES
                );
                return ExitCode::from(2);
            }
        }
    };
    println!("{out}");
    ExitCode::SUCCESS
}
