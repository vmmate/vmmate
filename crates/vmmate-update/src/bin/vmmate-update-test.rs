//! The updater's local test harness (scripts/test-updater.sh). Not shipped: package.sh copies
//! named binaries only. It plays the old app (check, download, verify, install, start the
//! finisher), the finisher, and, copied into test bundles, the new app's two executables:
//!
//!   vmmate-update-test update --feed URL --key HEX --app APP --state DIR --policy P --id ID [--team T] [--build N]
//!   vmmate-update-test check  --feed URL --key HEX --app APP --state DIR --id ID [--team T]
//!   vmmate-update-test finish JOURNAL [--txn TXN]
//!   vmmate-update-test verify-app APP --policy release|devid-test|adhoc-test --id ID [--team T] [--offline]
//!   vmmate-update-test extract ZIP DEST
//!   vmmate-update-test feed-verify FEED --key HEX --feed-url URL --id ID [--team T] [--loopback]
//!   vmmate-update-test compatdb-verify ENVELOPE --key HEX [--built-in N] [--app-build N]
//!
//! As `Contents/MacOS/vmmate` in a test bundle it answers `--version` ("vmmate <version>",
//! or exit 1 when the bundle has Resources/broken-controller); as `vmmate-statusbar` it
//! confirms its start in the journal (or exits at once when the bundle has Resources/no-start)
//! and appends what it learned to `<journal dir>/starts.log`.

#[cfg(target_os = "macos")]
fn main() {
    std::process::exit(harness::main());
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("macOS only");
    std::process::exit(2);
}

#[cfg(target_os = "macos")]
mod harness {
    use std::path::{Path, PathBuf};
    use vmmate_update::*;

