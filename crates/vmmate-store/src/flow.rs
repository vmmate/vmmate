//! The add flow (`vmmate store add <store>`): one new environment with the vendor's egress, the
//! vendor's installer fetched and checked against its pin on the Mac, a silent install, the
//! measured first-run settings recorded for every later start, and the client's first start with
//! its windows on the Mac until its sign-in window shows. Then the person signs in there; vmmate
//! has sent the client no input at any step: [`TOOLS`] is the whole set of tools it may call, and
//! every other tool is refused before it reaches the controller, in release builds too.
//!
//! Progress goes out as `{"step": ...}` values; the result names the environment (and its folder,
//! `dir`, for the caller's icon step) and the app, as `vmmate apps install` does, so the menu-bar
//! app lists it and makes its launcher the same way.
//! Every failure and a cancel destroy the environment: nothing is kept half-made.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::firstrun::{self, Phase};
use crate::{Cef, Failure, Store, Tools};

/// The only controller tools the flow calls (an allowlist): make and destroy the
/// environment, fetch the pinned installer, run it, record the first-run settings, start the
/// client and watch its windows. None of them sends the client input or answers its windows, so
/// the sign-in and every agreement stay the person's. [`add`] refuses any other tool.
pub const TOOLS: &[&str] = &[
    "env_create",
    "fetch_installer",
    "run",
    "profile_set",
    "launch",
    "windows",
    "status",
    "env_destroy",
];

/// The person's message once the sign-in window is up (the CLI prints it; the menu-bar app has
/// its own copy).
pub const SIGN_IN_MESSAGE: &str = "Sign in using Steam's own window. VMMate doesn't record or store \
     your password; Steam's agreements and each game's license are yours to read and accept there.";

#[derive(Debug, Clone)]
pub struct Options {
    /// The Windows base the environment forks.
    pub base: String,
    /// vmmate's data folder (`<home>/bases/<base>` must exist).
    pub home: PathBuf,
    pub cef: Cef,
    /// Poll interval of the first start.
    pub poll: Duration,
    /// Polls before the sign-in window must have shown (15 min at 1 s).
    pub first_run_polls: u32,
    /// Polls the environment may run nothing before the first start counts as ended (the
    /// bootstrapper's hand-over to the updated client takes a few seconds).
    pub exit_grace_polls: u32,
    /// Polls the sign-in window must stay (Steam flashes it for about 2 s before the home
    /// window of a signed-in client, steam.md).
    pub signin_stable_polls: u32,
}

impl Options {
    pub fn new(base: &str, home: &Path, cef: Cef) -> Self {
        Options {
            base: base.into(),
            home: home.into(),
            cef,
            poll: Duration::from_secs(1),
            first_run_polls: 900,
            exit_grace_polls: 60,
            signin_stable_polls: 3,
        }
    }
}

/// `tools.call` for a tool in [`TOOLS`]; any other is refused without reaching the controller.
pub(crate) fn call_allowed(tools: &dyn Tools, tool: &str, args: Value) -> Result<Value, Failure> {
    if !TOOLS.contains(&tool) {
        return Err(Failure::new(
            "internal",
            format!("the add flow may not call the controller tool {tool:?}"),
        ));
    }
    tools.call(tool, args)
}

struct Run<'a> {
    store: &'static Store,
    tools: &'a dyn Tools,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    say: &'a (dyn Fn(Value) + Sync),
    env: Mutex<Option<String>>,
}

