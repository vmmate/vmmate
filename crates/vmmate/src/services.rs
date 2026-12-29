//! Which Wine services an environment starts.
//!
//! Every fresh wineserver boots the prefix: `wineboot` starts `services.exe`, which starts
//! every auto-start service and every driver with a root-enumerated PnP device *before*
//! the app's first process may run (services.exe signals "started" only after its
//! autostart pass). Wine's defaults cost 7 processes / ~90 MB next to a 20-60 MB app:
//!
//! | process (Wine default)                   | MB  | what it is for                                  |
//! |------------------------------------------|-----|-------------------------------------------------|
//! | explorer.exe /desktop                    | 17-25 | desktop window, clipboard, systray, ShellWindows |
//! | winedevice.exe (System Bus Extender)     | 15  | mountmgr (drives), nsiproxy (network info), ndis |
//! | winedevice.exe (WinePlugPlay)            | 15  | winebus + winehid (HID: rawinput mouse/keyboard, gamepads), winebth |
//! | plugplay.exe                             | 13  | device-change notifications (RPC pipe)          |
//! | services.exe                             | 9   | service control manager                         |
//! | rpcss.exe (started by explorer's COM)    | 8   | COM: running objects, local servers             |
//! | svchost.exe -k LocalServiceNetworkRestricted | 8 | EventLog (wevtsvc: a no-op service in Wine)   |
//!
//! The `lean` profile (the default for open-Wine environments that cannot run vmmate-svchost: win32 bases) changes three things in the
//! environment's registry, all plain Windows service configuration that VMMate owns, no
//! engine change:
//! - every WinePlugPlay driver (winebus, winehid, winebth) joins the "System Bus Extender"
//!   group, so services.exe hosts them in the same winedevice.exe as mountmgr/nsiproxy
//!   (services.exe shares one winedevice per driver group): one driver host, HID kept;
//! - PlugPlay becomes demand-start: nothing hot-plugs in an agent's environment, and its
//!   clients degrade gracefully (sechost's device-notification thread and ntoskrnl's event
//!   sender log and continue; RegisterDeviceNotification still succeeds); `StartService`
//!   still starts it on demand;
//! - EventLog becomes demand-start: Wine's wevtsvc only reports SERVICE_RUNNING, nothing
//!   connects to it; `StartService` still works.
//!
//! Measured (notepad, win64-v2-full, medians of 4): Wine services 94 -> 58 MB, 7 -> 4
//! processes; cold boot (`cmd /c echo`) 4.35 -> 4.1 s. `services: "wine"` keeps Wine's
//! defaults. What remains (services.exe, one winedevice, explorer, rpcss) is what the
//! Rust service host replaces (docs/designs/rust-services.md).
//!
//! The `rust` profile (opt-in) keeps lean's registry (except EventLog's start type: automatic) and makes vmmate-svchost
//! (crates/vmmate-svchost) the environment's `system32\services.exe`, loaded native
//! through a `services.exe` DLL override: one Rust process in place of services.exe, rpcss,
//! plugplay, the EventLog svchost and the winedevice.exe driver host (mountmgr, nsiproxy,
//! NDIS and the raw-input mouse/keyboard served in Rust; Wine's HID bus disabled with
//! `Start=4`, which vmmate-svchost honours for root-PnP drivers it replaces).
//! `rust-gamepads` is the same with Wine's HID bus kept (winebus/winehid in one
//! winedevice.exe) for physical gamepads.
//!
//! The `rust-desktop` profile (opt-in, phase 4) is `rust` plus vmmate-desktop
//! (crates/vmmate-desktop) as the environment's `system32\explorer.exe`, loaded native
//! through an `explorer.exe` DLL override: win32u starts it for the desktop window in
//! place of Wine's explorer /desktop; other explorer command lines are handed to Wine's.
//!
//! Edits are applied offline to the clone's `system.reg` / `user.reg` before its wineserver
//! first starts, and only where the current value is still Wine's default (a deliberate
//! setting wins).

use std::path::Path;

use serde_json::{Value, json};

use crate::error::{Error, Result};

/// Which services an environment starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// VMMate's lean set (default where `Rust` cannot run: win32 bases, no svchost build).
    #[default]
    Lean,
    /// Wine's defaults, untouched.
    Wine,
    /// vmmate-svchost (Rust) as the only service process: the SCM, rpcss, plugplay and
    /// EventLog (phase 2) and the mountmgr / nsiproxy / NDIS drivers plus the virtual
    /// raw-input mouse and keyboard (phase 3), so no winedevice.exe runs; Wine's HID bus
    /// (physical gamepads) is disabled (docs/designs/rust-services.md).
    Rust,
    /// `Rust` with Wine's HID bus kept (winebus/winehid in one winedevice.exe): for games
    /// that need physical gamepads (IOHID on macOS).
    RustGamepads,
    /// `Rust` plus vmmate-desktop in place of Wine's `explorer.exe /desktop`.
    RustDesktop,
}

impl Profile {
    pub fn parse(s: Option<&str>) -> Result<Profile> {
        match s.unwrap_or("lean") {
            "lean" | "" => Ok(Profile::Lean),
            "wine" => Ok(Profile::Wine),
            "rust" => Ok(Profile::Rust),
            "rust-gamepads" => Ok(Profile::RustGamepads),
            "rust-desktop" => Ok(Profile::RustDesktop),
            other => Err(Error::InvalidArgument(format!(
                "services must be \"lean\", \"wine\", \"rust\", \"rust-gamepads\" or \"rust-desktop\", got {other:?}"
            ))),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Profile::Lean => "lean",
            Profile::Wine => "wine",
            Profile::Rust => "rust",
            Profile::RustGamepads => "rust-gamepads",
            Profile::RustDesktop => "rust-desktop",
        }
    }

    /// Whether vmmate-svchost is the environment's service host.
    pub fn uses_svchost(self) -> bool {
        matches!(
            self,
            Profile::Rust | Profile::RustGamepads | Profile::RustDesktop
        )
    }

    /// Whether vmmate-desktop is the environment's desktop process.
    pub fn uses_desktop(self) -> bool {
        self == Profile::RustDesktop
    }
}

