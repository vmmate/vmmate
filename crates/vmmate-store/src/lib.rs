//! vmmate's store recipes (block LS1, docs/designs/store-steam1.md).
//!
//! "Add Steam" in the menu bar (`vmmate store add steam`) puts the Windows Steam client in an
//! environment of its own, the way a person would: Valve's installer from Valve's URL (checked
//! against its sha256 pin before it runs, the hash recorded in the result), a silent install, Steam's
//! first start with the measured CEF settings, and then Steam's own "Sign in to Steam" window on the
//! Mac, where the person types. vmmate sends no input to Steam, never reads or stores a credential,
//! and never accepts an agreement: Steam's subscriber agreement and every game's EULA are the
//! person's, in Steam's own windows. Steam.app on the Mac and the Windows client are never patched
//! or re-signed.
//!
//! Everything here is plain Rust over the controller's tool calls ([`Tools`]), so the flow is
//! tested on any host with a scripted controller; the controller (`crates/vmmate/src/store.rs`)
//! only adapts its tools and records the app.
//!
//! - [`STEAM`]: the recipe (installer pin id, silent arguments, the client's path, its windows).
//! - [`cef`]: the measured CEF default and its A/B knob.
//! - [`firstrun`]: what the first start shows (updating, the sign-in window, the home window).
//! - [`flow::add`]: the whole add, step by step, with progress lines.

pub mod asks;
pub mod consent;
pub mod dlssask;
pub mod dxgames;
pub mod firstrun;
pub mod flow;
pub mod gamefile;

#[cfg(test)]
mod tests;

/// The block's switch: "Add Steam" exists (menu row, `vmmate store add steam`, the Steam pin)
/// only with `VMMATE_STORE_STEAM1=1`. Default off until the Mac A/B.
pub const SWITCH: &str = "VMMATE_STORE_STEAM1";

/// The CEF A/B knob: `VMMATE_STORE_STEAM_CEF=gpu` gives a new Steam environment the GPU path
/// (Chromium's GPU process on vmmate's Direct3D 11) instead of the measured default.
pub const CEF_KNOB: &str = "VMMATE_STORE_STEAM_CEF";

/// Whether a switch value turns a default-off switch on: exactly "1".
pub fn switch_on(v: Option<&str>) -> bool {
    v == Some("1")
}

/// `VMMATE_STORE_STEAM1=1` in this process's environment.
pub fn steam1_enabled() -> bool {
    switch_on(
        vmmate_brand::var_os(SWITCH)
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
    )
}

/// How Steam's web views (CEF, steamwebhelper) draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cef {
    /// The measured default (docs/compat/launchers.md, 2026-11-03/04): CEF without its GPU
    /// process, composed by Steam on Wine's Direct3D 11. Renders store, library and friends; the
    /// sign-in window of every earlier Steam run used it.
    NoGpu,
    /// Chromium's GPU process on vmmate's Direct3D 11. Renders since the winemagic present clip
    /// but had an intermittent SEH crash at start (2 of 4 starts,
    /// not reproduced since): an A/B knob until a Mac A/B decides.
    Gpu,
}

impl Cef {
    /// The knob's value: `gpu` is [`Cef::Gpu`]; unset or anything else the default.
    pub fn from_knob(v: Option<&str>) -> Cef {
        match v {
            Some("gpu") => Cef::Gpu,
            _ => Cef::NoGpu,
        }
    }

    /// From this process's environment.
    pub fn from_env() -> Cef {
        Cef::from_knob(
            vmmate_brand::var_os(CEF_KNOB)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            Cef::NoGpu => "nogpu",
            Cef::Gpu => "gpu",
        }
    }