impl Run<'_> {
    fn check(&self) -> Result<(), Failure> {
        if (self.cancelled)() {
            Err(Failure::new("cancelled", "cancelled; nothing was kept"))
        } else {
            Ok(())
        }
    }

    fn call(&self, tool: &str, args: Value) -> Result<Value, Failure> {
        self.check()?;
        call_allowed(self.tools, tool, args).map_err(|e| match self.check() {
            Err(c) => c,
            Ok(()) => e,
        })
    }

    fn sleep(&self, d: Duration) -> Result<(), Failure> {
        self.check()?;
        self.tools.sleep(d);
        self.check()
    }

    fn destroy(&self) {
        let id = self.env.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(id) = id {
            let _ = call_allowed(self.tools, "env_destroy", json!({"env": id}));
        }
    }

    fn installed(&self, dir: &Path) -> bool {
        self.store.installed.iter().all(|parts| {
            let p = parts.iter().fold(dir.join("drive_c"), |p, c| p.join(c));
            std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
        })
    }

    fn go(&self, opts: &Options) -> Result<Value, Failure> {
        let store = self.store;
        let t0 = std::time::Instant::now();
        if !opts.home.join("bases").join(&opts.base).is_dir() {
            return Err(Failure::new(
                "not_found",
                format!(
                    "no Windows base {:?} (run `vmmate setup windows` first)",
                    opts.base
                ),
            ));
        }
        let e = self.call(
            "env_create",
            json!({"base": opts.base, "egress": store.egress}),
        )?;
        let env = e["env"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
            .to_string();
        let dir = PathBuf::from(e["dir"].as_str().unwrap_or_default());
        *self.env.lock().unwrap_or_else(|e| e.into_inner()) = Some(env.clone());
        self.check()?;
        (self.say)(
            json!({"step": "environment", "env": env, "base": opts.base, "egress": store.egress}),
        );
        (self.say)(json!({"step": "fetching", "app": store.name}));
        let f = self.call("fetch_installer", json!({"env": env, "app": store.pin}))?;
        let staged = f["dos_path"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "fetch_installer returned no dos_path"))?
            .to_string();
        let installer = json!({"url": f["url"], "sha256": f["sha256"], "bytes": f["bytes"],
            "cached": f["cached"], "pin_status": f["pin_status"]});
        (self.say)(
            json!({"step": "fetched", "sha256": f["sha256"], "bytes": f["bytes"], "cached": f["cached"]}),
        );
        (self.say)(json!({"step": "installing", "app": store.name}));
        let r = self.call(
            "run",
            json!({"env": env, "exe": staged, "args": store.install_args,
                   "timeout_ms": store.install_timeout_ms}),
        )?;
        let code = r["exit_code"].as_u64();
        if !code.is_some_and(|c| store.install_ok.contains(&c)) {
            return Err(Failure::new(
                "installer_failed",
                format!(
                    "{}'s installer ended with exit code {}",
                    store.name,
                    code.map_or_else(|| "none".into(), |c| c.to_string())
                ),
            ));
        }
        if !self.installed(&dir) {
            return Err(Failure::new(
                "installer_failed",
                format!(
                    "{}'s installer finished but {} is not there",
                    store.name, store.exe
                ),
            ));
        }
        // every later start (the menu-bar app's Open, a launcher, `-applaunch` of a game) gets
        // the measured settings from the environment's local record (profile_set)
        self.call(
            "profile_set",
            json!({"env": env, "exe": store.exe, "overrides": opts.cef.overrides()}),
        )?;
        (self.say)(json!({"step": "settings", "cef": opts.cef.name(), "args": opts.cef.args()}));
        (self.say)(json!({"step": "first_run", "app": store.name}));
        let reached = self.first_run(&env, opts)?;
        // kept: the environment is the client's from now on
        self.env.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok(json!({
            "env": env, "dir": dir, "kind": "store", "store": store.id,
            "apps": [{"name": store.name, "exe": store.exe}],
            "installer": installer,
            "first_run": {"reached": reached.name(), "cef": opts.cef.name()},
            "ms": t0.elapsed().as_millis() as u64,
        }))
    }

    /// The client's first start, on the Mac, until its sign-in (or home) window shows.
    fn first_run(&self, env: &str, opts: &Options) -> Result<Phase, Failure> {
        let store = self.store;
        let mut launch = json!({"env": env, "exe": store.exe, "args": opts.cef.args(),
                                "display": "desktop", "ready_ms": 5000});
        if let Some(d) = opts.cef.d3d11() {
            launch["d3d11"] = json!(d);
        }
        match self.call("launch", launch) {
            Ok(_) => {}
            // the bootstrapper updated itself and handed over to the new client
            Err(f)
                if f.kind == "app_exited_early"
                    && firstrun::early_exit_code(&f.message)
                        .is_some_and(|c| store.relaunch_codes.contains(&c)) => {}
            Err(f) => return Err(f),
        }
        let mut said_updating = false;
        let mut signin = 0u32;
        let mut idle = 0u32;
        for _ in 0..opts.first_run_polls {
            let w = match self.call("windows", json!({"env": env})) {
                Ok(w) => w,
                Err(f) if f.kind == "not_running" => json!({"windows": []}),
                Err(f) => return Err(f),
            };
            match firstrun::phase(store, &w) {
                Phase::SignIn => {
                    signin += 1;
                    if signin >= opts.signin_stable_polls {
                        (self.say)(json!({"step": "sign_in", "message": SIGN_IN_MESSAGE}));
                        return Ok(Phase::SignIn);
                    }
                }
                Phase::Home => {
                    (self.say)(json!({"step": "signed_in"}));
                    return Ok(Phase::Home);
                }
                p => {
                    signin = 0;
                    if p == Phase::Updating && !said_updating {
                        said_updating = true;
                        (self.say)(json!({"step": "updating", "app": store.name}));
                    }
                    if p == Phase::Starting
                        && !firstrun::running(&self.call("status", json!({"env": env}))?)
                    {
                        idle += 1;
                        if idle > opts.exit_grace_polls {
                            return Err(Failure::new(
                                "first_run_failed",
                                format!("{} closed during its first start", store.name),
                            ));
                        }
                    } else {
                        idle = 0;
                    }
                }
            }
            self.sleep(opts.poll)?;
        }
        Err(Failure::new(
            "first_run_failed",
            format!(
                "{}'s sign-in window did not appear within {} s",
                store.name,
                opts.poll.as_secs_f64() * f64::from(opts.first_run_polls)
            ),
        ))
    }
}

/// Add `store` (module docs). A cancel (`cancelled` turning true) destroys the environment at
/// once, so a running call ends instead of finishing.
pub fn add(
    store: &'static Store,
    tools: &dyn Tools,
    opts: &Options,
    cancelled: &(dyn Fn() -> bool + Sync),
    say: &(dyn Fn(Value) + Sync),
) -> Result<Value, Failure> {
    let run = Run {
        store,
        tools,
        cancelled,
        say,
        env: Mutex::new(None),
    };
    let done = AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        sc.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if cancelled() {
                    run.destroy();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let r = run.go(opts);
        done.store(true, Ordering::SeqCst);
        r
    });
    run.destroy();
    match r {
        Err(_) if cancelled() => Err(Failure::new("cancelled", "cancelled; nothing was kept")),
        r => r,
    }
}