/// A string only vmmate-svchost.exe contains (crates/vmmate-svchost/src/main.rs).
const SVCHOST_MARKER: &[u8] = b"vmmate-svchost:service-host";
/// A string only vmmate-desktop.exe contains (crates/vmmate-desktop/src/main.rs).
const DESKTOP_MARKER: &[u8] = b"vmmate-desktop:desktop-host";

/// Put the profile's service host in place as the prefix's `system32\services.exe` (what
/// wineboot starts): vmmate-svchost for `rust`; for the other profiles Wine's own, restored
/// from the engine's builtin if a base snapshotted from a `rust` environment carried ours.
/// `svchost`: the vmmate-svchost build; `builtin`: the engine's services.exe.
pub fn install_host(
    prefix: &Path,
    profile: Profile,
    svchost: Option<&Path>,
    builtin: Option<&Path>,
) -> Result<Value> {
    install_program(
        prefix,
        "services.exe",
        profile.uses_svchost().then_some(svchost),
        SVCHOST_MARKER,
        builtin,
        "vmmate-svchost",
        "services \"rust\" needs vmmate-svchost.exe (cargo build -p vmmate-svchost --target x86_64-pc-windows-gnu --release, or VMMATE_SVCHOST)",
    )
}

/// Put the profile's boot step in place as the prefix's `system32\wineboot.exe` (what
/// ntdll runs before the first process of every wineserver): vmmate-svchost, whose
/// `wineboot` mode does a current prefix's per-boot work without user32/shell32 and hands
/// everything else to Wine's wineboot, for the profiles that run it as the service
/// host; Wine's own otherwise, restored from the engine's builtin if a base carried ours.
pub fn install_boot(
    prefix: &Path,
    profile: Profile,
    svchost: Option<&Path>,
    builtin: Option<&Path>,
) -> Result<Value> {
    install_program(
        prefix,
        "wineboot.exe",
        profile.uses_svchost().then_some(svchost),
        SVCHOST_MARKER,
        builtin,
        "vmmate-svchost",
        "services \"rust\" needs vmmate-svchost.exe (cargo build -p vmmate-svchost --target x86_64-pc-windows-gnu --release, or VMMATE_SVCHOST)",
    )
}

/// Put the profile's desktop process in place as the prefix's `system32\explorer.exe`
/// (what win32u starts for a desktop window): vmmate-desktop for `rust-desktop`; Wine's
/// own otherwise, restored from the engine's builtin if a base carried ours.
pub fn install_desktop(
    prefix: &Path,
    profile: Profile,
    desktop: Option<&Path>,
    builtin: Option<&Path>,
) -> Result<Value> {
    install_program(
        prefix,
        "explorer.exe",
        profile.uses_desktop().then_some(desktop),
        DESKTOP_MARKER,
        builtin,
        "vmmate-desktop",
        "services \"rust-desktop\" needs vmmate-desktop.exe (cargo build -p vmmate-desktop --target x86_64-pc-windows-gnu --release, or VMMATE_DESKTOP)",
    )
}

/// `system32\<exe>`: ours (`want` = Some(build)) or Wine's (`want` = None: restored from
/// `builtin` when the file carries `marker`, i.e. a base snapshotted from an environment
/// that had ours).
fn install_program(
    prefix: &Path,
    exe: &str,
    want: Option<Option<&Path>>,
    marker: &[u8],
    builtin: Option<&Path>,
    ours_name: &str,
    missing: &str,
) -> Result<Value> {
    let target = prefix.join("drive_c/windows/system32").join(exe);
    let src = match want {
        Some(build) => build.ok_or_else(|| Error::InvalidArgument(missing.into()))?,
        None => {
            // read without following a link and with a cap (the prefix is guest-writable)
            let ours = crate::guestfs::read_capped(prefix, &target, 256 << 20)
                .map(|b| b.windows(marker.len()).any(|w| w == marker))
                .unwrap_or(false);
            match (ours, builtin) {
                (false, _) => return Ok(json!("wine")),
                (true, Some(b)) => b,
                (true, None) => {
                    return Err(Error::InvalidArgument(format!(
                        "this base carries {ours_name} as {exe} and the engine has no builtin {exe} to restore"
                    )));
                }
            }
        }
    };
    let system32 = target.parent().unwrap_or(prefix);
    if crate::guestfs::open_dir(prefix, system32).is_err() {
        return Err(Error::InvalidArgument(format!(
            "{} has no system32 (services \"rust\" needs a win64 prefix)",
            prefix.display()
        )));
    }
    // never through a link a guest planted on the way or at the temporary (guestfs)
    crate::guestfs::copy_into(prefix, src, &target, 0o755)?;
    Ok(json!(if want.is_some() {
        ours_name
    } else {
        "wine (restored)"
    }))
}

/// One registry change of a profile: under `Services\<service>`, set `name` from Wine's
/// default `from` to `to` (values in .reg syntax). `rust_only`: only the `rust` profile
/// makes it (every other profile undoes it). `lean_only`: only `lean` makes it (the profiles
/// that run vmmate-svchost undo it).
struct Edit {
    service: &'static str,
    name: &'static str,
    from: &'static str,
    to: &'static str,
    rust_only: bool,
    lean_only: bool,
}

const SHARED_DRIVER_GROUP: &str = "\"System Bus Extender\"";
const LEAN: &[Edit] = &[
    Edit {
        service: "winebus",
        name: "Group",
        from: "\"WinePlugPlay\"",
        to: SHARED_DRIVER_GROUP,
        rust_only: false,
        lean_only: false,
    },
    Edit {
        service: "winehid",
        name: "Group",
        from: "\"WinePlugPlay\"",
        to: SHARED_DRIVER_GROUP,
        rust_only: false,
        lean_only: false,
    },
    Edit {
        service: "winebth",
        name: "Group",
        from: "\"WinePlugPlay\"",
        to: SHARED_DRIVER_GROUP,
        rust_only: false,
        lean_only: false,
    },
    Edit {
        service: "PlugPlay",
        name: "Start",
        from: "dword:00000002",
        to: "dword:00000003",
        rust_only: false,
        lean_only: false,
    },
    Edit {
        service: "Eventlog",
        name: "Start",
        from: "dword:00000002",
        to: "dword:00000003",
        rust_only: false,
        // vmmate-svchost serves EventLog itself and never starts its svchost, so the `rust`
        // profiles keep Windows' and Wine's start type (automatic; advapi32:service checks it).
        lean_only: true,
    },
    // `rust`: the device host serves the raw-input devices; Wine's HID bus (and the
    // Bluetooth bus, which never starts on macOS) stay off. vmmate-svchost skips disabled
    // root-PnP drivers when it serves the replacement (Wine's services.exe would start
    // them anyway).
    Edit {
        service: "winebus",
        name: "Start",
        from: "dword:00000003",
        to: "dword:00000004",
        rust_only: true,
        lean_only: false,
    },
    Edit {
        service: "winebth",
        name: "Start",
        from: "dword:00000003",
        to: "dword:00000004",
        rust_only: true,
        lean_only: false,
    },
];

