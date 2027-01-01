//! A scripted backend for tests and the dev launch mode (`vmmate-statusbar --dev`). It never
//! runs the controller, never touches `~/.vmmate` (its home is a private temp directory),
//! and decides outcomes from a scenario plus the picked file's name, so every state can be
//! clicked through:
//!
//! - scenario flags (comma list, `--dev=<flags>`): `rosetta`, `disk`, `selftest-fail`,
//!   `download-fail`, `update` (a newer version is offered), `update-apps` (Windows apps are open
//!   at the first install), `update-fail` (the install fails and is put back), `diag-fail`
//!   ("Collect Diagnostics…" fails), `runtime` (first Open installs VC++ runtime), `fast` (no
//!   delays);
//! - "Install Windows App…": a file name with `setup` or `install`, or `.msi`, is an
//!   installer (it adds one app, named after the file without "setup"/"installer"); `empty`
//!   → nothing installed; `broken` → the installer fails; a `.txt` → not supported; any
//!   other `.exe` is a plain program; `anticheat` in the name → the app uses Easy Anti-Cheat
//!   (labelled not supported, still opens). Apps run until stopped; one with `asks` in its name
//!   asks a question at its first Stop.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use crate::backend::*;
use crate::fixtures;

#[derive(Debug, Clone, Default)]
pub struct Scenario {
    pub rosetta_missing: bool,
    pub disk_low: bool,
    pub selftest_fails: bool,
    pub download_fails: bool,
    pub update: bool,
    pub update_apps_open: bool,
    pub update_fails: bool,
    /// "Collect Diagnostics…" fails (`diag-fail`).
    pub diag_fails: bool,
    /// Every app's first Open installs the VC++ runtime first (`runtime`).
    pub runtime_pending: bool,
    /// Start with "Allow internet access for AI agents" enabled (`agent-internet`).
    pub agent_internet: bool,
    /// Fail changes to "Allow internet access for AI agents" (`agent-internet-fail`).
    pub agent_internet_fails: bool,
    /// Report agent approval answers as expired (`agent-expired`).
    pub agent_answer_expired: bool,
    /// Every app's first Open needs the DirectX June 2010 runtime (`directx`).
    pub directx_pending: bool,
    /// Non-store apps offer the first-launch DLSS question (`dlss`).
    pub dlss_offer: bool,
    /// `set_nvidia_ident` refuses (`nvidia-fail`).
    pub nvidia_fails: bool,
    pub fast: bool,
    /// Dev-only screenshot capture mode (`capture`, paired with `--capture-dir=<DIR>`).
    pub capture: bool,
}

impl Scenario {
    pub fn parse(s: &str) -> Scenario {
        let mut sc = Scenario::default();
        for f in s.split(',').map(str::trim) {
            match f {
                "rosetta" => sc.rosetta_missing = true,
                "disk" => sc.disk_low = true,
                "selftest-fail" => sc.selftest_fails = true,
                "download-fail" => sc.download_fails = true,
                "update" => sc.update = true,
                "update-apps" => {
                    sc.update = true;
                    sc.update_apps_open = true;
                }
                "update-fail" => {
                    sc.update = true;
                    sc.update_fails = true;
                }
                "diag-fail" => sc.diag_fails = true,
                "runtime" => sc.runtime_pending = true,
                "agent-internet" => sc.agent_internet = true,
                "agent-internet-fail" => sc.agent_internet_fails = true,
                "agent-expired" => sc.agent_answer_expired = true,
                "directx" => sc.directx_pending = true,
                "dlss" => sc.dlss_offer = true,
                "nvidia-fail" => sc.nvidia_fails = true,
                "fast" => sc.fast = true,
                "capture" => sc.capture = true,
                _ => {}
            }
        }
        sc
    }
}

pub struct FakeBackend {
    home: PathBuf,
    state: Mutex<FakeState>,
    sc: Scenario,
}