    fn arg(args: &[String], name: &str) -> Option<String> {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1).cloned())
    }
    fn need(args: &[String], name: &str) -> String {
        arg(args, name).unwrap_or_else(|| {
            eprintln!("missing {name}");
            std::process::exit(2)
        })
    }
    fn flag(args: &[String], name: &str) -> bool {
        args.iter().any(|a| a == name)
    }

    fn timing(args: &[String]) -> Timing {
        let mut t = Timing::default();
        let secs = |name: &str| {
            arg(args, name).map(|n| {
                let s: u64 = n.parse().unwrap_or_else(|_| {
                    eprintln!("bad {name}");
                    std::process::exit(2)
                });
                std::time::Duration::from_secs(s)
            })
        };
        if let Some(d) = secs("--hang-s") {
            t.hang_after = d;
        }
        if let Some(d) = secs("--gone-s") {
            t.gone_grace = d;
        }
        if let Some(d) = secs("--cap-s") {
            t.startup_cap = d;
        }
        if let Some(d) = secs("--settle-s") {
            t.settle = d;
        }
        t
    }

    fn policy(args: &[String]) -> Policy {
        let id = need(args, "--id");
        let team = arg(args, "--team").unwrap_or_else(|| keys::TEAM_ID.into());
        let mut p = match arg(args, "--policy").as_deref() {
            Some("release") => Policy::release(&id, &team),
            Some("devid-test") | None => Policy::developer_id_test(&id, &team),
            Some("adhoc-test") => Policy {
                identifier: id,
                team_id: String::new(),
                developer_id: false,
                notarized: false,
                hardened_runtime: true,
                network: false,
            },
            Some(o) => {
                eprintln!("unknown policy {o}");
                std::process::exit(2)
            }
        };
        if flag(args, "--offline") {
            p.network = false;
        }
        p
    }

    fn config(args: &[String]) -> Config {
        let key = PublicKey::from_hex(&need(args, "--key")).unwrap_or_else(|| {
            eprintln!("bad --key");
            std::process::exit(2)
        });
        let pol = policy(args);
        Config {
            feed_url: need(args, "--feed"),
            keys: vec![key],
            compatdb_keys: vec![],
            expect: Expect {
                product: keys::PRODUCT.into(),
                channel: keys::CHANNEL.into(),
                bundle_id: pol.identifier.clone(),
                team_id: arg(args, "--team").unwrap_or_else(|| keys::TEAM_ID.into()),
                allow_loopback_http: true,
            },
            policy: pol,
            state_dir: PathBuf::from(need(args, "--state")),
        }
    }

    fn say(v: serde_json::Value) {
        println!("{v}");
    }

    pub fn main() -> i32 {
        let args: Vec<String> = std::env::args().collect();
        let exe = std::env::current_exe()
            .ok()
            .and_then(|e| e.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        match exe.as_str() {
            "vmmate" => return stub_controller(&args),
            "vmmate-statusbar" => return stub_app(&args),
            _ => {}
        }
        let rest = &args[1..];
        match rest.first().map(String::as_str) {
            Some("check") => {
                let cfg = config(rest);
                let app = PathBuf::from(need(rest, "--app"));
                let cur = match AppVersion::of_bundle(&app) {
                    Ok(v) => v,
                    Err(e) => return fail(&e),
                };
                match check(&cfg, &cur, install::now_s()) {
                    Ok(Check::Available { feed }) => {
                        say(
                            serde_json::json!({"available": feed.release.version.to_string(), "sequence": feed.sequence}),
                        );
                        0
                    }
                    Ok(Check::UpToDate { feed }) => {
                        say(
                            serde_json::json!({"up_to_date": cur.to_string(), "feed": feed.release.version.to_string(), "sequence": feed.sequence}),
                        );
                        0
                    }
                    Err(e) => fail(&e),
                }
            }
            Some("update") => update(rest),
            Some("finish") => {
                let j = PathBuf::from(rest.get(1).cloned().unwrap_or_default());
                let expected_txn = arg(rest, "--txn");
                let t = timing(rest);
                match install::finish(&j, expected_txn.as_deref(), Launch::Exec, &t) {
                    Ok(s) => {
                        say(serde_json::json!({"finish": format!("{s:?}")}));
                        0
                    }
                    Err(e) => fail(&e),
                }
            }
            Some("verify-app") => {
                let app = PathBuf::from(rest.get(1).cloned().unwrap_or_default());
                let p = policy(rest);
                let t0 = std::time::Instant::now();
                match codesign::verify(&app, &p) {
                    Ok(s) => {
                        say(
                            serde_json::json!({"verified": app, "team": s.team_id, "flags": format!("{:#x}", s.flags), "requirement": p.requirement(), "ms": t0.elapsed().as_millis() as u64}),
                        );
                        0
                    }
                    Err(e) => fail(&e),
                }
            }
            Some("extract") => {
                let (z, d) = (
                    PathBuf::from(rest.get(1).cloned().unwrap_or_default()),
                    PathBuf::from(rest.get(2).cloned().unwrap_or_default()),
                );
                let f = match std::fs::File::open(&z) {
                    Ok(f) => f,
                    Err(e) => return fail(&e.to_string()),
                };
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                let lim = zip::Limits {
                    top: install::BUNDLE_DIR.into(),
                    max_entries: 200_000,
                    max_total: feed::MAX_INSTALLED_BYTES,
                };
                let t0 = std::time::Instant::now();
                match zip::extract(&f, len, &d, &lim) {
                    Ok(s) => {
                        say(
                            serde_json::json!({"files": s.files, "dirs": s.dirs, "links": s.links, "bytes": s.bytes, "skipped": s.skipped, "ms": t0.elapsed().as_millis() as u64}),
                        );
                        0
                    }
                    Err(e) => fail(&e),
                }
            }
            Some("feed-verify") => {
                let bytes = match std::fs::read(rest.get(1).cloned().unwrap_or_default()) {
                    Ok(b) => b,
                    Err(e) => return fail(&e.to_string()),
                };
                let key = PublicKey::from_hex(&need(rest, "--key"));
                let ex = Expect {
                    product: keys::PRODUCT.into(),
                    channel: keys::CHANNEL.into(),
                    bundle_id: need(rest, "--id"),
                    team_id: arg(rest, "--team").unwrap_or_else(|| keys::TEAM_ID.into()),
                    // as the shipped app: plain HTTP only for local tests that ask for it
                    allow_loopback_http: flag(rest, "--loopback"),
                };
                // as the shipped app: only the recovery key may revoke
                let trust = feed::KeyTrust {
                    revokers: keys::revoker_ids(),
                    revoked: vec![],
                };
                match feed::verify_with(
                    &bytes,
                    key.as_slice(),
                    &trust,
                    &ex,
                    &need(rest, "--feed-url"),
                    0,
                    install::now_s(),
                ) {
                    Ok(f) => {
                        say(
                            serde_json::json!({"feed_ok": f.release.version.to_string(), "sequence": f.sequence, "url": f.release.url, "size": f.release.size, "key_id": f.key_id, "revoked_keys": f.revoked_keys, "security_build": f.security_build,
                                "earlier": f.earlier.iter().map(|r| serde_json::json!({"version": r.version.to_string(), "url": r.url, "size": r.size})).collect::<Vec<_>>()}),
                        );
                        0
                    }
                    Err(e) => fail(&e.to_string()),
                }
            }
            Some("compatdb-verify") => {
                let bytes = match std::fs::read(rest.get(1).cloned().unwrap_or_default()) {
                    Ok(b) => b,
                    Err(e) => return fail(&e.to_string()),
                };
                let key = PublicKey::from_hex(&need(rest, "--key"));
                let num = |name: &str| {
                    arg(rest, name).map_or(0, |n| {
                        n.parse().unwrap_or_else(|_| {
                            eprintln!("bad {name}");
                            std::process::exit(2)
                        })
                    })
                };
                // as the shipped app (no floor: a fresh Mac); --app-build defaults to any app
                let a = compatdb::Against {
                    product: keys::PRODUCT,
                    channel: keys::CHANNEL,
                    built_in: num("--built-in"),
                    floor: 0,
                    app_build: arg(rest, "--app-build").map_or(u64::MAX, |_| num("--app-build")),
                    now: install::now_s(),
                    revoked: &[],
                };
                match compatdb::verify(&bytes, key.as_slice(), &a) {
                    Ok(v) => {
                        say(
                            serde_json::json!({"compatdb_ok": v.sequence, "expires": v.expires, "min_app_build": v.min_app_build, "db_bytes": v.db.len()}),
                        );
                        0
                    }
                    Err(e) => fail(&e.to_string()),
                }
            }
            _ => {
                eprintln!("see the header of crates/vmmate-update/src/bin/vmmate-update-test.rs");
                2
            }
        }
    }

    fn fail(e: &str) -> i32 {
        say(serde_json::json!({"error": e}));
        1
    }

    /// The old app's whole path: check, download, verify, stop (nothing runs from a test
    /// bundle but ourselves), install, start the finisher detached, exit.
    fn update(args: &[String]) -> i32 {
        let cfg = config(args);
        let app = PathBuf::from(need(args, "--app"));
        let cur = match AppVersion::of_bundle(&app) {
            Ok(v) => v,
            Err(e) => return fail(&e),
        };
        let feed = match check(&cfg, &cur, install::now_s()) {
            Ok(Check::Available { feed }) => feed,
            Ok(Check::UpToDate { .. }) => return fail("no update offered"),
            Err(e) => return fail(&e),
        };
        // --build N: an earlier version of the feed instead of the newest
        let build = arg(args, "--build");
        let Some(rel) = std::iter::once(&feed.release)
            .chain(&feed.earlier)
            .find(|r| {
                build
                    .as_ref()
                    .is_none_or(|b| *b == r.version.build.to_string())
            })
        else {
            return fail("the feed names no such build");
        };
        if !rel.version.newer_than(&cur) {
            return fail("not newer than the app");
        }
        say(serde_json::json!({"step": "available", "version": rel.version.to_string()}));
        let dl = match download(&cfg, rel, &|_, _| {}, &|| false) {
            Ok(d) => d,
            Err(e) => return fail(&e),
        };
        say(serde_json::json!({"step": "downloaded", "bytes": dl.len}));
        let staged = prepare(&cfg, &dl, rel, &app);
        dl.discard();
        let staged = match staged {
            Ok(s) => s,
            Err(e) => return fail(&e),
        };
        say(serde_json::json!({"step": "verified", "staged": staged.app}));
        match install::bundle_processes_checked(&app) {
            Ok(others) if others.is_empty() => {}
            Ok(others) => {
                staged.discard();
                return fail(&format!("processes still run from the app: {others:?}"));
            }
            Err(e) => {
                staged.discard();
                return fail(&format!("could not check running processes: {e}"));
            }
        }
        let fail_after = flag(args, "--fail-after-swap");
        let inject = |_: &Path| -> Result<(), String> {
            if fail_after {
                Err("injected failure after the swap".into())
            } else {
                Ok(())
            }
        };
        let j = match vmmate_update::install(&cfg, staged, &app, &cur, Some(&inject)) {
            Ok(j) => j,
            Err(e) => return fail(&e),
        };
        say(serde_json::json!({"step": "installed", "backup": j.backup(), "txn": j.txn}));
        if flag(args, "--no-relaunch") {
            // a real release bundle: its app is not started from a test
            return 0;
        }
        // The finisher runs from the backup in the real app; here it is this harness.
        let me = std::env::current_exe().expect("own path");
        let log = cfg.state_dir.join("finish.log");
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("finish log");
        let mut cmd = std::process::Command::new(me);
        cmd.arg("finish")
            .arg(cfg.journal_path())
            .arg("--txn")
            .arg(&j.txn);
        for k in ["--hang-s", "--gone-s", "--cap-s", "--settle-s"] {
            if let Some(v) = arg(args, k) {
                cmd.arg(k).arg(v);
            }
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(out.try_clone().expect("log"))
            .stderr(out);
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        match cmd.spawn() {
            Ok(c) => {
                say(serde_json::json!({"step": "relaunching", "finisher_pid": c.id()}));
                0
            }
            Err(e) => fail(&e.to_string()),
        }
    }

    fn own_app() -> Option<PathBuf> {
        install::running_app()
    }

    fn stub_controller(args: &[String]) -> i32 {
        let Some(app) = own_app() else { return 3 };
        if args.get(1).map(String::as_str) != Some("--version") {
            return 2;
        }
        if app.join("Contents/Resources/broken-controller").exists() {
            eprintln!("broken controller (test bundle)");
            return 1;
        }
        match AppVersion::of_bundle(&app) {
            Ok(v) => {
                println!("vmmate {}", v.text);
                0
            }
            Err(_) => 1,
        }
    }

    fn stub_app(args: &[String]) -> i32 {
        if args.get(1).map(String::as_str) == Some("linger") {
            std::thread::sleep(std::time::Duration::from_secs(60));
            return 0;
        }
        let Some(app) = own_app() else { return 3 };
        if app.join("Contents/Resources/no-start").exists() {
            return 1;
        }
        let Some(j) = std::env::var_os(install::JOURNAL_ENV).map(PathBuf::from) else {
            return 4;
        };
        let Ok(own) = AppVersion::of_bundle(&app) else {
            return 5;
        };
        let txn = install::launched_txn_env();
        let r = install::begin(&j, &app, &own, txn.as_deref());
        let log = |line: &str| {
            use std::io::Write;
            if let Some(dir) = j.parent()
                && let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("starts.log"))
            {
                let _ = f.write_all(line.as_bytes());
            }
        };
        match r {
            Startup::Updated { from, to } => {
                log(&format!("updated {from} -> {to} (build {})\n", own.build));
            }
            Startup::RolledBack { version, reason } => {
                log(&format!(
                    "rolled back to {version} (build {}): {reason}\n",
                    own.build
                ));
            }
            Startup::Nothing => {
                log(&format!("plain start (build {})\n", own.build));
            }
            Startup::Recover { .. } => {
                log(&format!("recover (build {})\n", own.build));
            }
            Startup::Superseded => {
                log(&format!("superseded (build {})\n", own.build));
            }
            Startup::Pending {
                from,
                to,
                txn,
                registered,
            } => {
                if registered {
                    install::spawn_rollback_watcher(j.clone(), app.clone(), txn.clone());
                }
                log(&format!("pending {from} -> {to} (build {})\n", own.build));
                let res = app.join("Contents/Resources");
                if res.join("hang").exists() {
                    install::beat(&j, &txn);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    install::beat(&j, &txn);
                    // Bounded wait: the rollback watcher self-exits once rollback=true is
                    // persisted; the cap prevents a leaked process if a test aborts early.
                    std::thread::sleep(std::time::Duration::from_secs(60));
                } else if res.join("preflight-fail").exists() {
                    install::report_failure(&j, &txn, "it needs a newer macOS");
                    std::thread::sleep(std::time::Duration::from_secs(60));
                } else if res.join("slow-ready").exists() {
                    for _ in 0..8 {
                        install::beat(&j, &txn);
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    if install::commit(&j, &txn) {
                        log(&format!("updated {from} -> {to} (build {})\n", own.build));
                    }
                } else if install::commit(&j, &txn) {
                    log(&format!("updated {from} -> {to} (build {})\n", own.build));
                }
            }
        }
        0
    }
}