/// Control sets Wine writes services under (current Wine: ControlSet001, with
/// CurrentControlSet a link; older prefixes: CurrentControlSet itself).
const CONTROL_SETS: &[&str] = &["System\\ControlSet001", "System\\CurrentControlSet"];

/// Apply `profile` to a stopped prefix. Returns what changed. `Wine` undoes the lean edits
/// (a base snapshotted from a lean environment carries them).
pub fn apply(prefix: &Path, profile: Profile) -> Result<Value> {
    apply_with(prefix, profile, explorer_order_now())
}

/// [`apply`] with the desktop profile's `explorer.exe` load order given ([`explorer_order`]).
fn apply_with(prefix: &Path, profile: Profile, order: &str) -> Result<Value> {
    let path = prefix.join("system.reg");
    let bytes = read_reg_bytes(&path)?.ok_or_else(|| {
        Error::io_path(
            "read",
            &path,
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )
    })?;
    let Ok(text) = String::from_utf8(bytes) else {
        // Wine writes ASCII with escapes; anything else is not ours to rewrite.
        return Ok(
            json!({"profile": profile.name(), "changed": [], "skipped": "system.reg is not UTF-8"}),
        );
    };
    let (text, mut changed) = edit(text, profile);
    if !changed.is_empty() {
        write_reg(&path, &text)?;
    }
    // Wine runs the builtin of a system32 program unless told otherwise: the `rust` host
    // needs `services.exe` loaded native (the env's services.exe is vmmate-svchost), and
    // `rust-desktop` likewise `explorer.exe` (vmmate-desktop).
    let user = prefix.join("user.reg");
    if let Some(mut text) = read_reg(&user)? {
        let mut any = false;
        for (exe, on) in [
            ("services.exe", profile.uses_svchost()),
            ("wineboot.exe", profile.uses_svchost()),
        ] {
            let (t, ch) = native_override(text, exe, on);
            text = t;
            if ch {
                any = true;
                changed.push(format!("DllOverrides.{exe}"));
            }
        }
        let (t, desk) = desktop_override(text, profile, order);
        text = t;
        if desk {
            any = true;
            changed.push("DllOverrides.explorer.exe".to_string());
        }
        // Per-program overrides (every profile, Wine's included: they only name Office programs).
        let (t, ch) = app_overrides(text);
        text = t;
        if !ch.is_empty() {
            any = true;
            changed.extend(ch);
        }
        if any {
            write_reg(&user, &text)?;
        }
    }
    Ok(json!({"profile": profile.name(), "changed": changed}))
}

/// Registry files are at most this big (a large prefix's system.reg is tens of MB).
const REG_CAP: u64 = 256 << 20;

/// Write a prefix's registry file (`<prefix>/system.reg`, `user.reg`) atomically, never through a
/// link a guest planted (`guestfs::write_atomic`: the prefix is guest-writable, the controller is
/// not confined; 2026-10-19 the temporary was written with `fs::write`, which followed a planted
/// `system.reg.vmmate-tmp` link anywhere the user can write).
pub(crate) fn write_reg(path: &Path, text: &str) -> Result<()> {
    let prefix = reg_prefix(path)?;
    crate::guestfs::write_atomic(prefix, path, text.as_bytes(), 0o644)
}

fn reg_prefix(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| Error::InvalidArgument(format!("{} has no prefix", path.display())))
}

/// A prefix's registry file as bytes: None when it does not exist. A link, a FIFO or anything but
/// a regular file, or one over the cap, is an error (never followed, never blocking).
pub(crate) fn read_reg_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match crate::guestfs::read_capped(reg_prefix(path)?, path, REG_CAP) {
        Ok(b) => Ok(Some(b)),
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`read_reg_bytes`] as text: None when missing or not UTF-8 (Wine writes ASCII; anything else
/// is not ours to rewrite).
pub(crate) fn read_reg(path: &Path) -> Result<Option<String>> {
    Ok(read_reg_bytes(path)?.and_then(|b| String::from_utf8(b).ok()))
}

const OVERRIDES_KEY: &str = "Software\\Wine\\DllOverrides";

/// Office's own DLLs that must load in place of Wine's builtin, per Office program (Wine's
/// `AppDefaults\<exe>\DllOverrides`), so every other program keeps the builtin. Office C2R loads
/// its ARM64X RichEdit 8 (`...\Microsoft Shared\Office16\RICHED20.DLL`) by full path; with the
/// default load order Wine mapped its builtin riched20 in its place and EXCEL.EXE's main thread
/// took an access violation in it before its first window. A
/// prefix's system32 riched20.dll is a Wine placeholder, so a system load still gets the builtin.
pub(crate) const APP_OVERRIDES: &[(&str, &str, &str)] = &[
    ("EXCEL.EXE", "riched20", "native,builtin"),
    ("WINWORD.EXE", "riched20", "native,builtin"),
    ("POWERPNT.EXE", "riched20", "native,builtin"),
    ("OUTLOOK.EXE", "riched20", "native,builtin"),
    ("ONENOTE.EXE", "riched20", "native,builtin"),
    ("MSACCESS.EXE", "riched20", "native,builtin"),
    ("MSPUB.EXE", "riched20", "native,builtin"),
    ("VISIO.EXE", "riched20", "native,builtin"),
    ("WINPROJ.EXE", "riched20", "native,builtin"),
];

/// Write [`APP_OVERRIDES`] into user.reg text (each only if the value is not already there with
/// another deliberate setting). Returns the names of the changes.
fn app_overrides(mut text: String) -> (String, Vec<String>) {
    let mut changed = Vec::new();
    for (exe, dll, value) in APP_OVERRIDES {
        let key = format!("Software\\Wine\\AppDefaults\\{exe}\\DllOverrides");
        let (t, ch) = set_override(text, &key, dll, value, true, false);
        text = t;
        if ch {
            changed.push(format!("AppDefaults.{exe}.{dll}"));
        }
    }
    (text, changed)
}

/// Turns the desktop profile's `explorer.exe` load order back to "native" when exactly "0".
pub const EXPLORER_BUILTIN_ENV: &str = "VMMATE_DESKTOP_EXPLORER_BUILTIN";

/// The controller's [`EXPLORER_BUILTIN_ENV`] now.
fn explorer_order_now() -> &'static str {
    explorer_order(vmmate_brand::var_os(EXPLORER_BUILTIN_ENV).as_deref())
}

