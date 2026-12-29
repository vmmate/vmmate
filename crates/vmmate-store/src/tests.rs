use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};

use crate::firstrun::{self, Phase};
use crate::flow::{self, Options, TOOLS};
use crate::{Cef, Failure, STEAM, Tools};

fn scratch() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "vmmate-store-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("bases").join("win64-ref1-full")).unwrap();
    d
}

fn win(title: &str, w: i64, h: i64) -> Value {
    json!({"hwnd": 1, "title": title, "class": "SDL_app", "rect": [10, 20, 10 + w, 20 + h]})
}

fn wins(list: &[Value]) -> Value {
    json!({"windows": list})
}

/// A scripted controller: each tool answers from the script; `run` installs steam.exe when
/// `installs`; `windows` answers the next list (the last one repeats).
struct Fake {
    home: PathBuf,
    calls: Mutex<Vec<(String, Value)>>,
    install_code: u64,
    installs: bool,
    launch: Result<(), Failure>,
    windows: Mutex<Vec<Value>>,
    running: bool,
    cancel_at_windows: Option<usize>,
    cancelled: AtomicBool,
}

impl Fake {
    fn new(home: PathBuf, windows: Vec<Value>) -> Self {
        Fake {
            home,
            calls: Mutex::new(vec![]),
            install_code: 0,
            installs: true,
            launch: Ok(()),
            windows: Mutex::new(windows),
            running: true,
            cancel_at_windows: None,
            cancelled: AtomicBool::new(false),
        }
    }
    fn env_dir(&self) -> PathBuf {
        self.home.join("envs").join("e1")
    }
    fn tools(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0.clone())
            .collect()
    }
    fn args(&self, tool: &str) -> Value {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.0 == tool)
            .map(|c| c.1.clone())
            .unwrap_or(Value::Null)
    }
}

impl Tools for Fake {
    fn call(&self, tool: &str, args: Value) -> Result<Value, Failure> {
        // every test's calls stay inside the allowlist
        assert!(TOOLS.contains(&tool), "{tool}");
        self.calls.lock().unwrap().push((tool.into(), args));
        match tool {
            "env_create" => {
                std::fs::create_dir_all(self.env_dir().join("drive_c")).unwrap();
                Ok(json!({"env": "e1", "dir": self.env_dir()}))
            }
            "fetch_installer" => Ok(json!({"dos_path": "C:\\vmmate\\staged\\s1\\SteamSetup.exe",
                "url": "https://cdn.akamai.steamstatic.com/client/installer/SteamSetup.exe",
                "sha256": "7d3654531c32d941b8cae81c4137fc542172bfa9635f169cb392f245a0a12bcb",
                "bytes": 2380800, "cached": false, "pin_status": "approved"})),
            "run" => {
                if self.installs {
                    let d = self.env_dir().join("drive_c/Program Files (x86)/Steam");
                    std::fs::create_dir_all(&d).unwrap();
                    std::fs::write(d.join("steam.exe"), b"MZ").unwrap();
                }
                Ok(json!({"exit_code": self.install_code}))
            }
            "profile_set" => Ok(json!({})),
            "launch" => self.launch.clone().map(|_| json!({"windows": []})),
            "windows" => {
                let n = self.tools().iter().filter(|t| *t == "windows").count();
                if self.cancel_at_windows == Some(n) {
                    self.cancelled.store(true, Ordering::SeqCst);
                }
                let mut w = self.windows.lock().unwrap();
                Ok(if w.len() > 1 {
                    w.remove(0)
                } else {
                    w[0].clone()
                })
            }
            "status" => {
                Ok(json!({"status": [{"state": if self.running { "running" } else { "stopped" }}]}))
            }
            "env_destroy" => Ok(json!({})),
            t => panic!("unexpected tool {t}"),
        }
    }
    fn sleep(&self, _: std::time::Duration) {}
}

fn opts(home: &std::path::Path) -> Options {
    let mut o = Options::new("win64-ref1-full", home, Cef::NoGpu);
    o.first_run_polls = 50;
    o.exit_grace_polls = 3;
    o
}

fn run(f: &Fake) -> (Result<Value, Failure>, Vec<Value>) {
    let steps = Mutex::new(vec![]);
    let r = flow::add(
        &STEAM,
        f,
        &opts(&f.home),
        &|| f.cancelled.load(Ordering::SeqCst),
        &|v| steps.lock().unwrap().push(v),
    );
    (r, steps.into_inner().unwrap())
}

