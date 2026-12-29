//! Destroying an environment under a running call (design 7A): the call
//! stops and the destroy finishes in well under 500 ms, nothing is left in the deleted
//! directory, no engine process survives. Live: needs the engine and a base, so it runs
//! only with `VMMATE_LIVE=1` (plus `VMMATE_WINE_APP`, optional `VMMATE_LIVE_BASE`,
//! default `win64-v2-full-strip3`) and skips otherwise.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vmmate::mcp;
use vmmate::runtime::Runtime;

const TARGET: Duration = Duration::from_millis(500);

fn live() -> Option<String> {
    if std::env::var("VMMATE_LIVE").as_deref() != Ok("1") {
        eprintln!("destroy_live: skipped (set VMMATE_LIVE=1 and VMMATE_WINE_APP)");
        return None;
    }
    let base = std::env::var("VMMATE_LIVE_BASE").unwrap_or_else(|_| "win64-v2-full-strip3".into());
    if !vmmate::default_home().join("bases").join(&base).is_dir() {
        eprintln!("destroy_live: skipped (no base {base})");
        return None;
    }
    Some(base)
}

fn open() -> Runtime {
    let home = vmmate::default_home();
    let engine = vmmate::engine_from_env(&home);
    Runtime::open(home, engine, vmmate::find_helpers()).expect("runtime")
}

/// No process of this user still has its working directory inside `dir`.
fn nothing_left_in(dir: &Path) -> bool {
    vmmate::run::engine_pids_in(dir, |_| true).is_empty() && !dir.exists()
}

fn call(rt: &Runtime, tool: &str, a: Value) -> vmmate::error::Result<Value> {
    mcp::dispatch(rt, tool, &a).map(|o| o.json)
}

/// The recipe runner's path: two threads on one runtime, a destroy under a launch.
#[test]
fn destroy_under_launch_is_prompt_in_process() {
    // launches Wine (GPU clients) and may reach Metal via the real home's GPU identity
    vmmate_gpulock::gpu_test_guard!();
    let Some(base) = live() else { return };
    let rt = open();
    let e = call(&rt, "env_create", json!({"base": base})).unwrap();
    let id = e["env"].as_str().unwrap().to_string();
    let dir = PathBuf::from(e["dir"].as_str().unwrap());
    let (launch, destroy_ms, launch_left_ms) = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let r = call(
                &rt,
                "launch",
                json!({"env": id, "exe": "C:\\windows\\notepad.exe", "ready_ms": 15000}),
            );
            (r, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(400));
        let t = Instant::now();
        let d = call(&rt, "env_destroy", json!({"env": id})).unwrap();
        let destroy_ms = t.elapsed();
        assert_eq!(d["destroyed"], true, "{d}");
        eprintln!("in-process destroy timings: {}", d["timings_ms"]);
        let (r, ended) = h.join().unwrap();
        (r, destroy_ms, ended.saturating_duration_since(t))
    });
    eprintln!(
        "in-process: destroy {destroy_ms:?}, launch returned {launch_left_ms:?} after it: {launch:?}"
    );
    // The launch either finished its window before the destroy or stopped for it.
    if let Err(e) = &launch {
        assert_eq!(e.kind(), "env_destroyed", "{e}");
    }
    assert!(destroy_ms < TARGET, "destroy took {destroy_ms:?}");
    assert!(launch_left_ms < TARGET, "launch went on {launch_left_ms:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(nothing_left_in(&dir), "{} left behind", dir.display());
    // Nothing new is accepted on it.
    let again = call(&rt, "windows", json!({"env": id})).unwrap_err();
    assert!(
        matches!(again.kind(), "env_destroyed" | "not_found"),
        "{again}"
    );
}

/// A destroy under a helper request (a `wait_window` polling `windows`).
#[test]
fn destroy_under_a_helper_wait_is_prompt() {
    // launches Wine (GPU clients) and may reach Metal via the real home's GPU identity
    vmmate_gpulock::gpu_test_guard!();
    let Some(base) = live() else { return };
    let rt = open();
    let e = call(&rt, "env_create", json!({"base": base})).unwrap();
    let id = e["env"].as_str().unwrap().to_string();
    let dir = PathBuf::from(e["dir"].as_str().unwrap());
    call(
        &rt,
        "launch",
        json!({"env": id, "exe": "C:\\windows\\notepad.exe", "ready_ms": 8000}),
    )
    .unwrap();
    let (waited, destroy_ms, left_ms) = std::thread::scope(|sc| {
        let h = sc.spawn(|| {
            let r = call(
                &rt,
                "wait_window",
                json!({"env": id, "title": "no such window", "timeout_ms": 20000}),
            );
            (r, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(600));
        let t = Instant::now();
        call(&rt, "env_destroy", json!({"env": id})).unwrap();
        let destroy_ms = t.elapsed();
        let (r, ended) = h.join().unwrap();
        (r, destroy_ms, ended.saturating_duration_since(t))
    });
    eprintln!(
        "helper wait: destroy {destroy_ms:?}, wait returned {left_ms:?} after it: {waited:?}"
    );
    assert!(waited.is_err());
    assert!(destroy_ms < TARGET, "destroy took {destroy_ms:?}");
    assert!(left_ms < TARGET, "wait_window went on {left_ms:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(nothing_left_in(&dir), "{} left behind", dir.display());
}

/// An agent's path: `vmmate mcp`, a launch, then an env_destroy that arrives while the
/// launch holds the environment's gate.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "runs the vmmate binary under test, not an engine"
)]
fn destroy_under_launch_is_prompt_over_mcp() {
    let Some(base) = live() else { return };
    let mut p = Command::new(env!("CARGO_BIN_EXE_vmmate"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = p.stdin.take().unwrap();
    let mut out = BufReader::new(p.stdout.take().unwrap());
    let mut send = |id: i64, name: &str, args: Value| {
        let m = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}});
        writeln!(stdin, "{m}").unwrap();
        stdin.flush().unwrap();
    };
    let mut read = || -> Value {
        let mut l = String::new();
        out.read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap()
    };
    send(1, "env_create", json!({"base": base}));
    let e = read()["result"]["structuredContent"].clone();
    let id = e["env"].as_str().unwrap().to_string();
    let dir = PathBuf::from(e["dir"].as_str().unwrap());
    send(
        2,
        "launch",
        json!({"env": id, "exe": "C:\\windows\\notepad.exe", "ready_ms": 15000}),
    );
    std::thread::sleep(Duration::from_millis(400));
    let t = Instant::now();
    send(3, "env_destroy", json!({"env": id}));
    let mut got = std::collections::HashMap::new();
    while got.len() < 2 {
        let r = read();
        got.insert(r["id"].as_i64().unwrap(), (r, t.elapsed()));
    }
    drop(stdin);
    let _ = p.wait();
    let (d, d_ms) = &got[&3];
    let (l, l_ms) = &got[&2];
    eprintln!(
        "mcp: destroy replied after {d_ms:?}, launch after {l_ms:?}: {}",
        l["result"]["structuredContent"]
    );
    assert_eq!(d["result"]["structuredContent"]["destroyed"], true, "{d}");
    assert_eq!(
        l["result"]["structuredContent"]["error"]["kind"], "env_destroyed",
        "{l}"
    );
    assert!(*d_ms < TARGET, "destroy took {d_ms:?}");
    assert!(*l_ms < TARGET, "launch went on {l_ms:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(nothing_left_in(&dir), "{} left behind", dir.display());
}
