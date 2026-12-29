//! The freeze leader under real Wine (contain2 review): a cold `run` on a clone of a reference
//! base (its wineserver daemonizes, setsid and all) keeps a leader in its sandbox instance for as
//! long as any process of the environment lives, so a stop at any moment can freeze it. Live:
//! needs the engine and a base, so it runs only with `VMMATE_LIVE=1` (optional
//! `VMMATE_LIVE_BASE`, default `win64-ref1`) and skips otherwise. One environment (an APFS
//! clone, destroyed at the end) and the run's own processes; nothing loops.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use vmmate::mcp;
use vmmate::runtime::Runtime;

fn call(rt: &Runtime, tool: &str, a: Value) -> vmmate::error::Result<Value> {
    mcp::dispatch(rt, tool, &a).map(|o| o.json)
}

#[derive(Debug, Default, Clone)]
struct Sample {
    ms: u128,
    others: usize,
    leaders: usize,
    server: bool,
}

#[test]
fn a_cold_wine_run_keeps_its_leader_while_anything_of_it_lives() {
    // headless Wine may still open Metal clients
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var("VMMATE_LIVE").as_deref() != Ok("1") {
        eprintln!("leader_wine: skipped (set VMMATE_LIVE=1)");
        return;
    }
    let base = std::env::var("VMMATE_LIVE_BASE").unwrap_or_else(|_| "win64-ref1".into());
    let home = vmmate::default_home();
    if !home.join("bases").join(&base).is_dir() {
        eprintln!("leader_wine: skipped (no base {base})");
        return;
    }
    // SAFETY: the only test in this binary, before any thread of it starts: a cold run (no warm
    // session), so the run's own sandbox instance holds its wineserver.
    unsafe { std::env::set_var("VMMATE_WARM_SESSION_S", "0") };
    // leaders as the vmmate binary has them: the host copy and the leader next to it
    vmmate::envhost::enable(PathBuf::from(env!("CARGO_BIN_EXE_vmmate")));
    let engine = vmmate::engine_from_env(&home);
    let engine_root = vmmate::policy::real_path(engine.install_root());
    let libexec = vmmate::policy::real_path(&home.join("libexec"));
    let rt = Runtime::open(home.clone(), engine, vmmate::find_helpers()).expect("runtime");
    let e = call(&rt, "env_create", json!({"base": base})).unwrap();
    let id = e["env"].as_str().unwrap().to_string();
    let dir = vmmate::policy::real_path(&PathBuf::from(e["dir"].as_str().unwrap()));
    let done = AtomicBool::new(false);
    let (r, samples) = std::thread::scope(|sc| {
        let poll = sc.spawn(|| {
            let t0 = Instant::now();
            let mut v: Vec<Sample> = Vec::new();
            while !done.load(Ordering::SeqCst) {
                let sd = vmmate::env::wine_server_dir(&dir)
                    .ok()
                    .map(|d| vmmate::policy::real_path(&d))
                    .filter(|d| d.is_dir());
                let all = vmmate::run::sandboxed_pids_in(&dir, &engine_root, sd.as_deref());
                let leaders =
                    vmmate::leader::leaders_in(&dir, &engine_root, sd.as_deref(), &libexec);
                let others: Vec<i32> = all.into_iter().filter(|p| !leaders.contains(p)).collect();
                let server = others.iter().any(|&p| {
                    vmmate::run::process_exe(p).is_some_and(|e| {
                        e.file_name()
                            .is_some_and(|n| n.to_string_lossy().contains("server"))
                    })
                });
                v.push(Sample {
                    ms: t0.elapsed().as_millis(),
                    others: others.len(),
                    leaders: leaders.len(),
                    server,
                });
                std::thread::sleep(Duration::from_millis(5));
            }
            v
        });
        // about a second of work, long enough for the server to daemonize and serve
        let r = call(
            &rt,
            "run",
            json!({"env": id, "exe": "C:\\windows\\system32\\cmd.exe",
                   "args": ["/c", "for /l %i in (1,1,30000) do @rem"], "timeout_ms": 120000}),
        );
        done.store(true, Ordering::SeqCst);
        (r, poll.join().unwrap())
    });
    let destroyed = call(&rt, "env_destroy", json!({"env": id}));
    let r = r.expect("run");
    destroyed.expect("destroy");
    assert_eq!(r["session"]["mode"], "cold", "{r}");
    let first = samples
        .iter()
        .position(|s| s.leaders > 0)
        .unwrap_or_else(|| panic!("no leader seen in {} samples: {r}", samples.len()));
    // from its first sight on, no sample shows the environment's processes without a leader
    let bare: Vec<&Sample> = samples[first..]
        .iter()
        .filter(|s| s.others > 0 && s.leaders == 0)
        .collect();
    let with_server = samples[first..]
        .iter()
        .filter(|s| s.server && s.leaders > 0)
        .count();
    eprintln!(
        "samples {} (first leader at {} ms), with the server and a leader {}, bare {}",
        samples.len(),
        samples[first].ms,
        with_server,
        bare.len()
    );
    assert!(with_server > 0, "the wineserver ran under a leader");
    assert!(bare.is_empty(), "processes without a leader: {bare:?}");
    // the run's stop found every process frozen: no `containment_not_frozen` in its record
    let run_id = r["run"].as_str().expect("the run's id");
    let rec: Value = serde_json::from_slice(
        &std::fs::read(home.join("runs").join(run_id).join("record/run.json")).unwrap(),
    )
    .unwrap();
    let events: Vec<&str> = rec["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        !events.contains(&"containment_not_frozen"),
        "unfrozen processes at the run's stop: {rec}"
    );
}