/// The `explorer.exe` DLL override in user.reg text: system32's explorer is vmmate-desktop
/// (native), but the name also covers Wine's builtin copies elsewhere, which "native" alone
/// refuses with c0000135: syswow64's (every 32-bit caller's "explorer.exe") and
/// C:\windows\explorer.exe. `order` "native,builtin" runs those. A profile without the desktop
/// loses either value (another deliberate one stays). True if changed.
fn desktop_override(mut text: String, profile: Profile, order: &str) -> (String, bool) {
    let mut changed = false;
    for value in ["native", "native,builtin"] {
        let on = profile.uses_desktop() && value == order;
        let (t, ch) = set_override(text, OVERRIDES_KEY, "explorer.exe", value, on, true);
        text = t;
        changed |= ch;
    }
    (text, changed)
}

/// The desktop profile's `explorer.exe` override again, in a stopped environment at its cold
/// start: an environment made before "native,builtin", or before a flip of
/// [`EXPLORER_BUILTIN_ENV`], follows it without a reset (CF1R L5). Other
/// profiles are left alone (a person's own override stays). True if user.reg changed.
pub fn refresh_desktop_override(prefix: &Path, profile: Profile) -> Result<bool> {
    refresh_desktop_override_with(prefix, profile, explorer_order_now())
}

fn refresh_desktop_override_with(prefix: &Path, profile: Profile, order: &str) -> Result<bool> {
    if !profile.uses_desktop() {
        return Ok(false);
    }
    let user = prefix.join("user.reg");
    let Some(text) = read_reg(&user)? else {
        return Ok(false);
    };
    let (text, changed) = desktop_override(text, profile, order);
    if changed {
        write_reg(&user, &text)?;
    }
    Ok(changed)
}

/// The desktop profile's `explorer.exe` load order for [`EXPLORER_BUILTIN_ENV`]'s value.
fn explorer_order(v: Option<&std::ffi::OsStr>) -> &'static str {
    if v.is_some_and(|v| v == "0") {
        "native"
    } else {
        "native,builtin"
    }
}

/// Add (`on`) or remove the `"<exe>"="native"` DLL override in user.reg text. Only
/// exactly that value is removed (another deliberate setting stays). True if changed.
fn native_override(text: String, exe: &str, on: bool) -> (String, bool) {
    set_override(text, OVERRIDES_KEY, exe, "native", on, true)
}

/// Add (`on`) or remove `"<name>"="<value>"` in `[key]` of user.reg text. Only exactly that value
/// is removed. When on, another setting of `name` is replaced only if `replace` (else kept).
fn set_override(
    mut text: String,
    key: &str,
    name: &str,
    value: &str,
    on: bool,
    replace: bool,
) -> (String, bool) {
    let native = format!("\"{name}\"=\"{value}\"");
    let prefix = format!("\"{name}\"=");
    let prefix = prefix.as_str();
    let line = native.as_str();
    let line_of = |text: &str, body: usize, end: usize| -> Option<(usize, usize)> {
        let mut pos = body;
        for l in text[body..end].split_inclusive('\n') {
            let start = pos;
            pos += l.len();
            if l.len() >= prefix.len() && l[..prefix.len()].eq_ignore_ascii_case(prefix) {
                return Some((start, pos));
            }
        }
        None
    };
    match (key_body(&text, key), on) {
        (Some((body, end)), true) => match line_of(&text, body, end) {
            Some((s, e)) if text[s..e].trim_end() == line => (text, false),
            Some(_) if !replace => (text, false),
            Some((s, e)) => {
                text.replace_range(s..e, &format!("{line}\n"));
                (text, true)
            }
            None => {
                // After the header's `#time=` style lines.
                let mut at = body;
                for l in text[body..end].split_inclusive('\n') {
                    if !l.starts_with('#') {
                        break;
                    }
                    at += l.len();
                }
                text.insert_str(at, &format!("{line}\n"));
                (text, true)
            }
        },
        (None, true) => {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("\n[{}] 0\n{line}\n", escape_key(key)));
            (text, true)
        }
        (Some((body, end)), false) => match line_of(&text, body, end) {
            Some((s, e)) if text[s..e].trim_end() == line => {
                text.replace_range(s..e, "");
                (text, true)
            }
            _ => (text, false),
        },
        (None, false) => (text, false),
    }
}

/// The profile's edits on system.reg text: (new text, `Service.Name` of each change).
fn edit(mut text: String, profile: Profile) -> (String, Vec<String>) {
    let mut changed = Vec::new();
    for e in LEAN {
        // The `rust` profiles keep lean's registry (the same one driver group; PlugPlay is
        // served inside vmmate-svchost whatever its start type) except EventLog's start
        // type (`lean_only`), and `rust` also turns Wine's HID bus off.
        let apply = match profile {
            Profile::Wine => false,
            Profile::Lean => !e.rust_only,
            Profile::RustGamepads => !e.rust_only && !e.lean_only,
            Profile::Rust | Profile::RustDesktop => !e.lean_only,
        };
        let (from, to) = if apply {
            (e.from, e.to)
        } else {
            (e.to, e.from)
        };
        for cs in CONTROL_SETS {
            let key = format!("{cs}\\Services\\{}", e.service);
            if set_if(&mut text, &key, e.name, from, to) {
                changed.push(format!("{}.{}", e.service, e.name));
            }
        }
    }
    (text, changed)
}