struct FakeState {
    rosetta: bool,
    disk_low: bool,
    downloaded: bool,
    /// The user agreed once to stop open apps for an update.
    apps_stopped: bool,
    /// Environments made by installs, and those with a live app.
    envs: u32,
    running: Vec<String>,
    /// Apps that already asked their question once.
    asked: Vec<String>,
    /// Apps whose Open the person cancelled (`cancel_open`); the Open then ends cancelled.
    open_cancelled: Vec<String>,
    /// "Collect Diagnostics…" saves made.
    diag_saves: u32,
    /// Queued fake agent requests returned by `agent_requests`.
    agent_requests: Vec<crate::agentask::AgentRequest>,
    /// Recorded `(id, allow)` answers passed to `answer_agent_request`.
    agent_answers: Vec<(String, bool)>,
    /// Current state of "Allow internet access for AI agents".
    agent_internet: bool,
    /// Global NVIDIA identity mode recorded by `set_nvidia_ident`.
    nvidia_mode: Option<crate::prefs::NvidiaIdent>,
    /// Ordered trace of `nvidia_set:<mode>` and `open:<id>` calls.
    events: Vec<String>,
}

impl FakeBackend {
    /// `home` should be a private directory (the dev mode passes a temp dir).
    pub fn new(home: PathBuf, sc: Scenario) -> Self {
        FakeBackend {
            home,
            state: Mutex::new(FakeState {
                rosetta: !sc.rosetta_missing,
                disk_low: sc.disk_low,
                downloaded: false,
                apps_stopped: false,
                envs: 0,
                running: Vec::new(),
                asked: Vec::new(),
                open_cancelled: Vec::new(),
                diag_saves: 0,
                agent_requests: Vec::new(),
                agent_answers: Vec::new(),
                agent_internet: sc.agent_internet,
                nvidia_mode: None,
                events: Vec::new(),
            }),
            sc,
        }
    }