    /// steam.exe's arguments. `-websocket`: Steam reaches its connection managers over
    /// WebSocket (TCP 443), which the Steam egress allows; UDP is never proxied (steam.md).
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Cef::NoGpu => &[
                "-cef-disable-gpu",
                "-cef-disable-gpu-compositing",
                "-websocket",
            ],
            Cef::Gpu => &["-websocket"],
        }
    }

    /// The Direct3D 11 steam.exe and its web helper get, when not the controller's default for
    /// steam.exe (Wine's): the GPU path needs vmmate's, which reaches CEF's GPU process through
    /// the inherited DLL overrides.
    pub fn d3d11(self) -> Option<&'static str> {
        match self {
            Cef::NoGpu => None,
            Cef::Gpu => Some("vmmate"),
        }
    }

    /// The local-record overrides (`profile_set`) that give every later start these settings.
    pub fn overrides(self) -> serde_json::Value {
        let mut o = serde_json::json!({"args": self.args()});
        if let Some(d) = self.d3d11() {
            o["d3d11"] = serde_json::json!(d);
        }
        o
    }
}

/// One store client vmmate can add.
#[derive(Debug)]
pub struct Store {
    /// The CLI's name (`vmmate store add steam`).
    pub id: &'static str,
    /// As people know it; also the app's name in vmmate's list.
    pub name: &'static str,
    /// The installer's pin id in the controller's catalogue (`fetch::known`).
    pub pin: &'static str,
    /// The environment's egress mode (`env_create`'s `egress`): the vendor's hosts only.
    pub egress: &'static str,
    /// The installer's unattended mode.
    pub install_args: &'static [&'static str],
    /// Longest the silent install may take.
    pub install_timeout_ms: u64,
    /// Exit codes of the silent install that mean installed.
    pub install_ok: &'static [u64],
    /// The client (`C:\\` path).
    pub exe: &'static str,
    /// Files under `drive_c` that prove the install (path components).
    pub installed: &'static [&'static [&'static str]],
    /// The client's sign-in window title (exact).
    pub signin_title: &'static str,
    /// The client's main window title (exact) and the smallest size it has once signed in.
    pub home_title: &'static str,
    pub home_min: (i64, i64),
    /// Exit codes of a launch that only hands over to the client's next start (a bootstrapper
    /// that updated itself and restarts).
    pub relaunch_codes: &'static [u64],
}

/// The Windows Steam client (Valve). The installer is Valve's NSIS `SteamSetup.exe`; `/S`
/// installs the bootstrapper silently with no licence page (licences.md 2026-10-14). The first
/// start downloads the current client through the Steam egress (about 90 MB), restarts, and shows
/// "Sign in to Steam".
pub const STEAM: Store = Store {
    id: "steam",
    name: "Steam",
    pin: "steam",
    egress: "steam",
    install_args: &["/S"],
    install_timeout_ms: 300_000,
    install_ok: &[0],
    exe: "C:\\Program Files (x86)\\Steam\\steam.exe",
    installed: &[&["Program Files (x86)", "Steam", "steam.exe"]],
    signin_title: "Sign in to Steam",
    home_title: "Steam",
    home_min: (800, 500),
    relaunch_codes: &[0, 42],
};

/// The store `id` names, when this build offers it (its switch on).
pub fn find(id: &str, steam1: bool) -> Option<&'static Store> {
    (steam1 && id.eq_ignore_ascii_case(STEAM.id)).then_some(&STEAM)
}

/// A refusal or failure, as the controller's tools and the CLI's `{"error": ...}` line name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: String,
    pub message: String,
}

impl Failure {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Failure {
            kind: kind.into(),
            message: message.into(),
        }
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"kind": self.kind, "message": self.message})
    }
}

/// The controller's tools as the flow calls them (the CLI forwards to the resident controller,
/// so the launched client stays with the controller the menu-bar app uses).
pub trait Tools: Sync {
    fn call(&self, tool: &str, args: serde_json::Value) -> Result<serde_json::Value, Failure>;
    /// Wait between polls (a test's tools return at once).
    fn sleep(&self, d: std::time::Duration) {
        std::thread::sleep(d);
    }
}