/// Escape a key path the way .reg files write it (`\` doubled).
fn escape_key(key: &str) -> String {
    key.replace('\\', "\\\\")
}

/// Byte range of the value lines of `[key]` (after its header line, up to the blank line
/// that ends the key), matched case-insensitively like Windows.
pub(crate) fn key_body(text: &str, key: &str) -> Option<(usize, usize)> {
    let header = format!("[{}]", escape_key(key)).to_ascii_lowercase();
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let l = line.trim_end();
        // `[Key] 1791879825`: the header is the bracketed part before the timestamp.
        if l.len() >= header.len()
            && l.as_bytes()[0] == b'['
            && l[..header.len()].eq_ignore_ascii_case(&header)
            && l[header.len()..]
                .chars()
                .next()
                .is_none_or(|c| c == ' ' || c == '\t')
        {
            let body = start + line.len();
            let mut end = body;
            for l in text[body..].split_inclusive('\n') {
                if l.trim_end().is_empty() {
                    break;
                }
                end += l.len();
            }
            return Some((body, end));
        }
    }
    None
}

/// Set `"name"=to` in `[key]` if it currently reads `"name"=from`. True if changed.
fn set_if(text: &mut String, key: &str, name: &str, from: &str, to: &str) -> bool {
    let Some((body, end)) = key_body(text, key) else {
        return false;
    };
    let prefix = format!("\"{name}\"=").to_ascii_lowercase();
    let mut pos = body;
    for line in text[body..end].split_inclusive('\n') {
        let start = pos;
        pos += line.len();
        let l = line.trim_end_matches('\n');
        if l.len() >= prefix.len() && l[..prefix.len()].eq_ignore_ascii_case(&prefix) {
            if &l[prefix.len()..] != from {
                return false;
            }
            let at = start + prefix.len();
            text.replace_range(at..at + from.len(), to);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const REG: &str = "WINE REGISTRY Version 2\n;; All keys relative to REGISTRY\\\\Machine\n\n#arch=win64\n\n\
[System\\\\ControlSet001\\\\Services\\\\Eventlog] 1791879825\n#time=1\n\"ImagePath\"=str(2):\"C:\\\\windows\\\\system32\\\\svchost.exe -k LocalServiceNetworkRestricted\"\n\"Start\"=dword:00000002\n\"Type\"=dword:00000020\n\n\
[System\\\\ControlSet001\\\\Services\\\\Eventlog\\\\Parameters] 1791879825\n\"Start\"=dword:00000002\n\n\
[System\\\\ControlSet001\\\\Services\\\\PlugPlay] 1791879825\n\"Start\"=dword:00000004\n\n\
[System\\\\ControlSet001\\\\Services\\\\winebus] 1791879828\n\"Group\"=\"WinePlugPlay\"\n\"Start\"=dword:00000003\n\n\
[System\\\\ControlSet001\\\\Services\\\\winehid] 1791879828\n\"Group\"=\"WinePlugPlay\"\n";

    #[test]
    fn lean_changes_only_wine_defaults() {
        let (out, changed) = edit(REG.to_string(), Profile::Lean);
        assert_eq!(
            changed,
            ["winebus.Group", "winehid.Group", "Eventlog.Start"]
        );
        assert!(out.contains(
            "[System\\\\ControlSet001\\\\Services\\\\Eventlog] 1791879825\n#time=1\n\"ImagePath\"=str(2):\"C:\\\\windows\\\\system32\\\\svchost.exe -k LocalServiceNetworkRestricted\"\n\"Start\"=dword:00000003\n"
        ));
        // A subkey with the same value name is a different key.
        assert!(out.contains("Eventlog\\\\Parameters] 1791879825\n\"Start\"=dword:00000002\n"));
        // PlugPlay was set to disabled deliberately: left alone.
        assert!(out.contains("PlugPlay] 1791879825\n\"Start\"=dword:00000004\n"));
        assert!(out.contains("winebus] 1791879828\n\"Group\"=\"System Bus Extender\"\n"));
        // Last key of the file, no trailing blank line.
        assert!(out.ends_with("winehid] 1791879828\n\"Group\"=\"System Bus Extender\"\n"));
        // Idempotent.
        let (again, changed) = edit(out.clone(), Profile::Lean);
        assert!(changed.is_empty());
        assert_eq!(again, out);
        // `wine` undoes exactly the lean edits (a base snapshotted from a lean env).
        let (back, changed) = edit(out, Profile::Wine);
        assert_eq!(changed.len(), 3);
        assert_eq!(back, REG);
    }

    #[test]
    fn keys_match_case_insensitively_and_whole() {
        // An empty key does not reach into the next one.
        let mut e = "[A\\\\E] 1\n\n[A\\\\F] 1\n\"X\"=dword:00000002\n".to_string();
        assert!(!set_if(
            &mut e,
            "A\\E",
            "X",
            "dword:00000002",
            "dword:00000003"
        ));
        let t = "[A\\\\B] 1\n\"X\"=dword:00000002\n\n[A\\\\BC] 1\n\"X\"=dword:00000002\n";
        let mut s = t.to_string();
        assert!(set_if(
            &mut s,
            "a\\b",
            "x",
            "dword:00000002",
            "dword:00000003"
        ));
        assert_eq!(
            s,
            "[A\\\\B] 1\n\"X\"=dword:00000003\n\n[A\\\\BC] 1\n\"X\"=dword:00000002\n"
        );
        assert!(!set_if(&mut s, "A\\Missing", "X", "a", "b"));
        assert!(!set_if(&mut s, "A\\B", "Y", "a", "b"));
    }

    /// A guest plants links at the controller's temporaries and at the registry files: the
    /// writes replace the links, the targets stay untouched, and a linked file is never read.
    #[test]
    fn planted_links_never_redirect_registry_io() {
        let d = std::env::temp_dir().join(format!("vmmate-svc-links-{}", crate::env::new_id()));
        let outside = d.join("outside");
        let prefix = d.join("prefix");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(prefix.join("drive_c/windows/system32")).unwrap();
        let victim = outside.join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        std::fs::write(prefix.join("system.reg"), REG).unwrap();
        for tmp in ["system.reg.vmmate-tmp", "user.reg.vmmate-tmp"] {
            std::os::unix::fs::symlink(&victim, prefix.join(tmp)).unwrap();
        }
        std::os::unix::fs::symlink(
            &victim,
            prefix.join("drive_c/windows/system32/services.exe.vmmate-tmp"),
        )
        .unwrap();
        // the lean profile edits system.reg (a write through its temporary)
        apply(&prefix, Profile::Lean).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert!(
            std::fs::symlink_metadata(prefix.join("system.reg"))
                .unwrap()
                .is_file()
        );
        // a registry file that is a link to a host file is never read (nor copied in)
        std::fs::remove_file(prefix.join("system.reg")).unwrap();
        std::os::unix::fs::symlink(&victim, prefix.join("system.reg")).unwrap();
        assert!(apply(&prefix, Profile::Lean).is_err());
        assert!(read_reg(&prefix.join("system.reg")).is_err());
        // an exe copied into system32 through a planted temporary link
        let src = d.join("svchost.exe");
        std::fs::write(&src, b"MZ ours").unwrap();
        install_program(
            &prefix,
            "services.exe",
            Some(Some(&src)),
            b"x",
            None,
            "ours",
            "missing",
        )
        .unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(
            std::fs::read(prefix.join("drive_c/windows/system32/services.exe")).unwrap(),
            b"MZ ours"
        );
        // system32 reached through a link: refused, nothing written there
        std::fs::remove_dir_all(prefix.join("drive_c")).unwrap();
        std::os::unix::fs::symlink(&outside, prefix.join("drive_c")).unwrap();
        std::fs::create_dir_all(outside.join("windows/system32")).unwrap();
        assert!(
            install_program(
                &prefix,
                "services.exe",
                Some(Some(&src)),
                b"x",
                None,
                "ours",
                "m"
            )
            .is_err()
        );
        assert!(!outside.join("windows/system32/services.exe").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn apply_rewrites_only_when_needed() {
        let d = std::env::temp_dir().join(format!("vmmate-svc-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("system.reg"), REG).unwrap();
        assert_eq!(apply(&d, Profile::Wine).unwrap()["changed"], json!([]));
        assert_eq!(std::fs::read_to_string(d.join("system.reg")).unwrap(), REG);
        let v = apply(&d, Profile::Lean).unwrap();
        assert_eq!(v["changed"].as_array().unwrap().len(), 3);
        let v = apply(&d, Profile::Lean).unwrap();
        assert_eq!(v["changed"], json!([]));
        assert!(!d.join("system.reg.vmmate-tmp").exists());
        apply(&d, Profile::Wine).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("system.reg")).unwrap(), REG);
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(Profile::parse(None).unwrap(), Profile::Lean);
        assert_eq!(Profile::parse(Some("wine")).unwrap(), Profile::Wine);
        assert_eq!(Profile::parse(Some("rust")).unwrap(), Profile::Rust);
        assert!(Profile::parse(Some("none")).is_err());
    }

    #[test]
    fn office_programs_get_native_riched20_and_others_keep_the_builtin() {
        let user = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1\n#time=1\n\n";
        let (t, ch) = app_overrides(user.to_string());
        assert_eq!(ch.len(), APP_OVERRIDES.len());
        let k = "Software\\Wine\\AppDefaults\\EXCEL.EXE\\DllOverrides";
        let (b, e) = key_body(&t, k).expect("EXCEL.EXE key");
        assert_eq!(&t[b..e], "\"riched20\"=\"native,builtin\"\n");
        // The global overrides stay as they were: no riched20 for other programs.
        let (b, e) = key_body(&t, OVERRIDES_KEY).unwrap();
        assert!(!t[b..e].to_ascii_lowercase().contains("riched20"));
        assert!(key_body(&t, "Software\\Wine\\AppDefaults\\notepad.exe\\DllOverrides").is_none());
        // Idempotent; a deliberate other value for an Office program is kept.
        assert_eq!(app_overrides(t.clone()), (t.clone(), vec![]));
        let mine = t.replacen(
            "\"riched20\"=\"native,builtin\"",
            "\"riched20\"=\"builtin\"",
            1,
        );
        let (t2, ch) = app_overrides(mine.clone());
        assert!(ch.is_empty());
        assert_eq!(t2, mine);
    }

    #[test]
    fn services_native_override_on_and_off() {
        let user = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\n[Software\\\\Wine\\\\Fonts] 1\n\"LogPixels\"=dword:00000060\n";
        let (on, ch) = native_override(user.to_string(), "services.exe", true);
        assert!(ch);
        assert!(on.contains(
            "DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\"services.exe\"=\"native\"\n\n[Software"
        ));
        assert_eq!(
            native_override(on.clone(), "services.exe", true),
            (on.clone(), false)
        );
        assert_eq!(
            native_override(on, "services.exe", false),
            (user.to_string(), true)
        );
        assert_eq!(
            native_override(user.to_string(), "services.exe", false),
            (user.to_string(), false)
        );
        // A deliberate other setting is replaced when on, kept when off.
        let other = user.replace(
            "#time=1dd5aec2721b144\n",
            "#time=1\n\"Services.exe\"=\"builtin\"\n",
        );
        assert_eq!(
            native_override(other.clone(), "services.exe", false),
            (other.clone(), false)
        );
        assert!(
            native_override(other, "services.exe", true)
                .0
                .contains("#time=1\n\"services.exe\"=\"native\"\n\n")
        );
        // No overrides key yet: added at the end.
        let (t, ch) = native_override("WINE REGISTRY Version 2\n".into(), "services.exe", true);
        assert!(ch);
        assert!(
            t.ends_with("\n[Software\\\\Wine\\\\DllOverrides] 0\n\"services.exe\"=\"native\"\n")
        );
        assert!(key_body(&t, OVERRIDES_KEY).is_some());
    }

    #[test]
    fn rust_profiles_keep_lean_registry_and_rust_turns_hid_off() {
        let (lean, a) = edit(REG.to_string(), Profile::Lean);
        assert_eq!(a, ["winebus.Group", "winehid.Group", "Eventlog.Start"]);
        // rust-gamepads: lean's registry except EventLog's start type (served in svchost)
        let (pads, b) = edit(REG.to_string(), Profile::RustGamepads);
        assert_eq!(b, ["winebus.Group", "winehid.Group"]);
        assert!(pads.contains("Eventlog] 1791879825\n#time=1\n\"ImagePath\"=str(2):\"C:\\\\windows\\\\system32\\\\svchost.exe -k LocalServiceNetworkRestricted\"\n\"Start\"=dword:00000002\n"));
        let (rust, c) = edit(REG.to_string(), Profile::Rust);
        assert_eq!(c, ["winebus.Group", "winehid.Group", "winebus.Start"]);
        assert!(rust.contains(
            "winebus] 1791879828\n\"Group\"=\"System Bus Extender\"\n\"Start\"=dword:00000004\n"
        ));
        // Back to lean: Wine's HID bus is enabled again and EventLog is demand-start.
        let (back, d) = edit(rust.clone(), Profile::Lean);
        assert_eq!(
            (back, d),
            (
                lean.clone(),
                vec!["Eventlog.Start".to_string(), "winebus.Start".to_string()]
            )
        );
        // and lean -> rust restores EventLog's automatic start
        let (to_rust, f) = edit(lean, Profile::Rust);
        assert_eq!(
            (to_rust, f),
            (
                rust.clone(),
                vec!["Eventlog.Start".to_string(), "winebus.Start".to_string()]
            )
        );
        let (again, e) = edit(rust.clone(), Profile::Rust);
        assert_eq!((again, e.len()), (rust, 0));
        assert!(Profile::Rust.uses_svchost() && Profile::RustGamepads.uses_svchost());
        assert!(!Profile::Lean.uses_svchost() && !Profile::Wine.uses_svchost());
        assert_eq!(
            Profile::parse(Some("rust-gamepads")).unwrap(),
            Profile::RustGamepads
        );
    }

    #[test]
    fn install_host_swaps_services_exe_both_ways() {
        let d = std::env::temp_dir().join(format!("vmmate-svchost-{}", std::process::id()));
        let sys = d.join("drive_c/windows/system32");
        std::fs::create_dir_all(&sys).unwrap();
        let wine = d.join("wine-services.exe");
        let ours = d.join("svchost.exe");
        std::fs::write(&wine, b"MZ wine builtin services").unwrap();
        std::fs::write(
            &ours,
            [b"MZ ...".as_slice(), SVCHOST_MARKER, b"..."].concat(),
        )
        .unwrap();
        std::fs::write(sys.join("services.exe"), b"MZ wine builtin services").unwrap();
        // lean/wine on a Wine prefix: nothing to do.
        assert_eq!(
            install_host(&d, Profile::Lean, Some(&ours), Some(&wine)).unwrap(),
            json!("wine")
        );
        // rust: ours goes in; without a build it is an error, not a silent fallback.
        assert!(install_host(&d, Profile::Rust, None, Some(&wine)).is_err());
        assert_eq!(
            install_host(&d, Profile::Rust, Some(&ours), Some(&wine)).unwrap(),
            json!("vmmate-svchost")
        );
        assert_eq!(
            std::fs::read(sys.join("services.exe")).unwrap(),
            std::fs::read(&ours).unwrap()
        );
        // A base snapshotted from a rust environment gets Wine's back for lean/wine.
        assert!(install_host(&d, Profile::Wine, None, None).is_err());
        assert_eq!(
            install_host(&d, Profile::Wine, None, Some(&wine)).unwrap(),
            json!("wine (restored)")
        );
        assert_eq!(
            std::fs::read(sys.join("services.exe")).unwrap(),
            b"MZ wine builtin services"
        );
        assert!(!sys.join("services.exe.vmmate-tmp").exists());
        // No system32 (win32-only layout missing): refused.
        let e = d.join("empty");
        std::fs::create_dir_all(&e).unwrap();
        assert!(install_host(&e, Profile::Rust, Some(&ours), None).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn rust_desktop_is_rust_plus_the_desktop_process() {
        assert_eq!(
            Profile::parse(Some("rust-desktop")).unwrap(),
            Profile::RustDesktop
        );
        assert_eq!(Profile::RustDesktop.name(), "rust-desktop");
        assert!(Profile::RustDesktop.uses_svchost() && Profile::RustDesktop.uses_desktop());
        assert!(!Profile::Rust.uses_desktop() && !Profile::Lean.uses_desktop());
        assert_eq!(
            edit(REG.to_string(), Profile::RustDesktop),
            edit(REG.to_string(), Profile::Rust)
        );
        // Both overrides on for rust-desktop; switching to rust drops only explorer's.
        let d = std::env::temp_dir().join(format!("vmmate-desk-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("system.reg"), REG).unwrap();
        let user = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1\n#time=1\n\n";
        std::fs::write(d.join("user.reg"), user).unwrap();
        let v = apply(&d, Profile::RustDesktop).unwrap();
        let ch: Vec<String> = serde_json::from_value(v["changed"].clone()).unwrap();
        assert!(ch.contains(&"DllOverrides.services.exe".to_string()));
        assert!(ch.contains(&"DllOverrides.wineboot.exe".to_string()));
        assert!(ch.contains(&"DllOverrides.explorer.exe".to_string()));
        let u = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(
            u.contains("\"services.exe\"=\"native\"\n")
                && u.contains("\"wineboot.exe\"=\"native\"\n")
                && u.contains("\"explorer.exe\"=\"native,builtin\"\n")
                && !u.contains("\"explorer.exe\"=\"native\"\n")
        );
        // An environment cloned from a base made before "native,builtin": its "native" goes.
        let old = u.replace(
            "\"explorer.exe\"=\"native,builtin\"",
            "\"explorer.exe\"=\"native\"",
        );
        std::fs::write(d.join("user.reg"), &old).unwrap();
        let v = apply(&d, Profile::RustDesktop).unwrap();
        assert_eq!(v["changed"], json!(["DllOverrides.explorer.exe"]));
        assert_eq!(std::fs::read_to_string(d.join("user.reg")).unwrap(), u);
        assert_eq!(
            apply(&d, Profile::RustDesktop).unwrap()["changed"],
            json!([])
        );
        assert_eq!(explorer_order(None), "native,builtin");
        assert_eq!(
            explorer_order(Some(std::ffi::OsStr::new("1"))),
            "native,builtin"
        );
        assert_eq!(explorer_order(Some(std::ffi::OsStr::new("0"))), "native");
        std::fs::write(d.join("user.reg"), &old).unwrap();
        let v = apply(&d, Profile::Rust).unwrap();
        assert_eq!(v["changed"], json!(["DllOverrides.explorer.exe"]));
        let u = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(u.contains("\"services.exe\"=\"native\"\n") && !u.contains("explorer.exe"));
        assert!(u.contains("\"wineboot.exe\"=\"native\"\n"));
        apply(&d, Profile::Lean).unwrap();
        // Lean drops the host overrides; the per-program Office overrides stay.
        assert_eq!(
            std::fs::read_to_string(d.join("user.reg")).unwrap(),
            app_overrides(user.to_string()).0
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_explorer_switch_and_the_launch_refresh_reach_user_reg() {
        let d = std::env::temp_dir().join(format!("vmmate-desk0-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("system.reg"), REG).unwrap();
        let user = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1\n#time=1\n\n";
        std::fs::write(d.join("user.reg"), user).unwrap();
        let line = |v: &str| format!("\"explorer.exe\"=\"{v}\"\n");
        let read = || std::fs::read_to_string(d.join("user.reg")).unwrap();
        let only = |v: &str, not: &str| {
            let u = read();
            u.contains(&line(v)) && !u.contains(&line(not))
        };
        // VMMATE_DESKTOP_EXPLORER_BUILTIN=0 through apply: "native"
        apply_with(&d, Profile::RustDesktop, "native").unwrap();
        assert!(only("native", "native,builtin"));
        // back to the default: "native,builtin" replaces it
        let v = apply_with(&d, Profile::RustDesktop, "native,builtin").unwrap();
        assert_eq!(v["changed"], json!(["DllOverrides.explorer.exe"]));
        assert!(only("native,builtin", "native"));
        // at a cold start: the switch flipped after creation, and back
        assert!(refresh_desktop_override_with(&d, Profile::RustDesktop, "native").unwrap());
        assert!(only("native", "native,builtin"));
        assert!(!refresh_desktop_override_with(&d, Profile::RustDesktop, "native").unwrap());
        assert!(refresh_desktop_override_with(&d, Profile::RustDesktop, "native,builtin").unwrap());
        assert!(only("native,builtin", "native"));
        // another profile: a person's own override stays at a cold start
        let own = read().replace(&line("native,builtin"), &line("native"));
        std::fs::write(d.join("user.reg"), &own).unwrap();
        assert!(!refresh_desktop_override_with(&d, Profile::Rust, "native,builtin").unwrap());
        assert_eq!(read(), own);
        // no user.reg: nothing to do
        std::fs::remove_file(d.join("user.reg")).unwrap();
        assert!(
            !refresh_desktop_override_with(&d, Profile::RustDesktop, "native,builtin").unwrap()
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn install_desktop_swaps_explorer_exe_both_ways() {
        let d = std::env::temp_dir().join(format!("vmmate-deskexe-{}", std::process::id()));
        let sys = d.join("drive_c/windows/system32");
        std::fs::create_dir_all(&sys).unwrap();
        let wine = d.join("wine-explorer.exe");
        let ours = d.join("desktop.exe");
        std::fs::write(&wine, b"MZ wine builtin explorer").unwrap();
        std::fs::write(&ours, [b"MZ ".as_slice(), DESKTOP_MARKER].concat()).unwrap();
        std::fs::write(sys.join("explorer.exe"), b"MZ placeholder").unwrap();
        assert_eq!(
            install_desktop(&d, Profile::Rust, Some(&ours), Some(&wine)).unwrap(),
            json!("wine")
        );
        assert!(install_desktop(&d, Profile::RustDesktop, None, Some(&wine)).is_err());
        assert_eq!(
            install_desktop(&d, Profile::RustDesktop, Some(&ours), Some(&wine)).unwrap(),
            json!("vmmate-desktop")
        );
        assert_eq!(
            std::fs::read(sys.join("explorer.exe")).unwrap(),
            std::fs::read(&ours).unwrap()
        );
        // The service host is not touched by the desktop swap and vice versa.
        assert!(!sys.join("services.exe").exists());
        assert_eq!(
            install_desktop(&d, Profile::Rust, None, Some(&wine)).unwrap(),
            json!("wine (restored)")
        );
        assert_eq!(
            std::fs::read(sys.join("explorer.exe")).unwrap(),
            b"MZ wine builtin explorer"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn install_boot_swaps_wineboot_exe_both_ways() {
        let d = std::env::temp_dir().join(format!("vmmate-bootexe-{}", std::process::id()));
        let sys = d.join("drive_c/windows/system32");
        std::fs::create_dir_all(&sys).unwrap();
        let wine = d.join("wine-wineboot.exe");
        let ours = d.join("svchost.exe");
        std::fs::write(&wine, b"MZ wine builtin wineboot").unwrap();
        std::fs::write(&ours, [b"MZ ".as_slice(), SVCHOST_MARKER].concat()).unwrap();
        std::fs::write(sys.join("wineboot.exe"), b"MZ placeholder").unwrap();
        // Lean on a Wine prefix: untouched.
        assert_eq!(
            install_boot(&d, Profile::Lean, Some(&ours), Some(&wine)).unwrap(),
            json!("wine")
        );
        assert_eq!(
            std::fs::read(sys.join("wineboot.exe")).unwrap(),
            b"MZ placeholder"
        );
        // Every svchost profile boots with it; no build is an error.
        assert!(install_boot(&d, Profile::Rust, None, Some(&wine)).is_err());
        for p in [Profile::Rust, Profile::RustGamepads, Profile::RustDesktop] {
            assert_eq!(
                install_boot(&d, p, Some(&ours), Some(&wine)).unwrap(),
                json!("vmmate-svchost")
            );
        }
        assert_eq!(
            std::fs::read(sys.join("wineboot.exe")).unwrap(),
            std::fs::read(&ours).unwrap()
        );
        // Back to Wine's for lean/wine (a base snapshotted from a rust environment).
        assert_eq!(
            install_boot(&d, Profile::Wine, None, Some(&wine)).unwrap(),
            json!("wine (restored)")
        );
        assert_eq!(
            std::fs::read(sys.join("wineboot.exe")).unwrap(),
            b"MZ wine builtin wineboot"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