    fn pause(&self, ms: u64) {
        if !self.sc.fast {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How many diagnostics saves were made.
    pub fn diag_saves(&self) -> u32 {
        self.st().diag_saves
    }

    /// Ordered trace of `nvidia_set:<mode>` and `open:<id>` calls.
    pub fn events(&self) -> Vec<String> {
        self.st().events.clone()
    }

    /// The global NVIDIA identity mode recorded by `set_nvidia_ident`, if any.
    pub fn nvidia_mode(&self) -> Option<crate::prefs::NvidiaIdent> {
        self.st().nvidia_mode
    }

    /// Free the disk (the fake "Preflight blocked" clears on the second check).
    pub fn clear_disk(&self) {
        self.st().disk_low = false;
    }

    /// Enqueue a waiting agent request so tests and dev runs can exercise approval prompts.
    pub fn push_agent_request(&self, req: crate::agentask::AgentRequest) {
        self.st().agent_requests.push(req);
    }

    /// Answers recorded by `answer_agent_request` in order.
    pub fn agent_answers(&self) -> Vec<(String, bool)> {
        self.st().agent_answers.clone()
    }
}

impl Backend for FakeBackend {
    fn home(&self) -> PathBuf {
        self.home.clone()
    }
    fn scripted_answers(&self) -> bool {
        true
    }
    fn cli_path(&self) -> PathBuf {
        PathBuf::from("/Applications/vmmate.app/Contents/MacOS/vmmate")
    }
    fn preflight(&self) -> Preflight {
        let mut st = self.st();
        let mut issues = vec![];
        if st.disk_low {
            issues.push(Issue::Disk {
                need: 2_100_000_000,
                have: 800_000_000,
            });
            // The user frees space while the window rechecks.
            st.disk_low = false;
        }
        Preflight {
            issues,
            rosetta_missing: !st.rosetta,
        }
    }
    fn install_rosetta(&self) -> Result<(), String> {
        self.pause(1500);
        self.st().rosetta = true;
        Ok(())
    }
    fn prepare(&self, sink: &dyn Fn(SetupEvent)) -> Result<SelfTest, Failure> {
        if !self.st().downloaded {
            let total = 798_000_000u64;
            for i in 0..=10u64 {
                sink(SetupEvent::Downloading {
                    done: total * i / 10,
                    total,
                    eta_s: Some((10 - i) * 12),
                });
                if i == 4 && self.sc.download_fails {
                    return Err(Failure::new(
                        FailureKind::DownloadFailed,
                        "curl: (6) Could not resolve host: download.example (fake)",
                    ));
                }
                if i == 6 {
                    sink(SetupEvent::Offline);
                    self.pause(800);
                }
                self.pause(250);
            }
            sink(SetupEvent::Checking);
            self.pause(600);
            self.st().downloaded = true;
        }
        sink(SetupEvent::Preparing);
        self.pause(1200);
        sink(SetupEvent::SelfTest);
        self.pause(600);
        Ok(SelfTest {
            passed: !self.sc.selftest_fails,
            diagnostics: "{\"passed\":false,\"probes\":[{\"name\":\"tcp_loopback\",\"expect_denied\":true,\"denied\":false}]} (fake)".into(),
        })
    }
    fn update_check(&self) -> UpdateCheck {
        self.pause(400);
        if self.sc.update {
            UpdateCheck::Available(fixtures::offer())
        } else {
            UpdateCheck::UpToDate
        }
    }
    fn update_install(
        &self,
        force_stop: bool,
        sink: &dyn Fn(UpdateStep),
    ) -> Result<(), UpdateError> {
        if self.sc.update_apps_open && !force_stop && !self.st().apps_stopped {
            return Err(UpdateError::AppsOpen);
        }
        self.st().apps_stopped = true;
        let total = fixtures::offer().size;
        for i in 0..=10u64 {
            sink(UpdateStep::Downloading {
                done: total * i / 10,
                total,
            });
            self.pause(150);
        }
        sink(UpdateStep::Verifying);
        self.pause(600);
        sink(UpdateStep::Stopping);
        self.pause(300);
        sink(UpdateStep::Installing);
        self.pause(400);
        if self.sc.update_fails {
            return Err(UpdateError::Failed(
                "the new version failed its check (the new controller did not answer); VMMate was put back".into(),
            ));
        }
        Ok(())
    }
    fn update_relaunch(&self) -> Result<(), String> {
        // Dev mode: nothing was installed; the app just quits.
        Ok(())
    }
    fn update_startup(&self) -> UpdateStartup {
        UpdateStartup::Nothing
    }
    fn set_network_default(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    fn set_nvidia_ident(&self, mode: crate::prefs::NvidiaIdent) -> Result<(), String> {
        if self.sc.nvidia_fails {
            return Err("nvidia_set refused (fake)".into());
        }
        if mode == crate::prefs::NvidiaIdent::Off {
            vmmate_store::dlssask::clear_on(&self.home).map_err(|e| e.to_string())?;
        }
        let mut st = self.st();
        st.nvidia_mode = Some(mode);
        st.events.push(format!("nvidia_set:{}", mode.word()));
        Ok(())
    }

    fn install_app(
        &self,
        file: &Path,
        _folder: bool,
        sink: &dyn Fn(InstallEvent),
        cancel: &Cancel,
    ) -> Result<Installed, InstallError> {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lower = name.to_ascii_lowercase();
        sink(InstallEvent::Preparing);
        self.pause(400);
        if !(lower.ends_with(".exe") || lower.ends_with(".msi")) {
            return Err(InstallError::NotSupported(
                "This isn't a Windows program. Choose an installer or an app (.exe or .msi)."
                    .into(),
            ));
        }
        let installer =
            lower.ends_with(".msi") || lower.contains("setup") || lower.contains("install");
        if installer {
            sink(InstallEvent::InstallerOpen);
            for _ in 0..10 {
                if cancel.is_cancelled() {
                    return Err(InstallError::Cancelled);
                }
                self.pause(150);
            }
            if lower.contains("broken") {
                return Err(InstallError::InstallerFailed(
                    "app exited early with code 29".into(),
                ));
            }
            sink(InstallEvent::Finding);
            self.pause(300);
            if lower.contains("empty") {
                return Err(InstallError::NothingInstalled);
            }
        }
        if cancel.is_cancelled() {
            return Err(InstallError::Cancelled);
        }
        let env = {
            let mut st = self.st();
            st.envs += 1;
            format!("fake{}", st.envs)
        };
        let stem = name[..name.rfind('.').unwrap_or(name.len())].to_string();
        let mut app = stem.clone();
        if installer {
            for w in [
                "-setup",
                " setup",
                "_setup",
                "setup",
                "-installer",
                " installer",
                "installer",
                "install",
            ] {
                if let Some(i) = app.to_ascii_lowercase().find(w) {
                    app.replace_range(i..i + w.len(), "");
                }
            }
            app = app.trim().to_string();
        } else {
            self.st().running.push(env.clone());
        }
        if app.is_empty() {
            app = "App".into();
        }
        let anticheat = lower
            .contains("anticheat")
            .then(|| "Easy Anti-Cheat".to_string());
        Ok(Installed {
            apps: vec![AppRecord {
                id: format!("{env}-0"),
                name: app.clone(),
                env: env.clone(),
                exe: format!("C:\\Program Files\\{app}\\{app}.exe"),
                icon: None,
                launcher: None,
                supported: anticheat.is_none(),
                store: None,
                anticheat,
            }],
            program: !installer,
            signed_in: false,
        })
    }

    fn add_store(
        &self,
        store: &str,
        sink: &dyn Fn(InstallEvent),
        cancel: &Cancel,
    ) -> Result<Installed, InstallError> {
        if store != "steam" {
            return Err(InstallError::NotSupported(
                crate::copy::STORE_UNAVAILABLE.into(),
            ));
        }
        for (ev, ms) in [
            (InstallEvent::Preparing, 300),
            (InstallEvent::Downloading, 600),
            (InstallEvent::SettingUp, 600),
            (InstallEvent::FirstStart, 1500),
        ] {
            if cancel.is_cancelled() {
                return Err(InstallError::Cancelled);
            }
            sink(ev);
            self.pause(ms);
        }
        if cancel.is_cancelled() {
            return Err(InstallError::Cancelled);
        }
        let env = {
            let mut st = self.st();
            st.envs += 1;
            format!("fake{}", st.envs)
        };
        self.st().running.push(env.clone());
        Ok(Installed {
            apps: vec![AppRecord {
                id: format!("{env}-0"),
                name: "Steam".into(),
                env,
                exe: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
                icon: None,
                launcher: None,
                supported: true,
                anticheat: None,
                store: None,
            }],
            program: false,
            signed_in: false,
        })
    }

    fn runtimes_pending(&self, app: &AppRecord) -> Vec<PendingRuntime> {
        if self.st().running.contains(&app.env) {
            return vec![];
        }
        let mut out = Vec::new();
        if self.sc.runtime_pending {
            out.push(PendingRuntime {
                id: "vcredist-x64".into(),
                app: "Microsoft Visual C++ 2015-2022 Redistributable (x64)".into(),
                bytes: Some(25_635_768),
                unavailable: false,
                not_now: false,
            });
        }
        if self.sc.directx_pending {
            let not_now = !vmmate_store::consent::agreed(
                &self.home,
                vmmate_store::consent::Component::DirectX,
            ) && vmmate_store::dxgames::not_now(&self.home)
                .contains(&vmmate_store::gamefile::key(&app.env, &app.exe));
            out.push(PendingRuntime {
                id: "directx-jun2010".into(),
                app: "Microsoft DirectX End-User Runtimes (June 2010)".into(),
                bytes: Some(100_275_120),
                unavailable: false,
                not_now,
            });
        }
        out
    }

    fn explain_open(&self, app: &AppRecord) -> OpenExplain {
        let runtimes = self.runtimes_pending(app);
        let st = self.st();
        let dlss_offer = self.sc.dlss_offer
            && app.store.is_none()
            && !st.running.contains(&app.env)
            && st.nvidia_mode.is_none()
            && vmmate_store::dlssask::get(&self.home, &app.env, &app.exe).is_none();
        OpenExplain {
            runtimes,
            dlss_offer,
        }
    }

    fn cancel_open(&self, app: &AppRecord) -> bool {
        self.st().open_cancelled.push(app.id.clone());
        true
    }

    fn open_app(&self, app: &AppRecord) -> Result<Vec<String>, String> {
        self.pause(300);
        // `runtime`: long enough for a person's (or a drive script's) Cancel
        if self.sc.runtime_pending && !self.st().running.contains(&app.env) {
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
        let mut st = self.st();
        st.events.push(format!("open:{}", app.id));
        if let Some(i) = st.open_cancelled.iter().position(|x| *x == app.id) {
            st.open_cancelled.remove(i);
            return Err(OPEN_CANCELLED.into());
        }
        if !st.running.contains(&app.env) {
            st.running.push(app.env.clone());
        }
        Ok(vec![])
    }

    fn app_window(&self, _app: &AppRecord) -> Option<(i32, bool)> {
        None
    }

    fn stop_app(&self, app: &AppRecord, force: bool) -> Result<Stopped, String> {
        self.pause(300);
        let mut st = self.st();
        if !force && app.name.to_ascii_lowercase().contains("asks") && !st.asked.contains(&app.id) {
            st.asked.push(app.id.clone());
            return Ok(Stopped::Asking);
        }
        st.running.retain(|e| e != &app.env);
        Ok(Stopped::Stopped)
    }

    fn remove_app(&self, app: &AppRecord) -> Result<(), String> {
        self.pause(300);
        self.st().running.retain(|e| e != &app.env);
        Ok(())
    }

    fn running_envs(&self) -> Option<Vec<String>> {
        Some(self.st().running.clone())
    }

    fn app_files(&self, app: &AppRecord) -> Result<AppFiles, String> {
        Ok(AppFiles {
            folder: self.home.join("files").join(&app.env),
            checked: true,
        })
    }
    fn diag_preview(&self) -> Result<DiagPreview, String> {
        self.pause(200);
        if self.sc.diag_fails {
            return Err("diagnostics: couldn't read the data folder".into());
        }
        Ok(DiagPreview {
            listing: "2 items, 1.0 KiB in all. Nothing is sent anywhere.\n  versions.txt  0.5 KiB  versions\n  apps.json  0.5 KiB  environments\n".into(),
            text: "===== versions.txt =====\nVMMate controller: fake\n".into(),
            items: 2,
            total: 1024,
        })
    }

    fn diag_save(&self) -> Result<PathBuf, String> {
        self.pause(200);
        if self.sc.diag_fails {
            return Err("diagnostics: couldn't write".into());
        }
        let n = {
            let mut st = self.st();
            st.diag_saves += 1;
            st.diag_saves
        };
        let dir = self.home.join("diagnostics");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let zip = dir.join(format!("vmmate-diagnostics-fake-{n}.zip"));
        std::fs::write(&zip, b"PK").map_err(|e| e.to_string())?;
        Ok(zip)
    }

    fn agent_requests(&self) -> Result<Vec<crate::agentask::AgentRequest>, String> {
        Ok(self.st().agent_requests.clone())
    }

    fn answer_agent_request(
        &self,
        id: &str,
        allow: bool,
    ) -> Result<(), crate::agentask::AnswerError> {
        if self.sc.agent_answer_expired {
            return Err(crate::agentask::AnswerError::Gone);
        }
        let mut st = self.st();
        st.agent_requests.retain(|r| r.id != id);
        st.agent_answers.push((id.to_string(), allow));
        Ok(())
    }

    fn agent_internet_status(&self) -> Result<bool, String> {
        Ok(self.st().agent_internet)
    }

    fn set_agent_internet(&self, on: bool) -> Result<bool, String> {
        if self.sc.agent_internet_fails {
            return Err("controller refused agent internet change (fake)".into());
        }
        let mut st = self.st();
        st.agent_internet = on;
        Ok(on)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(flags: &str) -> FakeBackend {
        FakeBackend::new(
            std::env::temp_dir().join("vmmate-statusbar-fake-unused"),
            Scenario::parse(&format!("fast,{flags}")),
        )
    }

    #[test]
    fn disk_issue_clears_on_recheck() {
        let b = fake("disk");
        assert_eq!(b.preflight().issues.len(), 1);
        assert!(b.preflight().issues.is_empty());
    }
}
