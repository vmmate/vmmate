// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The native vmmate-server process (arm64): started by the wineserver (patch 0046) with its
//! control socket on fd 3; serves the registry family over the rings (src/server).

pub use vmmate_server::{client, dclose, layout, local, proto, shmobj, writer};

#[path = "../server/mod.rs"]
mod server;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a = |i: usize| -> &std::path::Path { args[i].as_ref() };
    let opt = |i: usize| args.get(i).map(|s| -> &std::path::Path { s.as_ref() });
    match (args.get(1).map(String::as_str), args.len()) {
        (Some("--roundtrip"), 4) => std::process::exit(server::roundtrip(a(2), a(3))),
        (Some("--savebench"), 5 | 6) => {
            let secs: f64 = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(10.0);
            std::process::exit(server::savebench(a(2), a(3), a(4), secs));
        }
        (Some("--membench"), 4 | 5) => std::process::exit(server::membench(a(2), a(3), opt(4))),
        (Some("--loadbench"), 5 | 6) => {
            let n: usize = args[4].parse().unwrap_or(10);
            std::process::exit(server::loadbench(a(2), a(3), n, opt(5)));
        }
        (Some("--hive-snapshot"), 3) => std::process::exit(server::hive_snapshot_cli(a(2), None)),
        (Some("--hive-snapshot"), 5) => {
            std::process::exit(server::hive_snapshot_cli(a(2), Some((a(3), a(4)))))
        }
        _ => {}
    }
    std::process::exit(server::main_ctl(3));
}
