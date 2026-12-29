//! Print the findings of the scan for a prefix's user.reg and system.reg:
//! `cargo run -p vmmate-regscan --example scan -- <prefix>`. The tracing and load-order
//! predicates are simple stand-ins for the controller's (a value naming WINEDEBUG, WINEDLLPATH,
//! WINESERVER, DYLD_*, __CX_UNIX_* or VMMATE_NT_TRACE*, or a native load order); vmmate's own
//! entries and game choices are never exempt here. The controller's preflight is the reference.

fn native(order: &str) -> bool {
    order
        .split([',', ' ', '\t'])
        .any(|t| t.starts_with(['n', 'N']))
}

fn tracing(name: &str, value: &str) -> bool {
    match name {
        "WINEDEBUG" | "WINEDLLPATH" | "WINESERVER" => true,
        "WINEDLLOVERRIDES" | "__CX_UNIX_WINEDLLOVERRIDES" => value
            .split(';')
            .filter_map(|e| e.split_once('='))
            .any(|(_, o)| native(o)),
        _ => ["VMMATE_NT_TRACE", "__CX_UNIX_", "DYLD_"]
            .iter()
            .any(|p| name.starts_with(p)),
    }
}

fn main() {
    let Some(prefix) = std::env::args_os().nth(1) else {
        eprintln!("usage: scan <prefix>");
        std::process::exit(2);
    };
    let prefix = std::path::PathBuf::from(prefix);
    let policy = vmmate_regscan::Policy {
        tracing_var: &tracing,
        native_order: &native,
        own_ok: &|_| false,
        game_choice: None,
    };
    let mut out = vmmate_regscan::Findings::new();
    for (file, user) in [("user.reg", true), ("system.reg", false)] {
        match std::fs::read(prefix.join(file)) {
            Ok(b) => vmmate_regscan::scan(file, user, &b, &policy, &mut out),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                out.push(format!("{file} (unreadable: {e})"));
            }
        }
    }
    let found = out.into_vec();
    for f in &found {
        println!("{}", f.escape_debug());
    }
    println!("{} finding(s)", found.len());
}