fn step_names(s: &[Value]) -> Vec<String> {
    s.iter()
        .filter_map(|v| v["step"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn the_switch_is_off_unless_exactly_1() {
    assert!(!crate::switch_on(None));
    assert!(!crate::switch_on(Some("0")));
    assert!(!crate::switch_on(Some("true")));
    assert!(!crate::switch_on(Some(" 1")));
    assert!(crate::switch_on(Some("1")));
    assert!(crate::find("steam", false).is_none());
    assert!(crate::find("Steam", true).is_some());
    assert!(crate::find("epic", true).is_none());
}

#[test]
fn cef_default_is_the_measured_no_gpu_path() {
    assert_eq!(Cef::from_knob(None), Cef::NoGpu);
    assert_eq!(Cef::from_knob(Some("GPU")), Cef::NoGpu);
    assert_eq!(Cef::from_knob(Some("gpu")), Cef::Gpu);
    assert_eq!(
        Cef::NoGpu.args(),
        [
            "-cef-disable-gpu",
            "-cef-disable-gpu-compositing",
            "-websocket"
        ]
    );
    // the controller's default Direct3D for steam.exe stays (no d3d11 key)
    assert_eq!(Cef::NoGpu.overrides(), json!({"args": Cef::NoGpu.args()}));
    assert_eq!(
        Cef::Gpu.overrides(),
        json!({"args": ["-websocket"], "d3d11": "vmmate"})
    );
}

#[test]
fn every_argument_is_one_the_steam_designation_allows() {
    // steamlogin.rs: a launch of steam.exe with only these arguments keeps the designation
    const ALLOWED: [&str; 5] = [
        "-cef-disable-gpu",
        "-cef-disable-gpu-compositing",
        "-websocket",
        "-silent",
        "-noverifyfiles",
    ];
    for c in [Cef::NoGpu, Cef::Gpu] {
        assert!(c.args().iter().all(|a| ALLOWED.contains(a)), "{c:?}");
    }
}

#[test]
fn phases_of_the_first_start() {
    assert_eq!(firstrun::phase(&STEAM, &wins(&[])), Phase::Starting);
    assert_eq!(firstrun::phase(&STEAM, &json!({})), Phase::Starting);
    // Steam's updater is a small window also titled "Steam"
    assert_eq!(
        firstrun::phase(&STEAM, &wins(&[win("Steam", 400, 180)])),
        Phase::Updating
    );
    assert_eq!(
        firstrun::phase(&STEAM, &wins(&[win("Steam", 1280, 800)])),
        Phase::Home
    );
    assert_eq!(
        firstrun::phase(
            &STEAM,
            &wins(&[win("Steam", 1280, 800), win(" Sign in to Steam ", 705, 440)])
        ),
        Phase::SignIn
    );
    // a window without a usable rect is never the home window
    assert_eq!(
        firstrun::phase(&STEAM, &wins(&[json!({"title": "Steam", "rect": [0, 0]})])),
        Phase::Updating
    );
    // lookalike titles are not the sign-in window
    assert_eq!(
        firstrun::phase(&STEAM, &wins(&[win("Sign in to Steam?", 705, 440)])),
        Phase::Updating
    );
}

#[test]
fn early_exit_codes() {
    assert_eq!(
        firstrun::early_exit_code("app exited early with code 42"),
        Some(42)
    );
    assert_eq!(
        firstrun::early_exit_code("app exited early with code 0\n"),
        Some(0)
    );
    assert_eq!(
        firstrun::early_exit_code("app exited early without an exit code (killed by a signal)"),
        None
    );
}

#[test]
fn adds_steam_and_stops_at_its_sign_in_window() {
    let home = scratch();
    let f = Fake::new(
        home.clone(),
        vec![
            wins(&[]),
            wins(&[win("Steam", 400, 180)]),
            wins(&[win("Steam", 400, 180)]),
            wins(&[win("Sign in to Steam", 705, 440)]),
        ],
    );
    let (r, steps) = run(&f);
    let v = r.unwrap();
    assert_eq!(v["env"], "e1");
    assert_eq!(v["kind"], "store");
    assert_eq!(v["store"], "steam");
    assert_eq!(
        v["apps"],
        json!([{"name": "Steam", "exe": "C:\\Program Files (x86)\\Steam\\steam.exe"}])
    );
    assert_eq!(
        v["installer"]["sha256"],
        "7d3654531c32d941b8cae81c4137fc542172bfa9635f169cb392f245a0a12bcb"
    );
    assert_eq!(
        v["first_run"],
        json!({"reached": "sign_in", "cef": "nogpu"})
    );
    assert_eq!(
        step_names(&steps),
        [
            "environment",
            "fetching",
            "fetched",
            "installing",
            "settings",
            "first_run",
            "updating",
            "sign_in"
        ]
    );
    let t = f.tools();
    assert!(t.iter().all(|x| TOOLS.contains(&x.as_str())), "{t:?}");
    assert!(!t.contains(&"env_destroy".to_string()), "kept: {t:?}");
    assert_eq!(f.args("env_create")["egress"], "steam");
    assert_eq!(f.args("fetch_installer")["app"], "steam");
    assert!(f.args("fetch_installer").get("allow_pending_pin").is_none());
    assert_eq!(f.args("run")["args"], json!(["/S"]));
    assert_eq!(
        f.args("run")["exe"],
        "C:\\vmmate\\staged\\s1\\SteamSetup.exe"
    );
    assert_eq!(
        f.args("profile_set")["overrides"],
        json!({"args": ["-cef-disable-gpu", "-cef-disable-gpu-compositing", "-websocket"]})
    );
    let l = f.args("launch");
    assert_eq!(l["display"], "desktop");
    assert_eq!(l["exe"], STEAM.exe);
    assert!(l.get("d3d11").is_none());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn the_sign_in_window_must_stay() {
    // a signed-in client flashes its sign-in window, then shows home
    let home = scratch();
    let f = Fake::new(
        home.clone(),
        vec![
            wins(&[win("Sign in to Steam", 705, 440)]),
            wins(&[win("Steam", 1280, 800)]),
        ],
    );
    let (r, steps) = run(&f);
    assert_eq!(r.unwrap()["first_run"]["reached"], "home");
    assert_eq!(step_names(&steps).last().unwrap(), "signed_in");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_failed_install_keeps_nothing() {
    let home = scratch();
    let mut f = Fake::new(home.clone(), vec![wins(&[])]);
    f.install_code = 2;
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "installer_failed");
    assert!(e.message.contains("exit code 2"), "{e:?}");
    assert_eq!(f.tools().last().unwrap(), "env_destroy");
    assert!(!f.tools().contains(&"launch".to_string()));
    let _ = std::fs::remove_dir_all(home);

    let home = scratch();
    let mut f = Fake::new(home.clone(), vec![wins(&[])]);
    f.installs = false;
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "installer_failed");
    assert!(e.message.contains("not there"), "{e:?}");
    assert_eq!(f.tools().last().unwrap(), "env_destroy");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_symlinked_client_is_not_an_install() {
    let home = scratch();
    let mut f = Fake::new(home.clone(), vec![wins(&[])]);
    f.installs = false;
    let d = f.env_dir().join("drive_c/Program Files (x86)/Steam");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(home.join("elsewhere.exe"), b"MZ").unwrap();
    std::os::unix::fs::symlink(home.join("elsewhere.exe"), d.join("steam.exe")).unwrap();
    assert_eq!(run(&f).0.unwrap_err().kind, "installer_failed");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn the_bootstrappers_hand_over_is_not_a_failure() {
    let home = scratch();
    let mut f = Fake::new(
        home.clone(),
        vec![wins(&[win("Sign in to Steam", 705, 440)])],
    );
    f.launch = Err(Failure::new(
        "app_exited_early",
        "app exited early with code 42",
    ));
    assert_eq!(run(&f).0.unwrap()["first_run"]["reached"], "sign_in");

    let mut f = Fake::new(home.clone(), vec![wins(&[])]);
    f.launch = Err(Failure::new(
        "app_exited_early",
        "app exited early with code 1",
    ));
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "app_exited_early");
    assert_eq!(f.tools().last().unwrap(), "env_destroy");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_client_that_closes_or_never_signs_in_fails() {
    let home = scratch();
    let mut f = Fake::new(home.clone(), vec![wins(&[])]);
    f.running = false;
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "first_run_failed");
    assert!(e.message.contains("closed"), "{e:?}");
    assert_eq!(f.tools().last().unwrap(), "env_destroy");
    // running, but only the updater for the whole first start
    let f = Fake::new(home.clone(), vec![wins(&[win("Steam", 400, 180)])]);
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "first_run_failed");
    assert!(e.message.contains("did not appear"), "{e:?}");
    assert_eq!(f.tools().last().unwrap(), "env_destroy");
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn no_base_no_environment() {
    let home = scratch();
    std::fs::remove_dir_all(home.join("bases")).unwrap();
    let f = Fake::new(home.clone(), vec![wins(&[])]);
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "not_found");
    assert!(f.tools().is_empty());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn cancel_destroys_the_environment() {
    let home = scratch();
    let mut f = Fake::new(home.clone(), vec![wins(&[win("Steam", 400, 180)])]);
    f.cancel_at_windows = Some(2);
    let e = run(&f).0.unwrap_err();
    assert_eq!(e.kind, "cancelled");
    assert!(f.tools().contains(&"env_destroy".to_string()));
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_tool_outside_the_allowlist_never_reaches_the_controller() {
    let home = scratch();
    let f = Fake::new(home.clone(), vec![wins(&[])]);
    for tool in [
        "click",
        "key",
        "type",
        "set_text",
        "menu",
        "close",
        "scroll",
        "drag",
        "steam_login",
        "recipe_run",
        "app_setup",
        "install",
        "present",
        "stop",
        "end_session",
        "",
        "ENV_CREATE",
    ] {
        let e = flow::call_allowed(&f, tool, json!({})).unwrap_err();
        assert_eq!(e.kind, "internal", "{tool}");
    }
    assert!(f.tools().is_empty());
    assert_eq!(
        TOOLS,
        [
            "env_create",
            "fetch_installer",
            "run",
            "profile_set",
            "launch",
            "windows",
            "status",
            "env_destroy"
        ]
    );
    let _ = std::fs::remove_dir_all(home);
}
